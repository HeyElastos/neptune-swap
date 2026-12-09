//! Neptune light wallet core for the ElastOS capsule spike.
//!
//! Finds a seed's coins in blocks fetched from a neptune-core node and works out
//! the balance. It does no I/O: the caller fetches with [`rpc`] and feeds the
//! blocks to [`LightWallet::apply_blocks`]. The same code runs natively
//! (light-cli) and in the browser (light-wasm).
//!
//! What it checks: blocks connect by height and `prev_block_digest`, and every
//! coin it adopts is an addition record of that block. What it does not check:
//! block proofs, proof of work, or which chain is canonical. It trusts the node
//! for those, like neptune-wallet-app does.

pub mod history;
pub mod rpc;
pub mod send;
pub mod swap;
pub mod tip;

use std::collections::HashMap;

use anyhow::bail;
use anyhow::ensure;
use anyhow::Result;
use neptune_consensus::block::block_kernel::BlockKernel;
use neptune_consensus::transaction::utxo::Utxo;
use neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount;
use neptune_mutator_set::authenticated_item::AuthenticatedItem;
use tasm_lib::twenty_first::util_types::mmr::mmr_trait::Mmr;
use neptune_mutator_set::ms_membership_proof::MsMembershipProof;
use neptune_mutator_set::mutator_set_accumulator::MutatorSetAccumulator;
use neptune_mutator_set::removal_record::absolute_index_set::AbsoluteIndexSet;
use neptune_mutator_set::removal_record::RemovalRecord;
use neptune_primitives::announcement_flag::AnnouncementFlag;
use neptune_primitives::network::Network;
use neptune_primitives::timestamp::Timestamp;
use neptune_rpc_api::model::wallet::block::RpcWalletBlock;
use neptune_wallet::address::KeyType;
use neptune_wallet::address::SpendingKey;
use neptune_wallet::secret_key_material::SecretKeyMaterial;
use neptune_wallet::wallet_entropy::WalletEntropy;
use serde::Deserialize;
use serde::Serialize;
use tasm_lib::prelude::Digest;
use tasm_lib::prelude::Tip5;

pub use neptune_consensus;
pub use neptune_primitives;
pub use neptune_rpc_api;
pub use neptune_wallet;

/// Keys derived past the highest one that has received a coin, per key type.
/// neptune-wallet-app uses the same look-ahead.
pub const KEY_GAP: u64 = 25;
/// Generation key indices from here on are claim-to keys (docs/watchtower.md): one per lock
/// with a claim-to path, at a random index below `CLAIM_TO_KEY_BASE + 2^32` (the counterparty
/// learns nothing of the wallet's other swaps), scanned by name, never part of the address
/// window or its counters.
pub const CLAIM_TO_KEY_BASE: u64 = 1 << 40;

/// The key types a seed receives on: Generation (the default address),
/// Symmetric (change) and EC Hybrid (short addresses).
pub(crate) const SCANNED_KEY_TYPES: [KeyType; 3] = [KeyType::Generation, KeyType::Symmetric, KeyType::EcHybrid];

/// A coin the seed owns, with what it takes to recognise its spend.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Coin {
    pub utxo: Utxo,
    pub sender_randomness: Digest,
    pub receiver_preimage: Digest,
    pub aocl_index: u64,
    /// Tip5 hash of the coin's absolute index set, which its spend publishes.
    pub index_set_hash: Digest,
    pub key_type: u8,
    pub key_index: u64,
    pub received_height: u64,
    pub received_block: Digest,
    pub spent_height: Option<u64>,
    /// Block times (ms), for the activity list.
    #[serde(default)]
    pub received_ms: u64,
    #[serde(default)]
    pub spent_ms: Option<u64>,
    /// This wallet's own mutator-set membership proof, kept current block by
    /// block, so spending need not ask a node (which would learn the coin).
    #[serde(default)]
    pub membership_proof: Option<MsMembershipProof>,
}

