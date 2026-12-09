//! The Neptune HTLC leg without a node: notes, locks, locating and the early
//! refusals. The full lock → claim / refund round trip runs on regtest.

use neptune_consensus::block::Block;
use neptune_consensus::transaction::utxo::Utxo;
use neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount;
use neptune_mutator_set::mutator_set_accumulator::MutatorSetAccumulator;
use neptune_mutator_set::removal_record::RemovalRecord;
use neptune_primitives::network::Network;
use neptune_rpc_api::model::block::body::RpcMutatorSetAccumulator;
use neptune_rpc_api::model::wallet::block::RpcWalletBlock;
use neptune_rpc_api::model::wallet::mutator_set::RpcMsMembershipSnapshot;
use neptune_wallet::mock_block::block_with_puts;
use tasm_lib::prelude::{Digest, Tip5};

use crate::swap::{hex, locate, new_secret, spent_in, AdditionRecord, HtlcNote, HtlcSpend, Located};
use crate::LightWallet;

const PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon \
                      abandon abandon abandon abandon abandon abandon abandon abandon agent";
const T: u64 = 1_800_000_000_000;

fn wallet(phrase: &str) -> LightWallet {
    LightWallet::from_phrase(phrase, Network::Main).unwrap()
}

/// Another seed, fresh each run.
fn other() -> LightWallet {
    wallet(&crate::new_phrase().join(" "))
}

/// A note as the giver's wallet would make it: 5 NPT, claimable by `receiver`'s
/// swap key 0, refundable to `giver`'s swap key 0 from `T`.
fn note(giver: &LightWallet, receiver: &LightWallet) -> HtlcNote {
    let (_, hash_lock) = new_secret();
    let mut note = HtlcNote {
        hash_lock: hex(&hash_lock),
        refund_after_ms: T,
        claim_lock: receiver.swap_lock(0).to_hex(),
        refund_lock: giver.swap_lock(0).to_hex(),
        amount: "5".into(),
        utxo: Utxo::new_native_currency(Digest::default(), NativeCurrencyAmount::coins(5)),
        sender_randomness: rand::random(),
        receiver_preimage: rand::random(),

        claim_to: None,
    };
    note.utxo = Utxo::new_native_currency(note.htlc().unwrap().program().hash(), NativeCurrencyAmount::coins(5));
    note
}

#[test]
fn swap_locks_come_from_the_seed() {
    let (a, a_again, b) = (wallet(PHRASE), wallet(PHRASE), other());
    assert_eq!(a.swap_lock(0), a_again.swap_lock(0), "a restored seed has the same swap keys");
    assert_ne!(a.swap_lock(0), a.swap_lock(1));
    assert_ne!(a.swap_lock(0), b.swap_lock(0));
    // One stable solver key per seed, apart from the swap keys.
    assert_eq!(a.solver_key_seed(), a_again.solver_key_seed());
    assert_ne!(a.solver_key_seed(), b.solver_key_seed());
}

#[test]
fn a_note_checks_its_lock_script_and_amount() {
    let (giver, receiver) = (wallet(PHRASE), other());
    let good = note(&giver, &receiver);
    good.check().unwrap();

    let mut more = good.clone();
    more.amount = "6".into();
    assert!(more.check().is_err(), "the stated amount must be the coin's");

    let mut other_terms = good.clone();
    other_terms.refund_after_ms += 1;
    assert!(other_terms.check().is_err(), "other terms make another lock script");

    let json = serde_json::to_string(&good).unwrap();
    assert_eq!(serde_json::from_str::<HtlcNote>(&json).unwrap(), good);
}

#[test]
fn locate_finds_the_lock_in_its_block() {
    let (giver, receiver) = (wallet(PHRASE), other());
    let note = note(&giver, &receiver);
    let genesis = Block::genesis(Network::Main);
    let empty = block_with_puts(Network::Main, &genesis, vec![], vec![]);
    let with_lock = block_with_puts(Network::Main, &empty, vec![rand::random(), note.addition_record()], vec![]);
    let blocks: Vec<RpcWalletBlock> = [&empty, &with_lock].map(RpcWalletBlock::from).to_vec();

    let found = locate(&note, &blocks).expect("the lock is in the second block");
    assert_eq!(found.height, 2);
    let prior = with_lock.body().num_aocl_leafs_prior();
    let outputs = &with_lock.body().transaction_kernel.outputs;
    let position = outputs.iter().position(|o| *o == note.addition_record()).unwrap() as u64;
    assert_eq!(found.aocl_index, prior + position);
    assert!(locate(&note, &blocks[..1]).is_none());
}

