//! Scanner tests on fake blocks: invalid proofs and PoW, real kernels,
//! announcements and mutator-set bookkeeping.

use neptune_consensus::block::block_transaction::BlockTransaction;
use neptune_consensus::block::Block;
use neptune_consensus::transaction::announcement::Announcement;
use neptune_consensus::transaction::transaction_kernel::TransactionKernelModifier;
use neptune_consensus::transaction::transaction_kernel::TransactionKernelProxy;
use neptune_consensus::transaction::Transaction;
use neptune_consensus::transaction::TransactionProof;
use neptune_mutator_set::addition_record::AdditionRecord;
use neptune_mutator_set::commit;
use neptune_mutator_set::removal_record::chunk_dictionary::ChunkDictionary;
use neptune_mutator_set::removal_record::RemovalRecord;
use neptune_wallet::address::generation_address::GenerationSpendingKey;
use neptune_wallet::coinbase_distribution::CoinbaseDistribution;
use neptune_wallet::composer_parameters::prepare_coinbase_transaction_stateless;
use neptune_wallet::composer_parameters::ComposerParameters;
use neptune_wallet::fee_notification_policy::FeeNotificationPolicy;
use neptune_wallet::utxo_notification::UtxoNotificationPayload;
use rand::RngExt;
use tasm_lib::twenty_first::util_types::mmr::mmr_trait::Mmr;

use super::*;

const NETWORK: Network = Network::Main;
const PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon \
                      abandon abandon abandon abandon abandon abandon abandon abandon agent";

/// A block after `prev` carrying the given extra outputs, inputs and
/// announcements, plus a coinbase to a random stranger (not announced).
fn block_after(
    prev: &Block,
    outputs: Vec<AdditionRecord>,
    inputs: Vec<RemovalRecord>,
    announcements: Vec<Announcement>,
) -> Block {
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
        .inputs([proxy.inputs, inputs].concat())
        .announcements([proxy.announcements, announcements].concat())
        .modify(kernel);
    let tx = BlockTransaction::upgrade(Transaction { kernel, proof: TransactionProof::invalid() });
    let mut block = Block::block_template_invalid_proof(prev, tx, timestamp, None, NETWORK);
    block.set_header_guesser_data(stranger.to_address().into());
    block
}

/// A payment of `coins` NPT to `key`: its addition record and announcement.
fn payment(key: &SpendingKey, coins: u32) -> (AdditionRecord, Announcement) {
    let address = key.to_address();
    let utxo = Utxo::new_native_currency(address.lock_script_hash(), NativeCurrencyAmount::coins(coins));
    let sender_randomness: Digest = rand::rng().random();
    let record = commit(Tip5::hash(&utxo), sender_randomness, address.privacy_digest());
    let announcement = address.generate_announcement(UtxoNotificationPayload::new(utxo, sender_randomness));
    (record, announcement)
}

fn wallet_at(block: &Block) -> LightWallet {
    let mut w = LightWallet::from_phrase(PHRASE, NETWORK).unwrap();
    w.set_sync_point(SyncPoint { height: block.header().height.into(), hash: block.hash() });
    w
}

fn rpc(block: &Block) -> RpcWalletBlock {
    RpcWalletBlock::from(block)
}

#[test]
fn receives_and_spends() {
    let genesis = Block::genesis(NETWORK);
    let mut w = wallet_at(&genesis);
    let entropy = WalletEntropy::from_phrase(PHRASE.split_whitespace()).unwrap();
    let gen0: SpendingKey = entropy.nth_generation_spending_key(0).into();
    let change0: SpendingKey = entropy.nth_symmetric_key(0).into();

    // Block 1: 7 NPT to the default address, 3 NPT to a stranger.
    let (mine, note) = payment(&gen0, 7);
    let stranger: SpendingKey = GenerationSpendingKey::derive_from_seed(rand::rng().random()).into();
    let (theirs, their_note) = payment(&stranger, 3);
    let b1 = block_after(&genesis, vec![theirs, mine], vec![], vec![their_note, note]);
    let r = w.apply_blocks(vec![rpc(&b1)]).unwrap();
    assert_eq!((r.received, r.spent), (1, 0));
    assert_eq!(w.balance(u64::MAX).total, "7");

    // The coin's AOCL index is where the mutator set put it.
    let coin = w.state().coins[0].clone();
    let msa_after = b1.mutator_set_accumulator_after().unwrap();
    let prior = b1.body().num_aocl_leafs_prior();
    assert!(coin.aocl_index >= prior && coin.aocl_index < msa_after.aocl.num_leafs());

    // Block 2: spend it, 5 NPT change back to the wallet's symmetric key.
    let spend = RemovalRecord { absolute_indices: index_set_of(&coin), target_chunks: ChunkDictionary::default() };
    let (change, change_note) = payment(&change0, 5);
    let b2 = block_after(&b1, vec![change], vec![spend], vec![change_note]);
    let r = w.apply_blocks(vec![rpc(&b2)]).unwrap();
    assert_eq!((r.received, r.spent), (1, 1));
    let b = w.balance(u64::MAX);
    assert_eq!(b.total, "5");
    assert_eq!((b.unspent_coins, b.spent_coins), (1, 1));
    assert_eq!(w.state().sync.unwrap().height, 2);
}