/// The last block applied.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncPoint {
    pub height: u64,
    pub hash: Digest,
}

/// Everything about the wallet except the seed. Contains which coins are the
/// seed's, so it is private, but it cannot spend anything.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WalletState {
    pub network: Network,
    pub sync: Option<SyncPoint>,
    pub coins: Vec<Coin>,
    /// Number of keys derived per key type (indexed like `SCANNED_KEY_TYPES`).
    pub derived: [u64; 3],
    /// The next Symmetric key index to send change to.
    #[serde(default)]
    pub next_change: u64,
    /// The key index of the address handed out, per kind (Generation, EC Hybrid).
    #[serde(default)]
    pub issued: [u64; 2],
    /// Payments submitted and not yet seen in a block.
    #[serde(default)]
    pub pending: Vec<history::PendingSend>,
    /// The latest synced block whose proof this wallet verified itself
    /// (succinct validation): the chain up to it is valid, whatever node
    /// served it.
    #[serde(default)]
    pub verified: Option<VerifiedPoint>,
    /// The mutator set after the synced block, tracked here so the coins'
    /// membership proofs can follow it. None until the wallet knows it.
    #[serde(default)]
    pub mutator_set: Option<MutatorSetAccumulator>,
    /// Set while a rebuild that lost the counters scans to the tip: the
    /// addresses handed out then move past every key a coin came to.
    #[serde(default)]
    pub rescan_counters: bool,
    /// The proven work of the last tip this wallet verified, kept apart from
    /// `verified`: a floor that a step back or a rescan never lowers. None in
    /// states saved before it was kept (`verified`'s work stands in then).
    #[serde(default)]
    pub verified_work: Option<String>,
    /// The lowest sync height this wallet was ever started at (a new wallet's
    /// tip, an import's block before its height): where a rescan starts.
    #[serde(default)]
    pub first_height: Option<u64>,
    /// The Symmetric key each swap lock's claim or refund pays, by the lock's
    /// addition record: taken once per lock, reused when its spend is built
    /// again, so every claim and refund pays a key of its own.
    #[serde(default)]
    pub spend_keys: std::collections::BTreeMap<String, u64>,
    /// The claim-to keys handed out (Generation key indices, `CLAIM_TO_KEY_BASE` onward).
    #[serde(default)]
    pub claim_to_keys: std::collections::BTreeSet<u64>,
}

/// A whole copy of the chain-derived state at one sync point, to step back to
/// when the block the wallet stands on leaves the node's chain.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChainSnapshot {
    pub sync: Option<SyncPoint>,
    pub coins: Vec<Coin>,
    pub mutator_set: Option<MutatorSetAccumulator>,
    pub verified: Option<VerifiedPoint>,
}

/// A block that does not name the wallet's sync point as its parent: the
/// block the wallet stands on is no longer the node's, or the node served a
/// block on no chain. The caller steps back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotOnChain {
    /// The height of the block that did not follow.
    pub height: u64,
}

impl std::fmt::Display for NotOnChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "block {} does not follow block {} (reorg or wrong node)", self.height, self.height.saturating_sub(1))
    }
}