#[test]
fn a_refund_before_its_time_is_refused_before_anything_else() {
    let (mut giver, mut receiver) = (wallet(PHRASE), other());
    let note = note(&giver, &receiver);
    let snapshot = RpcMsMembershipSnapshot {
        synced_height: 0u64.into(),
        synced_hash: Digest::default(),
        synced_mutator_set: RpcMutatorSetAccumulator::from(&MutatorSetAccumulator::default()),
        membership_proofs: vec![],
    };
    let at = Located { height: 1, aocl_index: 0 };
    let err = giver
        .build_htlc_spend(&note, at, HtlcSpend::Refund { refund_index: 0 }, "0.05", snapshot.clone(), T - 1)
        .unwrap_err()
        .to_string();
    assert!(err.contains("refund opens"), "{err}");
    // A claim is not time-bound; it gets as far as the missing membership proof.
    let err = receiver
        .build_htlc_spend(&note, at, HtlcSpend::Claim { preimage: [0; 32], claim_index: 0 }, "0.05", snapshot, T - 1)
        .unwrap_err()
        .to_string();
    assert!(err.contains("membership proof"), "{err}");
    let _ = Tip5::hash(&note.utxo);
}

#[test]
fn a_spend_is_ours_when_its_block_holds_our_output() {
    let (giver, receiver) = (wallet(PHRASE), other());
    let note = note(&giver, &receiver);
    let at = Located { height: 1, aocl_index: 0 };
    let spend = RemovalRecord { absolute_indices: LightWallet::htlc_index_set(&note, at), target_chunks: Default::default() };
    let ours: AdditionRecord = rand::random();
    let block = block_with_puts(Network::Main, &Block::genesis(Network::Main), vec![rand::random(), ours], vec![spend]);
    let blocks = [RpcWalletBlock::from(&block)];
    assert_eq!(spent_in(&note, at, &blocks, &[rand::random(), ours]), Some((1, true)));
    assert_eq!(spent_in(&note, at, &blocks, &[rand::random()]), Some((1, false)), "spent by the other party");
    assert_eq!(spent_in(&note, Located { aocl_index: 1, ..at }, &blocks, &[ours]), None, "another coin");
}

#[test]
fn each_claim_or_refund_pays_a_key_of_its_own() {
    let (giver, mut receiver) = (wallet(PHRASE), other());
    let (first, second) = (note(&giver, &receiver), note(&giver, &receiver));
    // A spend refused by its checks takes no key.
    let snapshot = RpcMsMembershipSnapshot {
        synced_height: 0u64.into(),
        synced_hash: Digest::default(),
        synced_mutator_set: RpcMutatorSetAccumulator::from(&MutatorSetAccumulator::default()),
        membership_proofs: vec![],
    };
    let at = Located { height: 1, aocl_index: 0 };
    assert!(receiver.build_htlc_spend(&first, at, HtlcSpend::Claim { preimage: [0; 32], claim_index: 0 }, "0.05", snapshot, T).is_err());
    assert_eq!(receiver.state().next_change, 0);
    // Two locks, two keys; the same lock built again, the same key.
    let key = |n: &HtlcNote| n.addition_record().canonical_commitment.to_hex();
    let a = receiver.spend_key_index(key(&first));
    let b = receiver.spend_key_index(key(&second));
    assert_ne!(a, b);
    assert_eq!(receiver.spend_key_index(key(&first)), a, "a rebuilt spend pays its first key");
    assert_eq!(receiver.state().next_change, 2, "ordinary change never takes them again");
}