#[test]
fn announcement_without_output_is_ignored() {
    let genesis = Block::genesis(NETWORK);
    let mut w = wallet_at(&genesis);
    let entropy = WalletEntropy::from_phrase(PHRASE.split_whitespace()).unwrap();
    let (_, note) = payment(&entropy.nth_generation_spending_key(0).into(), 1000);
    let b1 = block_after(&genesis, vec![], vec![], vec![note]);
    let r = w.apply_blocks(vec![rpc(&b1)]).unwrap();
    assert_eq!(r.received, 0);
    assert_eq!(w.balance(u64::MAX).unspent_coins, 0);
}

#[test]
fn key_window_grows_past_the_gap() {
    let genesis = Block::genesis(NETWORK);
    let mut w = wallet_at(&genesis);
    let entropy = WalletEntropy::from_phrase(PHRASE.split_whitespace()).unwrap();
    // Index 20 is inside the first window; 40 only after the wallet derives
    // more keys because 20 received. Both arrive in the same block.
    let (r20, n20) = payment(&entropy.nth_generation_spending_key(20).into(), 1);
    let (r40, n40) = payment(&entropy.nth_generation_spending_key(40).into(), 2);
    let b1 = block_after(&genesis, vec![r20, r40], vec![], vec![n20, n40]);
    let r = w.apply_blocks(vec![rpc(&b1)]).unwrap();
    assert_eq!(r.received, 2);
    assert_eq!(w.state().derived[0], 41 + KEY_GAP);
}

#[test]
fn rejects_a_block_that_does_not_connect() {
    let genesis = Block::genesis(NETWORK);
    let b1 = block_after(&genesis, vec![], vec![], vec![]);
    let other_b1 = block_after(&genesis, vec![], vec![], vec![]);
    let b2 = block_after(&other_b1, vec![], vec![], vec![]);
    let mut w = wallet_at(&genesis);
    w.apply_blocks(vec![rpc(&b1)]).unwrap();
    let err = w.apply_blocks(vec![rpc(&b2)]).unwrap_err().to_string();
    assert!(err.contains("does not follow"), "{err}");
}

#[test]
fn state_round_trips_through_json_and_resume() {
    let genesis = Block::genesis(NETWORK);
    let mut w = wallet_at(&genesis);
    let entropy = WalletEntropy::from_phrase(PHRASE.split_whitespace()).unwrap();
    let (rec, note) = payment(&entropy.nth_ec_hybrid_key(3).into(), 4);
    let b1 = block_after(&genesis, vec![rec], vec![], vec![note]);
    w.apply_blocks(vec![rpc(&b1)]).unwrap();

    let json = serde_json::to_string(w.state()).unwrap();
    let state: WalletState = serde_json::from_str(&json).unwrap();
    let w2 = LightWallet::resume(PHRASE, state).unwrap();
    assert_eq!(w2.balance(u64::MAX).total, "4");
    assert_eq!(w2.state().sync, w.state().sync);
    assert_eq!(w2.unspent_index_sets().len(), 1);
}