impl std::error::Error for NotOnChain {}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifiedPoint {
    pub height: u64,
    pub hash: Digest,
    /// Proven proof of work since the activation of succinct validation; a
    /// later tip must not carry less (that would be a lighter, other chain).
    pub work_since_activation: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Balance {
    /// Unspent coins, in NPT (lossless decimal string).
    pub total: String,
    /// The part of `total` whose time-lock has passed at the given time.
    pub spendable: String,
    pub total_nau: String,
    pub unspent_coins: usize,
    pub spent_coins: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ApplyReport {
    /// Set when this wallet stopped keeping its own membership proofs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proofs_dropped: Option<String>,
    pub blocks: u64,
    pub announcements: u64,
    pub inputs: u64,
    pub received: u64,
    pub spent: u64,
    pub height: Option<u64>,
}

struct DerivedKey {
    key_type_slot: usize,
    index: u64,
    key: SpendingKey,
}

pub struct LightWallet {
    entropy: WalletEntropy,
    state: WalletState,
    keys: Vec<DerivedKey>,
    /// `index_set_hash` -> position in `state.coins`.
    by_index_set: HashMap<Digest, usize>,
}

/// A new 18-word seed phrase from the platform's random source.
pub fn new_phrase() -> Vec<String> {
    let secret: [u8; 24] = rand::random();
    // Same layout as SecretKeyMaterial::from_phrase: three little-endian u64s.
    let words = secret
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect::<Vec<_>>();
    let xfe = tasm_lib::triton_vm::prelude::XFieldElement::new([
        words[0].into(),
        words[1].into(),
        words[2].into(),
    ]);
    SecretKeyMaterial(xfe).to_phrase()
}

pub fn parse_network(name: &str) -> Result<Network> {
    Ok(match name {
        "main" | "mainnet" => Network::Main,
        "testnet" => Network::Testnet(0),
        // Mock proofs and proof of work: local development only.
        "regtest" => Network::RegTest,
        other => bail!("unknown network {other}"),
    })
}

impl LightWallet {
    pub fn from_phrase(phrase: &str, network: Network) -> Result<Self> {
        let words: Vec<&str> = phrase.split_whitespace().collect();
        ensure!(words.len() == 18, "a Neptune seed phrase has 18 words, got {}", words.len());
        let entropy = WalletEntropy::from_phrase(words)?;
        let state = WalletState { network, sync: None, coins: vec![], derived: [0; 3], next_change: 0, issued: [0; 2], pending: vec![], verified: None, mutator_set: Some(MutatorSetAccumulator::default()), rescan_counters: false, verified_work: None, first_height: None, spend_keys: Default::default(), claim_to_keys: Default::default() };
        Self::with_state(entropy, state)
    }

    /// Moves the change index past every Symmetric key a coin came to, and
    /// each address kind's handed-out index past the keys its coins came to,
    /// so no key whose identifier is already on chain is handed out again
    /// (after a state copy a step behind was loaded).
    pub fn move_counters_past_coins(&mut self) {
        let seen: Vec<(u8, u64)> = self.state.coins.iter().map(|c| (c.key_type, c.key_index)).collect();
        for (key_type, index) in seen {
            self.counter_seen(key_type, index, true);
        }
    }

    /// Keeps from `old` what does not come from the chain: the change index,
    /// the addresses handed out and the payments pending.
    pub fn keep_counters(&mut self, old: &WalletState) {
        self.state.next_change = self.state.next_change.max(old.next_change);
        for slot in 0..2 {
            self.state.issued[slot] = self.state.issued[slot].max(old.issued[slot]);
        }
        self.state.pending = old.pending.clone();
        self.state.claim_to_keys.extend(old.claim_to_keys.iter().copied());
        let mut wanted = self.state.derived;
        for (slot, want) in wanted.iter_mut().enumerate() {
            *want = (*want).max(old.derived[slot]);
        }
        self.derive_up_to(wanted);
        self.derive_claim_to_keys();
    }

    /// The chain-derived state as it stands.
    pub fn chain_snapshot(&self) -> ChainSnapshot {
        ChainSnapshot {
            sync: self.state.sync,
            coins: self.state.coins.clone(),
            mutator_set: self.state.mutator_set.clone(),
            verified: self.state.verified.clone(),
        }
    }

    /// Steps back to `snapshot`: restores only what comes from the chain (the
    /// sync point, the coins and their proofs, the mutator set, the verified
    /// point with them) and keeps the rest (the change index, the addresses
    /// handed out, pending payments, derived keys, and the verified work,
    /// which is a floor).
    pub fn restore_chain(&mut self, snapshot: &ChainSnapshot) {
        if self.state.verified_work.is_none() {
            self.state.verified_work = self.state.verified.as_ref().map(|v| v.work_since_activation.clone());
        }
        self.state.sync = snapshot.sync;
        self.state.coins = snapshot.coins.clone();
        self.state.mutator_set = snapshot.mutator_set.clone();
        self.state.verified = snapshot.verified.clone();
        let mut wanted = self.state.derived;
        for coin in self.state.coins.iter().filter(|c| c.key_index < CLAIM_TO_KEY_BASE) {
            if let Some(slot) = SCANNED_KEY_TYPES.iter().position(|t| *t as u8 == coin.key_type) {
                wanted[slot] = wanted[slot].max(coin.key_index + 1 + KEY_GAP);
            }
        }
        self.derive_up_to(wanted);
        self.reindex();
    }

    /// The verified work floor.
    pub fn verified_work(&self) -> Option<String> {
        self.state.verified_work.clone().or_else(|| self.state.verified.as_ref().map(|v| v.work_since_activation.clone()))
    }

    /// Carries `old`'s verified work floor and lowest start height into this
    /// wallet (a rescan's fresh wallet).
    pub fn keep_chain_floor(&mut self, old: &WalletState) {
        self.state.verified_work = old.verified_work.clone().or_else(|| old.verified.as_ref().map(|v| v.work_since_activation.clone()));
        self.state.first_height = match (old.first_height, self.state.first_height) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    /// See [`WalletState::rescan_counters`].
    pub fn set_rescan_counters(&mut self, on: bool) {
        self.state.rescan_counters = on;
    }

    /// A coin came to key `index` of `key_type`: the change index always moves
    /// past a Symmetric key seen; an address kind's handed-out index moves
    /// past it when `addresses`.
    fn counter_seen(&mut self, key_type: u8, index: u64, addresses: bool) {
        // A claim-to key is scanned by name: it moves no counter and no window.
        if index >= CLAIM_TO_KEY_BASE {
            return;
        }
        let mut wanted = self.state.derived;
        if key_type == KeyType::Symmetric as u8 {
            if self.state.next_change <= index {
                self.state.next_change = index + 1;
                wanted[1] = wanted[1].max(self.state.next_change + KEY_GAP);
            }
        } else if addresses {
            let (issued_slot, derived_slot) = if key_type == KeyType::EcHybrid as u8 { (1, 2) } else { (0, 0) };
            if self.state.issued[issued_slot] <= index {
                self.state.issued[issued_slot] = index + 1;
                wanted[derived_slot] = wanted[derived_slot].max(index + 2 + KEY_GAP);
            }
        }
        self.derive_up_to(wanted);
    }

    /// Resume from a saved state; the phrase must be the one it was made with.
    pub fn resume(phrase: &str, state: WalletState) -> Result<Self> {
        let mut w = Self::from_phrase(phrase, state.network)?;
        let derived = state.derived;
        w.state = state;
        w.state.derived = [0; 3];
        w.keys.clear();
        w.derive_up_to(derived);
        w.derive_claim_to_keys();
        w.reindex();
        // Never hand out again a change key that a held coin came to.
        let seen: Vec<(u8, u64)> = w.state.coins.iter().map(|c| (c.key_type, c.key_index)).collect();
        for (key_type, index) in seen {
            w.counter_seen(key_type, index, false);
        }
        Ok(w)
    }

    /// The Symmetric key index the claim or refund of the lock with
    /// `addition_record` pays: the one taken before, or the next change index.
    pub(crate) fn spend_key_index(&mut self, addition_record: String) -> u64 {
        if let Some(index) = self.state.spend_keys.get(&addition_record) {
            return *index;
        }
        let index = self.state.next_change;
        self.state.spend_keys.insert(addition_record, index);
        self.state.next_change += 1;
        let mut wanted = self.state.derived;
        wanted[1] = wanted[1].max(self.state.next_change + KEY_GAP);
        self.derive_up_to(wanted);
        index
    }

    fn with_state(entropy: WalletEntropy, state: WalletState) -> Result<Self> {
        let mut w = Self { entropy, state, keys: vec![], by_index_set: HashMap::new() };
        w.derive_up_to([KEY_GAP; 3]);
        w.derive_claim_to_keys();
        Ok(w)
    }

    /// Derives the claim-to keys handed out that are not derived yet, so the scan sees their
    /// coins.
    pub(crate) fn derive_claim_to_keys(&mut self) {
        for index in self.state.claim_to_keys.clone() {
            if !self.keys.iter().any(|k| k.key_type_slot == 0 && k.index == index) {
                let key = self.entropy.nth_spending_key(SCANNED_KEY_TYPES[0], index);
                self.keys.push(DerivedKey { key_type_slot: 0, index, key });
            }
        }
    }

    pub(crate) fn derive_up_to(&mut self, wanted: [u64; 3]) {
        for (slot, key_type) in SCANNED_KEY_TYPES.into_iter().enumerate() {
            while self.state.derived[slot] < wanted[slot] {
                let index = self.state.derived[slot];
                let key = self.entropy.nth_spending_key(key_type, index);
                self.keys.push(DerivedKey { key_type_slot: slot, index, key });
                self.state.derived[slot] += 1;
            }
        }
    }

    fn reindex(&mut self) {
        self.by_index_set =
            self.state.coins.iter().enumerate().map(|(i, c)| (c.index_set_hash, i)).collect();
    }

    /// The sync point that `block` is: start syncing after it.
    pub fn sync_point_of(block: &RpcWalletBlock) -> SyncPoint {
        let kernel: BlockKernel = block.kernel.clone().into();
        SyncPoint { height: kernel.header.height.into(), hash: block.hash() }
    }

    pub fn state(&self) -> &WalletState {
        &self.state
    }

    pub fn network(&self) -> Network {
        self.state.network
    }

    /// The default receiving address (Generation key 0), bech32m.
    /// The Generation address currently handed out (key 0 until a new one is asked for).
    pub fn receiving_address(&self) -> Result<String> {
        Ok(self.current_address(history::AddressKind::Generation)?.address)
    }

    /// Verifies the block the wallet is synced to: `tip` must be that block,
    /// as `archival_getBlock` returns it (with its proof), `parent` its parent
    /// (`wallet_getBlocks`). Every block applied links to it by hash, so a
    /// valid tip vouches for all of them. Networks without an activation
    /// checkpoint (testnet, regtest) cannot be verified this way.
    pub async fn verify_synced_tip(
        &mut self,
        tip: neptune_rpc_api::model::block::RpcBlock,
        parent: RpcWalletBlock,
        now_ms: u64,
    ) -> Result<VerifiedPoint> {
        let sync = self.state.sync.ok_or_else(|| anyhow::anyhow!("nothing synced to verify"))?;
        let verified = tip::verify_tip(tip, parent, self.state.network, now_ms).await?;
        ensure!(
            verified.height == sync.height && verified.hash == sync.hash,
            "the verified block is not the one the wallet synced to"
        );
        // Against the work floor, which a step back never lowers.
        if let Some(floor) = self.verified_work() {
            ensure!(
                work_cmp(&verified.work_since_activation, &floor).is_ge(),
                "the node now serves a chain with less work than the one verified before"
            );
        }
        let point = VerifiedPoint {
            height: verified.height,
            hash: verified.hash,
            work_since_activation: verified.work_since_activation,
        };
        self.state.verified = Some(point.clone());
        self.state.verified_work = Some(point.work_since_activation.clone());
        Ok(point)
    }

    /// Start after `block` (a new wallet at the tip, or a restore before its
    /// first payment), with the mutator set after it, so membership proofs can
    /// be kept from the first coin on.
    pub fn start_at(&mut self, block: &RpcWalletBlock) -> Result<()> {
        let point = Self::sync_point_of(block);
        self.state.first_height = Some(self.state.first_height.map_or(point.height, |h| h.min(point.height)));
        self.state.sync = Some(point);
        self.adopt_mutator_set(block)
    }

    /// Takes the mutator set after `block`, which must be the synced block
    /// (for wallets saved before membership proofs were kept here).
    pub fn adopt_mutator_set(&mut self, block: &RpcWalletBlock) -> Result<()> {
        let hash = block.hash();
        ensure!(self.state.sync.map(|s| s.hash) == Some(hash), "not the synced block");
        let kernel: BlockKernel = block.kernel.clone().into();
        let guesser = kernel.guesser_fee_addition_records(hash).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        self.state.mutator_set = Some(kernel.body.mutator_set_accumulator_after(guesser));
        Ok(())
    }

    /// Start syncing after `point` instead of from genesis (a new wallet
    /// starts at the tip; a restore at a block before its first payment).
    pub fn set_sync_point(&mut self, point: SyncPoint) {
        self.state.sync = Some(point);
        // The mutator set there is unknown: no proofs kept until adopted.
        self.state.mutator_set = None;
    }

    /// The flags fast restore sends to the node's UTXO index. Revealing them
    /// tells the node which announcements are the seed's.
    pub fn announcement_flags(&self) -> Vec<AnnouncementFlag> {
        self.keys
            .iter()
            .map(|k| AnnouncementFlag {
                flag: u64::from(SCANNED_KEY_TYPES[k.key_type_slot] as u8).into(),
                receiver_id: k.key.receiver_identifier(),
            })
            .collect()
    }

    /// Index sets of unspent coins, for asking the UTXO index where they were
    /// spent (fast restore only; reveals the coins).
    pub fn unspent_index_sets(&self) -> Vec<AbsoluteIndexSet> {
        self.state.coins.iter().filter(|c| c.spent_height.is_none()).map(index_set_of).collect()
    }

    /// Apply consecutive blocks after the sync point.
    pub fn apply_blocks(&mut self, blocks: Vec<RpcWalletBlock>) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        for block in blocks {
            self.apply_block(block, true, &mut report)?;
        }
        self.prune_pending();
        report.height = self.state.sync.map(|s| s.height);
        Ok(report)
    }

    /// Apply blocks out of order, as fast restore fetches them. Does not move
    /// the sync point.
    pub fn apply_unordered_blocks(&mut self, blocks: Vec<RpcWalletBlock>) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        for block in blocks {
            self.apply_block(block, false, &mut report)?;
        }
        report.height = self.state.sync.map(|s| s.height);
        Ok(report)
    }

    fn apply_block(&mut self, block: RpcWalletBlock, in_order: bool, report: &mut ApplyReport) -> Result<()> {
        let hash = block.hash();
        let kernel: BlockKernel = block.kernel.into();
        let height: u64 = kernel.header.height.into();

        if in_order {
            if let Some(sync) = self.state.sync {
                ensure!(
                    height == sync.height + 1,
                    "expected block {} after {}, got {height}",
                    sync.height + 1,
                    sync.height
                );
                // A distinct error, which the caller answers with a step back.
                if kernel.header.prev_block_digest != sync.hash {
                    return Err(NotOnChain { height }.into());
                }
            } else {
                ensure!(height == 0, "a wallet without a sync point starts at genesis, got {height}");
            }
        }

        let tx = &kernel.body.transaction_kernel;
        let time_ms = kernel.header.timestamp.to_millis();
        report.blocks += 1;
        report.announcements += tx.announcements.len() as u64;
        report.inputs += tx.inputs.len() as u64;

        // Spends first: a coin received and spent in one block is still found
        // below, then marked spent by the second pass.
        report.spent += self.mark_spends(tx.inputs.iter().map(|rr| &rr.absolute_indices), height, time_ms);

        let aocl_prior = kernel.body.num_aocl_leafs_prior();
        let mut adopted: Vec<(u8, u64)> = vec![];
        let mut extended = true;
        while extended {
            extended = false;
            let mut grow = self.state.derived;
            for k in &self.keys {
                for incoming in k.key.scan_for_announced_utxos(tx) {
                    // Adopt only coins that really are outputs of this block.
                    let record = incoming.addition_record();
                    let Some(position) = tx.outputs.iter().position(|o| *o == record) else {
                        continue;
                    };
                    let aocl_index = aocl_prior + position as u64;
                    let item = Tip5::hash(&incoming.utxo);
                    let index_set = AbsoluteIndexSet::compute(
                        item,
                        incoming.sender_randomness,
                        incoming.receiver_preimage,
                        aocl_index,
                    );
                    let index_set_hash = Tip5::hash(&index_set);
                    if self.by_index_set.contains_key(&index_set_hash) {
                        continue;
                    }
                    self.state.coins.push(Coin {
                        utxo: incoming.utxo,
                        sender_randomness: incoming.sender_randomness,
                        receiver_preimage: incoming.receiver_preimage,
                        aocl_index,
                        index_set_hash,
                        key_type: SCANNED_KEY_TYPES[k.key_type_slot] as u8,
                        key_index: k.index,
                        received_height: height,
                        received_block: hash,
                        spent_height: None,
                        received_ms: time_ms,
                        spent_ms: None,
                        membership_proof: None,
                    });
                    self.by_index_set.insert(index_set_hash, self.state.coins.len() - 1);
                    adopted.push((SCANNED_KEY_TYPES[k.key_type_slot] as u8, k.index));
                    report.received += 1;
                    let slot = k.key_type_slot;
                    if k.index < CLAIM_TO_KEY_BASE {
                        grow[slot] = grow[slot].max(k.index + 1 + KEY_GAP);
                    }
                }
            }
            if grow != self.state.derived {
                // A key near the end of the window received: derive more and
                // scan this block again with them.
                self.derive_up_to(grow);
                extended = true;
            }
        }
        // Counters past the keys this block paid: a change key seen on chain
        // is never used again; addresses move only during a rebuild's scan.
        let addresses = self.state.rescan_counters;
        for (key_type, index) in adopted {
            self.counter_seen(key_type, index, addresses);
        }
        report.spent += self.mark_spends(tx.inputs.iter().map(|rr| &rr.absolute_indices), height, time_ms);

        if in_order {
            let kept = match self.state.mutator_set.take() {
                Some(mut msa) => match self.advance_proofs(&mut msa, &kernel, hash, height) {
                    Ok(()) => Some(msa),
                    Err(e) => {
                        // Never keep a proof that might be wrong: those coins
                        // fall back to asking the node when spent.
                        report.proofs_dropped = Some(format!("{e:#}"));
                        for coin in &mut self.state.coins {
                            coin.membership_proof = None;
                        }
                        None
                    }
                },
                None => None,
            };
            // Without a kept set, take this block's: coins from the next
            // block on get proofs of their own.
            self.state.mutator_set = match kept {
                Some(msa) => Some(msa),
                None => kernel
                    .guesser_fee_addition_records(hash)
                    .ok()
                    .map(|g| kernel.body.mutator_set_accumulator_after(g)),
            };
            self.state.sync = Some(SyncPoint { height, hash });
        }
        Ok(())
    }

    /// Carries the mutator set and every unspent coin's membership proof
    /// through `kernel`'s block, creating the proof of each coin received in
    /// it at its turn among the additions. The result must equal the block's
    /// own mutator set.
    fn advance_proofs(&mut self, msa: &mut MutatorSetAccumulator, kernel: &BlockKernel, hash: Digest, height: u64) -> Result<()> {
        let network = self.state.network;
        let update = kernel.mutator_set_update(hash, network).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(
            msa.aocl.num_leafs() == kernel.body.num_aocl_leafs_prior(),
            "the kept mutator set is not the one before block {height}"
        );
        let new_coins: HashMap<u64, usize> = self
            .state
            .coins
            .iter()
            .enumerate()
            .filter(|(_, c)| c.received_height == height && c.membership_proof.is_none())
            .map(|(i, c)| (c.aocl_index, i))
            .collect();
        let mut tracked: Vec<(usize, AuthenticatedItem)> = self
            .state
            .coins
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let proof = c.membership_proof.clone()?;
                Some((i, AuthenticatedItem { item: Tip5::hash(&c.utxo), ms_membership_proof: proof }))
            })
            .collect();

