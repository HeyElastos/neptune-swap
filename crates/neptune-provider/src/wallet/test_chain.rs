//! A Neptune chain of a test's own making, served through the provider's
//! `Node` trait: regtest mock blocks (real kernels and mutator-set
//! bookkeeping, invalid proofs and no proof of work), payments to a seed's
//! keys, and blocks that can be replaced to play out a reorganisation. The
//! node's rules modelled: `wallet_getBlocks` serves at most 100 blocks and
//! nothing for a range that starts at genesis.

use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};
use light_core::neptune_consensus::block::block_transaction::BlockTransaction;
use light_core::neptune_consensus::block::Block;
use light_core::neptune_consensus::transaction::announcement::Announcement;
use light_core::neptune_consensus::transaction::transaction_kernel::{TransactionKernelModifier, TransactionKernelProxy};
use light_core::neptune_consensus::transaction::utxo::Utxo;
use light_core::neptune_consensus::transaction::{Transaction, TransactionProof};
use light_core::neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount;
use light_core::neptune_primitives::network::Network;
use light_core::neptune_rpc_api::model::wallet::block::RpcWalletBlock;
use light_core::neptune_wallet::address::generation_address::GenerationSpendingKey;
use light_core::neptune_wallet::address::SpendingKey;
use light_core::neptune_wallet::coinbase_distribution::CoinbaseDistribution;
use light_core::neptune_wallet::composer_parameters::{prepare_coinbase_transaction_stateless, ComposerParameters};
use light_core::neptune_wallet::fee_notification_policy::FeeNotificationPolicy;
use light_core::neptune_wallet::tasm_lib::prelude::{Digest, Tip5};
use light_core::neptune_wallet::utxo_notification::UtxoNotificationPayload;
use light_core::neptune_wallet::wallet_entropy::WalletEntropy;
use neptune_mutator_set::addition_record::AdditionRecord;
use neptune_mutator_set::commit;
use rand::RngExt;
use serde_json::{json, Value};

use super::Node;

pub const NETWORK: Network = Network::RegTest;
pub const PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon \
                          abandon abandon abandon abandon abandon abandon abandon abandon agent";

/// The seed's first Generation key: where the test pays the wallet.
pub fn first_key() -> SpendingKey {
    WalletEntropy::from_phrase(PHRASE.split_whitespace()).unwrap().nth_generation_spending_key(0).into()
}

/// A payment of `coins` NPT to `key`: its addition record and announcement.
pub fn payment(key: &SpendingKey, coins: u32) -> (AdditionRecord, Announcement) {
    let address = key.to_address();
    let utxo = Utxo::new_native_currency(address.lock_script_hash(), NativeCurrencyAmount::coins(coins));
    let sender_randomness: Digest = rand::rng().random();
    let record = commit(Tip5::hash(&utxo), sender_randomness, address.privacy_digest());
    (record, address.generate_announcement(UtxoNotificationPayload::new(utxo, sender_randomness)))
}

/// A block after `prev` with the given extra outputs and announcements, and
/// a coinbase to a stranger.
fn block_after(prev: &Block, outputs: Vec<AdditionRecord>, announcements: Vec<Announcement>) -> Block {
    let mut rng = rand::rng();
    let stranger = GenerationSpendingKey::derive_from_seed(rng.random());
    let timestamp = prev.header().timestamp + NETWORK.target_block_interval();
    let params = ComposerParameters::new(
        CoinbaseDistribution::solo(stranger.to_address().into()),
        rng.random(),
        Some(stranger.receiver_preimage()),
        0.5,
        FeeNotificationPolicy::OffChain,
    );
    let (_, details) = prepare_coinbase_transaction_stateless(prev, params, timestamp, NETWORK);
    let kernel = details.primitive_witness().kernel;
    let proxy = TransactionKernelProxy::from(kernel.clone());
    let kernel = TransactionKernelModifier::default()
        .outputs([proxy.outputs, outputs].concat())
        .announcements([proxy.announcements, announcements].concat())
        .modify(kernel);
    let tx = BlockTransaction::upgrade(Transaction { kernel, proof: TransactionProof::invalid() });
    let mut block = Block::block_template_invalid_proof(prev, tx, timestamp, None, NETWORK);
    block.set_header_guesser_data(stranger.to_address().into());
    block
}

/// The chain, from genesis, shared by every handle of the node.
#[derive(Clone)]
pub struct ChainNode {
    chain: Arc<Mutex<Vec<Block>>>,
}

impl ChainNode {
    pub fn new() -> Self {
        Self { chain: Arc::new(Mutex::new(vec![Block::genesis(NETWORK)])) }
    }

    #[allow(dead_code)]
    pub fn tip(&self) -> u64 {
        self.chain.lock().unwrap().len() as u64 - 1
    }

    /// Mines `n` empty blocks.
    pub fn mine(&self, n: usize) {
        for _ in 0..n {
            self.pay(&[]);
        }
    }

    /// Mines one block paying `coins` NPT to each key given.
    pub fn pay(&self, to: &[(&SpendingKey, u32)]) {
        let (outputs, notes): (Vec<_>, Vec<_>) = to.iter().map(|(key, coins)| payment(key, *coins)).unzip();
        let mut chain = self.chain.lock().unwrap();
        let block = block_after(chain.last().unwrap(), outputs, notes);
        chain.push(block);
    }

    /// Mines one block holding `outputs` and `announcements` (a transaction's, say a lock's).
    pub fn block_with(&self, outputs: Vec<AdditionRecord>, announcements: Vec<Announcement>) {
        let mut chain = self.chain.lock().unwrap();
        let block = block_after(chain.last().unwrap(), outputs, announcements);
        chain.push(block);
    }

    /// Lets every coin past the lustration barrier at the tip (none must lustrate), so tests
    /// can spend coins the chain made.
    #[allow(dead_code)]
    pub fn lift_barrier(&self) {
        use light_core::neptune_consensus::block::pow::LustrationStatus;
        let mut chain = self.chain.lock().unwrap();
        let tip = chain.last_mut().unwrap();
        tip.set_lustration_status(LustrationStatus { counter: NativeCurrencyAmount::coins(1_000_000), max_lustrating_aocl_leaf_index: 0 });
    }

    /// Drops every block above `height`: the next blocks mined replace them.
    pub fn cut_to(&self, height: u64) {
        self.chain.lock().unwrap().truncate(height as usize + 1);
    }
}

impl Node for ChainNode {
    fn handle(&self) -> Box<dyn Node + Send> {
        Box::new(self.clone())
    }

    fn call(&self, body: String) -> Result<String> {
        let v: Value = serde_json::from_str(&body)?;
        let chain = self.chain.lock().unwrap();
        let tip = chain.len() as u64 - 1;
        let result = match v["method"].as_str() {
            Some("chain_height") => json!({ "height": tip }),
            Some("wallet_getBlocks") => {
                let (from, to) = (v["params"][0].as_u64().unwrap_or(0), v["params"][1].as_u64().unwrap_or(0));
                let blocks: Vec<RpcWalletBlock> = if from == 0 {
                    vec![]
                } else {
                    (from..=to.min(tip).min(from + 99)).map(|h| RpcWalletBlock::from(&chain[h as usize])).collect()
                };
                json!({ "blocks": blocks })
            }
            // Taken (not mined): a test mines what it wants on chain itself.
            Some("wallet_submitTransaction") => json!({ "success": true }),
            other => bail!("the test chain does not answer {other:?}"),
        };
        Ok(json!({ "jsonrpc": "2.0", "id": 1, "result": result }).to_string())
    }
}