#[test]
fn rpc_bodies_match_the_node_format() {
    let body: Value = serde_json::from_str(&rpc::get_blocks_request(5, 9)).unwrap();
    assert_eq!(body["method"], "wallet_getBlocks");
    assert_eq!(body["params"], serde_json::json!([5, 9]));
    assert_eq!(rpc::parse_height(r#"{"jsonrpc":"2.0","id":1,"result":{"height":60134}}"#).unwrap(), 60134);
    assert!(rpc::parse_height(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1}}"#).is_err());
}

use serde_json::Value;

/// Real `wallet_getBlocks` replies, saved to files named in `NEPTUNE_BLOCKS`
/// (comma-separated). Each run of blocks must chain: the wallet's hash of every
/// block is the next block's `prev_block_digest`. Across main net height 62,500
/// this covers softfork epsilon's larger block appendix.
#[test]
#[ignore = "needs saved node replies: NEPTUNE_BLOCKS=a.json,b.json"]
fn real_blocks_chain_through_the_wallet() {
    let files = std::env::var("NEPTUNE_BLOCKS").expect("NEPTUNE_BLOCKS");
    for file in files.split(',') {
        let reply = std::fs::read_to_string(file).unwrap();
        let blocks = rpc::parse_blocks(&reply).unwrap();
        let first: BlockKernel = blocks[0].kernel.clone().into();
        let mut w = LightWallet::from_phrase(PHRASE, NETWORK).unwrap();
        let start = u64::from(first.header.height) - 1;
        w.set_sync_point(SyncPoint { height: start, hash: first.header.prev_block_digest });
        let n = blocks.len() as u64;
        let r = w.apply_blocks(blocks).unwrap();
        assert_eq!(r.height, Some(start + n), "{file}");
        eprintln!("{file}: blocks {}..={} chain; {} inputs, {} announcements", start + 1, start + n, r.inputs, r.announcements);
    }
}

#[test]
fn amounts_drop_trailing_zeros() {
    assert_eq!(npt(NativeCurrencyAmount::coins(25)), "25");
    assert_eq!(npt(NativeCurrencyAmount::coins_from_str("14.95").unwrap()), "14.95");
    assert_eq!(npt(NativeCurrencyAmount::coins(0)), "0");
}

#[test]
fn history_shows_receipts_and_payments_without_change() {
    let genesis = Block::genesis(NETWORK);
    let mut w = wallet_at(&genesis);
    let entropy = WalletEntropy::from_phrase(PHRASE.split_whitespace()).unwrap();
    let (mine, note) = payment(&entropy.nth_generation_spending_key(0).into(), 7);
    let b1 = block_after(&genesis, vec![mine], vec![], vec![note]);
    w.apply_blocks(vec![rpc(&b1)]).unwrap();

    // A payment of 2 (fee included): the 7 is spent, 5 comes back as change.
    let coin = w.state().coins[0].clone();
    let spend = RemovalRecord { absolute_indices: index_set_of(&coin), target_chunks: ChunkDictionary::default() };
    let (change, change_note) = payment(&entropy.nth_symmetric_key(0).into(), 5);
    let b2 = block_after(&b1, vec![change], vec![spend], vec![change_note]);
    w.apply_blocks(vec![rpc(&b2)]).unwrap();

    let history = w.history();
    assert_eq!(history.len(), 2, "{history:?}");
    assert_eq!((history[0].direction, history[0].amount.as_str(), history[0].height), ("out", "2", Some(2)));
    assert_eq!((history[1].direction, history[1].amount.as_str(), history[1].kind), ("in", "7", Some("generation")));
    assert!(history.iter().all(|h| h.time_ms.is_some() && !h.pending));
}

#[test]
fn new_addresses_are_fresh_and_still_receive() {
    let genesis = Block::genesis(NETWORK);
    let mut w = wallet_at(&genesis);
    let first = w.current_address(history::AddressKind::Generation).unwrap();
    assert_eq!(first.index, 0);
    assert_eq!(w.receiving_address().unwrap(), first.address);
    // Far past the scan window's start: the window follows the issued address.
    let mut latest = first.clone();
    for _ in 0..24 {
        latest = w.new_address(history::AddressKind::Generation).unwrap();
    }
    assert_eq!(latest.index, 24);
    // 25 unused addresses: no more until one of them receives.
    assert!(w.new_address(history::AddressKind::Generation).is_err());
    assert_ne!(latest.address, first.address);
    assert_eq!(w.receiving_address().unwrap(), latest.address);

    let entropy = WalletEntropy::from_phrase(PHRASE.split_whitespace()).unwrap();
    let (r40, n40) = payment(&entropy.nth_generation_spending_key(24).into(), 3);
    let short_key: SpendingKey = entropy.nth_ec_hybrid_key(0).into();
    let (rs, ns) = payment(&short_key, 1);
    let b1 = block_after(&genesis, vec![r40, rs], vec![], vec![n40, ns]);
    assert_eq!(w.apply_blocks(vec![rpc(&b1)]).unwrap().received, 2);
    let kinds: Vec<_> = w.history().iter().map(|h| h.kind).collect();
    assert!(kinds.contains(&Some("ec_hybrid")) && kinds.contains(&Some("generation")));
    let short = w.current_address(history::AddressKind::EcHybrid).unwrap();
    assert!(short.address.len() < 400, "an EC Hybrid address is short: {}", short.address.len());

    // Every handed-out address is listed, newest first, with what it received.
    let listed = w.issued_addresses(history::AddressKind::Generation).unwrap();
    assert_eq!(listed.len(), 25);
    assert_eq!((listed[0].index, listed[0].current, listed[0].payments, listed[0].received.as_str()), (24, true, 1, "3"));
    assert_eq!((listed[24].index, listed[24].payments, listed[24].address.clone()), (0, 0, first.address));
    // Once the newest received, new ones can be handed out again.
    assert_eq!(w.new_address(history::AddressKind::Generation).unwrap().index, 25);
    let shorts = w.issued_addresses(history::AddressKind::EcHybrid).unwrap();
    assert_eq!((shorts.len(), shorts[0].payments, shorts[0].received.as_str()), (1, 1, "1"));
}

#[test]
fn a_pending_payment_clears_when_its_coins_are_spent() {
    let genesis = Block::genesis(NETWORK);
    let mut w = wallet_at(&genesis);
    let entropy = WalletEntropy::from_phrase(PHRASE.split_whitespace()).unwrap();
    let (mine, note) = payment(&entropy.nth_generation_spending_key(0).into(), 7);
    let b1 = block_after(&genesis, vec![mine], vec![], vec![note]);
    w.apply_blocks(vec![rpc(&b1)]).unwrap();

    let plan = w.plan_spend("2", "0.05", u64::MAX).unwrap();
    w.record_pending(&plan, 123);
    assert_eq!(w.history()[0].pending, true);
    assert_eq!(w.history()[0].amount, "2.05");
    // Its coin is held from other payments, for a day at most; the very coins can still be
    // planned (a lock made again).
    assert!(w.plan_spend("1", "0.05", 200).is_err());
    assert!(w.plan_spend("1", "0.05", 123 + send::PENDING_HOLD_MS).is_ok());
    let coin = w.state().coins[0].clone();
    assert!(w.plan_coins(&[coin.index_set_hash], "2", "0.05").unwrap().is_some());
    assert!(w.plan_coins(&[coin.index_set_hash], "7", "0.05").is_err(), "more than the coins hold");

    let spend = RemovalRecord { absolute_indices: index_set_of(&coin), target_chunks: ChunkDictionary::default() };
    let b2 = block_after(&b1, vec![], vec![spend], vec![]);
    w.apply_blocks(vec![rpc(&b2)]).unwrap();
    assert!(w.state().pending.is_empty());
    assert!(!w.history()[0].pending);
    assert!(w.plan_coins(&[coin.index_set_hash], "2", "0.05").unwrap().is_none(), "spent: the first went out");
}

#[test]
fn work_compares_as_big_decimals() {
    use std::cmp::Ordering::*;
    assert_eq!(work_cmp("340282366920938463463374607431768211456", "99"), Greater);
    assert_eq!(work_cmp("100", "0099"), Greater);
    assert_eq!(work_cmp("123", "124"), Less);
    assert_eq!(work_cmp("7", "7"), Equal);
}

/// Every unspent coin's own membership proof verifies against `block`'s
/// mutator set after it; returns how many coins have one.
fn proofs_hold(w: &LightWallet, block: &Block) -> usize {
    let msa = block.mutator_set_accumulator_after().unwrap();
    assert_eq!(w.state().mutator_set.as_ref(), Some(&msa), "kept set = block {}'s", block.header().height);
    let mut n = 0;
    for c in w.state().coins.iter().filter(|c| c.spent_height.is_none()) {
        if let Some(p) = &c.membership_proof {
            assert!(msa.verify(Tip5::hash(&c.utxo), p), "proof of coin {} holds", c.aocl_index);
            n += 1;
        }
    }
    n
}

#[test]
fn keeps_its_own_membership_proofs_through_blocks() {
    let genesis = Block::genesis(NETWORK);
    let mut w = LightWallet::from_phrase(PHRASE, NETWORK).unwrap();
    w.start_at(&rpc(&genesis)).unwrap();
    let entropy = WalletEntropy::from_phrase(PHRASE.split_whitespace()).unwrap();
    let gen0: SpendingKey = entropy.nth_generation_spending_key(0).into();
    let change0: SpendingKey = entropy.nth_symmetric_key(0).into();
    let stranger: SpendingKey = GenerationSpendingKey::derive_from_seed(rand::rng().random()).into();

    // Block 1: two coins of ours between strangers' outputs.
    let (t1, tn1) = payment(&stranger, 3);
    let (m1, n1) = payment(&gen0, 7);
    let (t2, tn2) = payment(&stranger, 1);
    let (m2, n2) = payment(&gen0, 2);
    let b1 = block_after(&genesis, vec![t1, m1, t2, m2], vec![], vec![tn1, n1, tn2, n2]);
    let r = w.apply_blocks(vec![rpc(&b1)]).unwrap();
    assert_eq!(r.received, 2);
    assert!(r.proofs_dropped.is_none());
    assert_eq!(proofs_hold(&w, &b1), 2);

    // Block 2: only strangers; the proofs move with the set.
    let (t3, tn3) = payment(&stranger, 4);
    let b2 = block_after(&b1, vec![t3], vec![], vec![tn3]);
    w.apply_blocks(vec![rpc(&b2)]).unwrap();
    assert_eq!(proofs_hold(&w, &b2), 2);

    // Block 3: spend the 7 with a real removal record made from our own
    // proof; 4 back as change. The 2 and the change keep proofs.
    let coin = w.state().coins.iter().find(|c| c.utxo.get_native_currency_amount() == NativeCurrencyAmount::coins(7)).unwrap().clone();
    let msa2 = b2.mutator_set_accumulator_after().unwrap();
    let spend = msa2.drop(Tip5::hash(&coin.utxo), coin.membership_proof.as_ref().unwrap());
    let (change, change_note) = payment(&change0, 4);
    let b3 = block_after(&b2, vec![change], vec![spend], vec![change_note]);
    let r = w.apply_blocks(vec![rpc(&b3)]).unwrap();
    assert_eq!((r.received, r.spent), (1, 1));
    assert!(r.proofs_dropped.is_none(), "{:?}", r.proofs_dropped);
    assert_eq!(proofs_hold(&w, &b3), 2);
    assert!(w.state().coins.iter().find(|c| c.aocl_index == coin.aocl_index).unwrap().membership_proof.is_none());

    // Through JSON and back, still current.
    let json = serde_json::to_string(w.state()).unwrap();
    let state: WalletState = serde_json::from_str(&json).unwrap();
    let w = LightWallet::resume(PHRASE, state).unwrap();
    assert_eq!(proofs_hold(&w, &b3), 2);
}

#[test]
fn a_wallet_without_the_set_takes_it_from_the_next_block() {
    let genesis = Block::genesis(NETWORK);
    let mut w = wallet_at(&genesis); // sync point only: set unknown
    assert!(w.state().mutator_set.is_none());
    let entropy = WalletEntropy::from_phrase(PHRASE.split_whitespace()).unwrap();
    let gen0: SpendingKey = entropy.nth_generation_spending_key(0).into();
    let (m1, n1) = payment(&gen0, 7);
    let b1 = block_after(&genesis, vec![m1], vec![], vec![n1]);
    w.apply_blocks(vec![rpc(&b1)]).unwrap();
    // That coin has no proof of its own (the node is asked for it) ...
    assert_eq!(proofs_hold(&w, &b1), 0);
    // ... but the next one does.
    let (m2, n2) = payment(&gen0, 2);
    let b2 = block_after(&b1, vec![m2], vec![], vec![n2]);
    w.apply_blocks(vec![rpc(&b2)]).unwrap();
    assert_eq!(proofs_hold(&w, &b2), 1);
}

/// A claim to the claimer (docs/watchtower.md), end to end in the wallet: the claimer's terms
/// make the lock's claim-to variants; a claim built with no key passes the witness check
/// proving makes (lock script on the kernel, then Neptune's own rules); its only output is the claimer's coin at the variant's
/// fee; and the claimer's wallet finds that coin from the block, under its claim-to key, with
/// the address window untouched, and still holds it when resumed from its saved state.
#[tokio::test]
async fn a_claim_to_pays_the_claimers_wallet_which_finds_its_coin() {
    use crate::swap::{build_htlc_claim_to, hex, new_secret, HtlcNote};
    let genesis = Block::genesis(NETWORK);
    let mut claimer = wallet_at(&genesis);
    let terms = claimer.claim_to_terms().unwrap();
    assert!(terms.key_index >= CLAIM_TO_KEY_BASE);
    assert_ne!(claimer.claim_to_terms().unwrap().address, terms.address, "a fresh address per lock");
    let giver = LightWallet::from_phrase(&crate::new_phrase().join(" "), NETWORK).unwrap();
    let (secret, hash_lock) = new_secret();
    let five = NativeCurrencyAmount::coins(5);
    let mut note = HtlcNote {
        hash_lock: hex(&hash_lock),
        refund_after_ms: 1_900_000_000_000,
        claim_lock: claimer.swap_lock(0).to_hex(),
        refund_lock: giver.swap_lock(0).to_hex(),
        amount: "5".into(),
        utxo: Utxo::new_native_currency(Digest::default(), five),
        sender_randomness: rand::rng().random(),
        receiver_preimage: rand::rng().random(),
        claim_to: Some(terms.clone()),
    };
    note.utxo = Utxo::new_native_currency(note.htlc().unwrap().program().hash(), five);
    note.check().unwrap();
    assert_eq!(note.htlc().unwrap().claim_to.len(), 4, "one variant a fee step");

    // The lock in a mutator set, and the claim to built with no key.
    let mut msa = MutatorSetAccumulator::default();
    let membership = msa.prove(Tip5::hash(&note.utxo), note.sender_randomness, note.receiver_preimage);
    msa.add(&note.addition_record());
    let witness = build_htlc_claim_to(&note, secret, 1, membership.clone(), msa.clone(), NETWORK, 1_800_000_000_000).unwrap();
    crate::send::check_witness(&witness).await.expect("the claim to holds as proving checks it");
    let (fee, _, record) = terms.records(five).unwrap()[1].clone();
    assert_eq!(witness.kernel.outputs, vec![record], "exactly the claimer's coin");
    assert_eq!(witness.kernel.fee, fee);
    // The wrong secret makes a witness Neptune refuses.
    let wrong = build_htlc_claim_to(&note, [7; 32], 1, membership.clone(), msa.clone(), NETWORK, 1_800_000_000_000).unwrap();
    assert!(crate::send::check_witness(&wrong).await.is_err(), "the wrong secret");
    assert!(build_htlc_claim_to(&note, secret, 9, membership, msa, NETWORK, 1_800_000_000_000).is_err(), "no such fee step");

    // The claimer's wallet finds the coin from the claim's block, under its claim-to key.
    let b1 = block_after(&genesis, witness.kernel.outputs.clone(), vec![], witness.kernel.announcements.clone());
    assert_eq!(claimer.apply_blocks(vec![rpc(&b1)]).unwrap().received, 1);
    assert_eq!(claimer.balance(u64::MAX).total, "4.7");
    assert!(claimer.state().coins.iter().any(|c| c.key_index == terms.key_index));
    assert_eq!(claimer.state().issued[0], 0, "the address window did not move");
    let resumed = LightWallet::resume(PHRASE, claimer.state().clone()).unwrap();
    assert_eq!(resumed.balance(u64::MAX).total, "4.7");
    assert_eq!(resumed.state().claim_to_keys.len(), 2);
    // From the phrase alone the coin is not seen until the lock's note names its key.
    let mut restored = wallet_at(&genesis);
    restored.apply_blocks(vec![rpc(&b1)]).unwrap();
    assert_eq!(restored.balance(u64::MAX).total, "0");
    let mut restored = wallet_at(&genesis);
    restored.claim_to_key_seen(terms.key_index).unwrap();
    restored.apply_blocks(vec![rpc(&b1)]).unwrap();
    assert_eq!(restored.balance(u64::MAX).total, "4.7");
}