        let mut removals = update.removals.clone();
        for addition in &update.additions {
            // A coin of ours being added: its proof is made against the set
            // before the addition and is already current after it.
            let index = msa.aocl.num_leafs();
            let fresh = new_coins.get(&index).map(|&i| {
                let coin = &self.state.coins[i];
                let item = Tip5::hash(&coin.utxo);
                (i, AuthenticatedItem { item, ms_membership_proof: msa.prove(item, coin.sender_randomness, coin.receiver_preimage) })
            });
            {
                let mut records: Vec<&mut RemovalRecord> = removals.iter_mut().collect();
                RemovalRecord::batch_update_from_addition(&mut records, msa);
            }
            {
                let mut items: Vec<&mut AuthenticatedItem> = tracked.iter_mut().map(|(_, a)| a).collect();
                AuthenticatedItem::batch_update_from_addition(&mut items, msa, *addition);
            }
            msa.add(addition);
            tracked.extend(fresh);
        }
        {
            let mut items: Vec<&mut AuthenticatedItem> = tracked.iter_mut().map(|(_, a)| a).collect();
            neptune_consensus::block::mutator_set_update::MutatorSetUpdate::new(removals, vec![])
                .apply_to_accumulator_and_records(msa, &mut [], &mut items)?;
        }
        let guesser = kernel.guesser_fee_addition_records(hash).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(
            *msa == kernel.body.mutator_set_accumulator_after(guesser),
            "the kept mutator set differs from block {height}'s"
        );
        for (i, item) in tracked {
            let coin = &mut self.state.coins[i];
            coin.membership_proof = if coin.spent_height.is_none() && msa.verify(item.item, &item.ms_membership_proof) {
                Some(item.ms_membership_proof)
            } else {
                None
            };
        }
        Ok(())
    }

    fn mark_spends<'a>(&mut self, index_sets: impl Iterator<Item = &'a AbsoluteIndexSet>, height: u64, time_ms: u64) -> u64 {
        let mut spent = 0;
        for set in index_sets {
            if let Some(&i) = self.by_index_set.get(&Tip5::hash(set)) {
                let coin = &mut self.state.coins[i];
                if coin.spent_height.is_none() {
                    coin.spent_height = Some(height);
                    coin.spent_ms = Some(time_ms);
                    spent += 1;
                }
            }
        }
        spent
    }

    pub fn balance(&self, now_ms: u64) -> Balance {
        let now = Timestamp::millis(now_ms);
        let unspent: Vec<&Coin> = self.state.coins.iter().filter(|c| c.spent_height.is_none()).collect();
        let total: NativeCurrencyAmount = unspent.iter().map(|c| c.utxo.get_native_currency_amount()).sum();
        let spendable: NativeCurrencyAmount = unspent
            .iter()
            .filter(|c| c.utxo.can_spend_at(now))
            .map(|c| c.utxo.get_native_currency_amount())
            .sum();
        Balance {
            total: npt(total),
            spendable: npt(spendable),
            total_nau: total.to_nau().to_string(),
            unspent_coins: unspent.len(),
            spent_coins: self.state.coins.len() - unspent.len(),
        }
    }
}

/// Compares two amounts of work printed as decimal integers of any size.
pub fn work_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// An amount in NPT without trailing zeros: "14.95", "25", "0".
pub fn npt(amount: NativeCurrencyAmount) -> String {
    let text = amount.display_lossless();
    if !text.contains('.') {
        return text;
    }
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub(crate) fn index_set_of(coin: &Coin) -> AbsoluteIndexSet {
    AbsoluteIndexSet::compute(
        Tip5::hash(&coin.utxo),
        coin.sender_randomness,
        coin.receiver_preimage,
        coin.aocl_index,
    )
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tip_tests;
#[cfg(test)]
mod swap_tests;