#[test]
fn lock_records_ride_in_announcements_and_their_keys_come_from_the_seed() {
    use crate::swap::{record_announcement, record_bytes, ONE_NOTE_KEY};
    for len in [0usize, 1, 6, 7, 8, 500] {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 255) as u8).collect();
        let a = record_announcement(&bytes);
        assert_eq!(a.message.len(), 3 + len.div_ceil(7));
        assert_eq!(record_bytes(&a), Some(bytes), "{len} bytes");
    }
    let mut cut = record_announcement(&[1; 20]);
    cut.message.pop();
    assert_eq!(record_bytes(&cut), None, "a record cut short is none");
    // The same seed gives the same keys, and every key is its own.
    let (a, b) = (wallet(PHRASE), wallet(PHRASE));
    assert_eq!(a.record_key(), b.record_key());
    assert_eq!(a.note_key_secret(3), b.note_key_secret(3));
    let keys = [a.record_key(), a.note_key_secret(0), a.note_key_secret(1), a.note_key_secret(ONE_NOTE_KEY), a.solver_key_seed(), other().record_key()];
    for (i, x) in keys.iter().enumerate() {
        assert!(keys[i + 1..].iter().all(|y| y != x), "key {i} repeats");
    }
}

/// The claim-to path against a real Neptune kernel: the lock script, given the leaves
/// `claim_to_variant` works out, accepts a kernel whose outputs are exactly the claimer's record
/// and whose fee is the variant's, and refuses one with another fee, an extra output, or two
/// such records (two locks bundled for their fees).
#[test]
fn a_claim_to_holds_against_a_real_kernel() {
    use htlc::{public_input, Spend};
    use neptune_consensus::transaction::transaction_kernel::{TransactionKernelField, TransactionKernelProxy};
    use neptune_primitives::mast_hash::MastHash;
    use neptune_primitives::timestamp::Timestamp;
    use tasm_lib::triton_vm::prelude::{bfe, BFieldElement, VM};

    let record = AdditionRecord::new(Tip5::hash_varlen(&[bfe!(42)]));
    let other = AdditionRecord::new(Tip5::hash_varlen(&[bfe!(43)]));
    let fees = [NativeCurrencyAmount::coins_from_str("0.2").unwrap(), NativeCurrencyAmount::coins_from_str("0.5").unwrap()];
    let preimage = [9u8; 32];
    let htlc = htlc::Htlc {
        hash_lock: crate::swap::hash_lock(&preimage),
        refund_after: 1_800_000_000_000,
        claim_lock: Tip5::hash_varlen(&[bfe!(1)]),
        refund_lock: Tip5::hash_varlen(&[bfe!(2)]),
        claim_to: fees.iter().map(|f| crate::swap::claim_to_variant(record, *f)).collect(),
    };
    let kernel = |outputs: Vec<AdditionRecord>, fee: NativeCurrencyAmount| {
        TransactionKernelProxy {
            inputs: vec![],
            outputs,
            announcements: vec![],
            fee,
            coinbase: None,
            timestamp: Timestamp::millis(1_700_000_000_000),
            mutator_set_hash: Default::default(),
            merge_bit: false,
        }
        .into_kernel()
    };
    let runs = |k: &neptune_consensus::transaction::transaction_kernel::TransactionKernel, variant: usize| {
        let spend = Spend::ClaimTo {
            preimage,
            variant,
            outputs_path: k.mast_path(TransactionKernelField::Outputs),
            fee_path: k.mast_path(TransactionKernelField::Fee),
        };
        VM::run(htlc.program(), public_input(k.mast_hash()), htlc.witness(&spend)).is_ok()
    };
    assert!(runs(&kernel(vec![record], fees[0]), 0), "the claimer's record, the variant's fee");
    assert!(runs(&kernel(vec![record], fees[1]), 1));
    assert!(!runs(&kernel(vec![record], fees[1]), 0), "another fee than the variant's");
    assert!(!runs(&kernel(vec![record], NativeCurrencyAmount::coins_from_str("0.1").unwrap()), 0), "a lower fee");
    assert!(!runs(&kernel(vec![record, other], fees[0]), 0), "an extra output beside the record");
    assert!(!runs(&kernel(vec![record, record], fees[0]), 0), "two locks' records bundled");
    assert!(!runs(&kernel(vec![other], fees[0]), 0), "someone else's record");
}
