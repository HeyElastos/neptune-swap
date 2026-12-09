//! The Neptune leg of an atomic swap: lock NPT in the HTLC lock script
//! (`crates/htlc`), claim it with the preimage, or refund it after the timeout.
//!
//! The lock output carries no on-chain notification. Its opening data travels
//! to the counterparty off-chain as an [`HtlcNote`]; nothing on chain ties the
//! output to either party.
//!
//! Claim and refund secrets come from the seed (domain-separated sender
//! randomness at heights no block will reach), so a restored seed can still
//! claim or refund. Only their hashes (the locks) ever leave the wallet.

use anyhow::{bail, ensure, Context, Result};
pub use htlc::hash_lock;
use htlc::{Htlc, Spend};
use neptune_consensus::transaction::announcement::Announcement;
use neptune_consensus::transaction::lock_script::LockScriptAndWitness;
use neptune_consensus::transaction::primitive_witness::PrimitiveWitness;
use neptune_consensus::transaction::transaction_kernel::TransactionKernelField;
use neptune_consensus::transaction::utxo::{Coin, Utxo};
pub use neptune_mutator_set::addition_record::AdditionRecord;
use neptune_mutator_set::commit;
use neptune_mutator_set::mutator_set_accumulator::MutatorSetAccumulator;
use neptune_mutator_set::removal_record::absolute_index_set::AbsoluteIndexSet;
use neptune_primitives::block_height::BlockHeight;
use neptune_primitives::mast_hash::MastHash;
use neptune_primitives::timestamp::Timestamp;
use neptune_rpc_api::model::wallet::block::RpcWalletBlock;
use neptune_rpc_api::model::wallet::mutator_set::RpcMsMembershipSnapshot;
use neptune_consensus::block::block_kernel::BlockKernel;
use neptune_wallet::address::SpendingKey;
use neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount;
use neptune_wallet::transaction_details::TransactionDetails;
use neptune_wallet::transaction_output::TxOutput;
use neptune_wallet::unlocked_utxo::UnlockedUtxo;
use serde::{Deserialize, Serialize};
use tasm_lib::prelude::{Digest, Tip5};

use crate::send::{parse_amount, SpendPlan};
use crate::{npt, LightWallet};

/// Everything the counterparty needs to check and later spend the lock: the
/// terms (which fix the lock script) and the coin's opening data.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HtlcNote {
    /// SHA-256 of the secret, hex.
    pub hash_lock: String,
    /// Kernel timestamp (ms) from which the refund opens.
    pub refund_after_ms: u64,
    pub claim_lock: String,
    pub refund_lock: String,
    pub amount: String,
    pub utxo: Utxo,
    pub sender_randomness: Digest,
    pub receiver_preimage: Digest,
    /// Where a claim to the claimer pays, when the lock has a claim-to path
    /// (docs/watchtower.md): its variants follow from these terms and the amount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_to: Option<ClaimToTerms>,
}

/// The fee steps of a lock's claim-to variants, rising as a claim fee does toward the deadline
/// (intents-protocol `npt_claim_fee`).
pub const CLAIM_TO_FEES: [&str; 4] = ["0.2", "0.3", "0.4", "0.5"];

/// Where a claim to the claimer pays: the claimer's own Generation address, fresh for the
/// lock (`key_index`; public, enough to make the coin and its on-chain notice, not to spend
/// it), and the sender randomness, both fixed by the claimer's wallet when it accepts.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClaimToTerms {
    pub key_index: u64,
    /// The address, bech32m.
    pub address: String,
    pub lock_script_hash: Digest,
    pub receiver_digest: Digest,
    pub sender_randomness: Digest,
}

impl ClaimToTerms {
    /// The claimer's coin for each fee step that leaves something of `amount`: the fee and
    /// the coin's addition record.
    pub fn records(&self, amount: NativeCurrencyAmount) -> Result<Vec<(NativeCurrencyAmount, Utxo, AdditionRecord)>> {
        let mut out = vec![];
        for fee in CLAIM_TO_FEES {
            let fee = parse_amount(fee)?;
            if amount > fee {
                let utxo = Utxo::new_native_currency(self.lock_script_hash, amount + -fee);
                let record = commit(Tip5::hash(&utxo), self.sender_randomness, self.receiver_digest);
                out.push((fee, utxo, record));
            }
        }
        Ok(out)
    }

    /// The claim-to variants a lock of `amount` carries for these terms.
    pub fn variants(&self, amount: NativeCurrencyAmount) -> Result<Vec<htlc::ClaimTo>> {
        Ok(self.records(amount)?.into_iter().map(|(fee, _, record)| claim_to_variant(record, fee)).collect())
    }
}

/// A claim-to variant of a lock (docs/watchtower.md): the claim's outputs are exactly the
/// claimer's one coin `record`, and its fee is `fee`. Its kernel leaves, as neptune-core hashes
/// them (`MastHash::merkle_tree`: each leaf is `hash_varlen` of the field's encoding).
pub fn claim_to_variant(record: AdditionRecord, fee: neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount) -> htlc::ClaimTo {
    use tasm_lib::twenty_first::math::bfield_codec::BFieldCodec;
    htlc::ClaimTo { outputs_leaf: Tip5::hash_varlen(&vec![record].encode()), fee_leaf: Tip5::hash_varlen(&fee.encode()) }
}

impl HtlcNote {
    pub fn htlc(&self) -> Result<Htlc> {
        let hash_lock: [u8; 32] = hex_bytes(&self.hash_lock)?.try_into().map_err(|_| anyhow::anyhow!("a hash lock is 32 bytes"))?;
        Ok(Htlc {
            hash_lock,
            refund_after: self.refund_after_ms,
            claim_lock: Digest::try_from_hex(&self.claim_lock).context("claim lock")?,
            refund_lock: Digest::try_from_hex(&self.refund_lock).context("refund lock")?,
            claim_to: match &self.claim_to {
                Some(terms) => terms.variants(parse_amount(&self.amount)?)?,
                None => vec![],
            },
        })
    }

    pub fn addition_record(&self) -> AdditionRecord {
        commit(Tip5::hash(&self.utxo), self.sender_randomness, self.receiver_preimage.hash())
    }

    /// The note describes exactly the agreed lock: its UTXO is locked by the
    /// HTLC program of these terms and holds exactly one native-currency coin
    /// of `amount` NPT and no other coin. Another coin (under a type script the
    /// receiver's prover cannot satisfy) would make the lock unspendable while
    /// still adding up to the amount. (The full check, with the block, is
    /// swap-guard's.)
    pub fn check(&self) -> Result<()> {
        let htlc = self.htlc()?;
        ensure!(self.utxo.lock_script_hash() == htlc.program().hash(), "the coin is not locked by these terms");
        let expected = Coin::new_native_currency(parse_amount(&self.amount)?);
        ensure!(self.utxo.coins() == [expected], "the lock does not hold exactly one native coin of the stated amount");
        ensure!(!self.utxo.is_timelocked(), "the coin is time-locked");
        Ok(())
    }

    fn index_set(&self, aocl_index: u64) -> AbsoluteIndexSet {
        AbsoluteIndexSet::compute(Tip5::hash(&self.utxo), self.sender_randomness, self.receiver_preimage, aocl_index)
    }
}

/// Where a note's coin landed: its block and position in the AOCL.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Located {
    pub height: u64,
    pub aocl_index: u64,
}

/// A lock record on chain: flagged as a symmetric-key notification with a receiver tag no
/// key has, so no wallet takes it for a coin, then its length in bytes and 7 bytes a word.
pub fn record_announcement(bytes: &[u8]) -> Announcement {
    use tasm_lib::triton_vm::prelude::BFieldElement;
    let tag = BFieldElement::new(rand::random::<u64>());
    let mut message = vec![BFieldElement::new(RECORD_FLAG), tag, BFieldElement::new(bytes.len() as u64)];
    message.extend(bytes.chunks(7).map(|chunk| {
        let mut word = [0u8; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        BFieldElement::new(u64::from_le_bytes(word))
    }));
    Announcement { message }
}

/// The flag of a symmetric-key notification, which lock records wear.
const RECORD_FLAG: u64 = 80;

/// The bytes of a lock record, if `announcement` has the form of one.
pub fn record_bytes(announcement: &Announcement) -> Option<Vec<u8>> {
    let [flag, _tag, len, words @ ..] = announcement.message.as_slice() else { return None };
    let len = usize::try_from(len.value()).ok()?;
    if flag.value() != RECORD_FLAG || words.len() != len.div_ceil(7) || len > 64 * 1024 {
        return None;
    }
    let mut bytes = Vec::with_capacity(words.len() * 7);
    for word in words {
        let word = word.value().to_le_bytes();
        if word[7] != 0 {
            return None;
        }
        bytes.extend_from_slice(&word[..7]);
    }
    bytes.truncate(len);
    Some(bytes)
}

/// Every lock record in `block`.
pub fn block_records(block: &RpcWalletBlock) -> Vec<Vec<u8>> {
    let kernel: BlockKernel = block.kernel.clone().into();
    kernel.body.transaction_kernel.announcements.iter().filter_map(record_bytes).collect()
}

/// Finds the note's coin among `blocks` (as `wallet_getBlocks` returns them).
pub fn locate(note: &HtlcNote, blocks: &[RpcWalletBlock]) -> Option<Located> {
    let record = note.addition_record();
    blocks.iter().find_map(|block| {
        let kernel: BlockKernel = block.kernel.clone().into();
        let outputs = &kernel.body.transaction_kernel.outputs;
        let position = outputs.iter().position(|o| *o == record)?;
        Some(Located {
            height: kernel.header.height.into(),
            aocl_index: kernel.body.num_aocl_leafs_prior() + position as u64,
        })
    })
}

/// The block among `blocks` that spends the note's coin (at `at`), if any: its height, and
/// whether that block also holds one of `ours`, the outputs of this wallet's own claims and
/// refunds (a coin is spent once, so the block holds no other spend of it).
pub fn spent_in(note: &HtlcNote, at: Located, blocks: &[RpcWalletBlock], ours: &[AdditionRecord]) -> Option<(u64, bool)> {
    let index_set = note.index_set(at.aocl_index);
    blocks.iter().find_map(|block| {
        let kernel: BlockKernel = block.kernel.clone().into();
        let tx = &kernel.body.transaction_kernel;
        tx.inputs
            .iter()
            .any(|rr| rr.absolute_indices == index_set)
            .then(|| (kernel.header.height.into(), tx.outputs.iter().any(|o| ours.contains(o))))
    })
}

/// How a lock is spent.
pub enum HtlcSpend {
    /// By the receiver, with the secret's preimage.
    Claim { preimage: [u8; 32], claim_index: u64 },
    /// By the giver, from the refund time on.
    Refund { refund_index: u64 },
}

const SWAP_DOMAIN: &[u8] = b"neptune-intents/htlc-secret/v1";
const SOLVER_DOMAIN: &[u8] = b"neptune-swap/solver-key/v1";
const RECORD_DOMAIN: &[u8] = b"neptune-swap/lock-record-key/v1";
const NOTE_KEY_DOMAIN: &[u8] = b"neptune-swap/note-key/v1";

/// The note key a solver names in every quote (one key for all its swaps: it answers more
/// quotes than any search could cover); apps name the key at their claim-key index.
pub const ONE_NOTE_KEY: u64 = 1 << 32;

impl LightWallet {
    /// The secret behind swap key `index`. Derived from the seed at a block
    /// height no chain reaches, so it is never some output's sender randomness.
    fn swap_secret(&self, index: u64) -> Digest {
        let domain = Tip5::hash_varlen(&SWAP_DOMAIN.iter().map(|b| u64::from(*b).into()).collect::<Vec<_>>());
        // BlockHeight clamps at the field's largest element: count down from there.
        let height = BlockHeight::from(tasm_lib::triton_vm::prelude::BFieldElement::MAX - index);
        self.entropy.generate_sender_randomness(height, domain)
    }

    /// The seed of this wallet's long-lived solver signing key (Ed25519): the
    /// same seed always gives the same solver DID, so offers and reputation
    /// survive a restore. Its own domain, and heights below the swap keys'.
    pub fn solver_key_seed(&self) -> [u8; 32] {
        use sha2::Digest as _;
        let domain = Tip5::hash_varlen(&SOLVER_DOMAIN.iter().map(|b| u64::from(*b).into()).collect::<Vec<_>>());
        let height = BlockHeight::from(tasm_lib::triton_vm::prelude::BFieldElement::MAX - (1u64 << 40));
        let secret = self.entropy.generate_sender_randomness(height, domain);
        let mut hasher = sha2::Sha256::new();
        hasher.update(SOLVER_DOMAIN);
        for e in secret.values() {
            hasher.update(e.value().to_le_bytes());
        }
        hasher.finalize().into()
    }

    /// 32 bytes of this seed's own, for `domain`, at a height of their own far below every
    /// other key's (`base` + `index` down from the field's largest element).
    fn seed_bytes(&self, domain: &[u8], base: u64, index: u64) -> [u8; 32] {
        use sha2::Digest as _;
        let tag = Tip5::hash_varlen(&domain.iter().map(|b| u64::from(*b).into()).collect::<Vec<_>>());
        let height = BlockHeight::from(tasm_lib::triton_vm::prelude::BFieldElement::MAX - base - index);
        let secret = self.entropy.generate_sender_randomness(height, tag);
        let mut hasher = sha2::Sha256::new();
        hasher.update(domain);
        for e in secret.values() {
            hasher.update(e.value().to_le_bytes());
        }
        hasher.finalize().into()
    }

    /// The key that seals this wallet's own records of its swap locks (on chain, in each
    /// lock's transaction): the seed alone opens them again.
    pub fn record_key(&self) -> [u8; 32] {
        self.seed_bytes(RECORD_DOMAIN, 1 << 41, 0)
    }

    /// The secret of note key `index` (X25519): a lock's note is sealed on chain to its
    /// public half, named by this wallet as the NPT receiver.
    pub fn note_key_secret(&self, index: u64) -> [u8; 32] {
        self.seed_bytes(NOTE_KEY_DOMAIN, 1 << 42, index)
    }

    /// The lock (hash of the secret) of swap key `index`: what this wallet
    /// gives the counterparty as its claim or refund key.
    pub fn swap_lock(&self, index: u64) -> Digest {
        htlc::spending_lock(self.swap_secret(index))
    }

    /// Locks `plan.amount` in the HTLC with these terms (the refund lock is
    /// this wallet's swap key `refund_index`), change back to the wallet.
    pub fn build_htlc_lock(
        &mut self,
        plan: &SpendPlan,
        hash_lock: [u8; 32],
        refund_after_ms: u64,
        claim_lock: Digest,
        refund_index: u64,
        basis: crate::send::SpendBasis,
        now_ms: u64,
        again: Option<&HtlcNote>,
        claim_to: Option<ClaimToTerms>,
        records: impl FnOnce(&HtlcNote) -> Result<Vec<Announcement>>,
    ) -> Result<(TransactionDetails, HtlcNote)> {
        let variants = match &claim_to {
            Some(terms) => terms.variants(plan.amount)?,
            None => vec![],
        };
        let htlc = Htlc { hash_lock, refund_after: refund_after_ms, claim_lock, refund_lock: self.swap_lock(refund_index), claim_to: variants };
        let utxo = Utxo::new_native_currency(htlc.program().hash(), plan.amount);
        // A lock made again is the very same coin: whichever of the two transactions lands,
        // the note both sides hold finds it.
        let (receiver_preimage, sender_randomness) = match again {
            Some(note) => {
                ensure!(note.utxo == utxo && note.hash_lock == hex(&hash_lock) && note.refund_after_ms == refund_after_ms && note.claim_to == claim_to, "a lock made again must be the same lock");
                (note.receiver_preimage, note.sender_randomness)
            }
            None => {
                let receiver_preimage: Digest = rand::random();
                let height = BlockHeight::from(basis.height);
                (receiver_preimage, self.entropy.generate_sender_randomness(height, receiver_preimage.hash()))
            }
        };
        let note = HtlcNote {
            hash_lock: hex(&hash_lock),
            refund_after_ms,
            claim_lock: claim_lock.to_hex(),
            refund_lock: htlc.refund_lock.to_hex(),
            amount: npt(plan.amount),
            utxo: utxo.clone(),
            sender_randomness,
            receiver_preimage,
            claim_to,
        };
        // No on-chain notification: the note goes to the counterparty directly.
        let output = TxOutput::no_notification_as_change(utxo, sender_randomness, receiver_preimage.hash());
        let (details, _) = self.build_spend(plan, basis, output, now_ms)?;
        // The lock's records ride in its own transaction: whoever holds a seed of the swap
        // can finish it from the chain alone.
        let details = details.with_announcements(records(&note)?);
        Ok((details, note))
    }

    /// Whether the node's membership proof of a located lock verifies against the node's
    /// mutator set: a lock whose filter indices a block composer set is in no such proof.
    pub fn htlc_member(note: &HtlcNote, located: Located, snapshot: &RpcMsMembershipSnapshot) -> bool {
        let Some(proof) = snapshot.membership_proofs.first() else { return false };
        let mutator_set: MutatorSetAccumulator = snapshot.synced_mutator_set.clone().into();
        proof
            .clone()
            .extract_ms_membership_proof(located.aocl_index, note.sender_randomness, note.receiver_preimage)
            .is_some_and(|membership| mutator_set.verify(Tip5::hash(&note.utxo), &membership))
    }

    /// Spends a located lock to this wallet's receiving address, less `fee`.
    /// Returns the assembled primitive witness (prove it with
    /// `send::prove_witness`): a refund's witness commits to that kernel.
    pub fn build_htlc_spend(
        &mut self,
        note: &HtlcNote,
        located: Located,
        spend: HtlcSpend,
        fee: &str,
        snapshot: RpcMsMembershipSnapshot,
        now_ms: u64,
    ) -> Result<PrimitiveWitness> {
        note.check()?;
        let htlc = note.htlc()?;
        if let HtlcSpend::Refund { .. } = spend {
            ensure!(now_ms >= htlc.refund_after, "the refund opens at {} (ms)", htlc.refund_after);
        }
        let fee = parse_amount(fee)?;
        let amount = note.utxo.get_native_currency_amount();
        ensure!(amount > fee, "the fee would take the whole lock");
        ensure!(snapshot.membership_proofs.len() == 1, "expected one membership proof");
        let mutator_set: MutatorSetAccumulator = snapshot.synced_mutator_set.clone().into();
        let membership = snapshot.membership_proofs[0]
            .clone()
            .extract_ms_membership_proof(located.aocl_index, note.sender_randomness, note.receiver_preimage)
            .context("the node's membership proof does not cover the lock")?;
        ensure!(mutator_set.verify(Tip5::hash(&note.utxo), &membership), "the lock's membership proof does not verify");

        // A Symmetric key of this lock's own, announced on chain as change is:
        // no stable address links one wallet's claims and refunds. Taken only
        // after every check above, and reused if this spend is built again.
        let index = self.spend_key_index(note.addition_record().canonical_commitment.to_hex());
        let key: SpendingKey = self.entropy.nth_symmetric_key(index).into();
        let address = key.to_address();
        let height = BlockHeight::from(snapshot.synced_height);
        let output = TxOutput::onchain_native_currency_as_change(
            amount + -fee,
            self.entropy.generate_sender_randomness(height, address.privacy_digest()),
            address,
        );
        let timestamp = Timestamp::millis(now_ms);
        let details_with = |witness| {
            let input = UnlockedUtxo::unlock(
                note.utxo.clone(),
                LockScriptAndWitness::new_with_nondeterminism(htlc.program(), witness),
                membership.clone(),
            );
            TransactionDetails::new(vec![input], vec![output.clone()], fee, None, timestamp, mutator_set.clone(), self.state.network)
        };
        Ok(match spend {
            HtlcSpend::Claim { preimage, claim_index } => {
                details_with(htlc.witness(&Spend::Claim { preimage, secret: self.swap_secret(claim_index) })).primitive_witness()
            }
            HtlcSpend::Refund { refund_index } => {
                // The witness proves the kernel's timestamp. Assemble the
                // witness once (each assembly re-encrypts the notifications, so
                // the kernel differs), read the path from its kernel, then put
                // the refund witness into that same object.
                let mut witness = details_with(Default::default()).primitive_witness();
                let path = witness.kernel.mast_path(TransactionKernelField::Timestamp);
                let timestamp = witness.kernel.timestamp.to_millis();
                witness.lock_scripts_and_witnesses[0] = LockScriptAndWitness::new_with_nondeterminism(
                    htlc.program(),
                    htlc.witness(&Spend::Refund { timestamp, path, secret: self.swap_secret(refund_index) }),
                );
                witness
            }
        })
    }

    /// Terms for a claim to this wallet (docs/watchtower.md): a fresh Generation address of its
    /// own, from the claim-to keys (scanned by name, apart from the address window: most are
    /// never paid, the wallet claiming itself), and sender randomness that follows from it.
    /// The lock's note keeps the key index.
    pub fn claim_to_terms(&mut self) -> Result<ClaimToTerms> {
        let key_index = loop {
            let index = crate::CLAIM_TO_KEY_BASE + u64::from(rand::random::<u32>());
            if self.state.claim_to_keys.insert(index) {
                break index;
            }
        };
        self.derive_claim_to_keys();
        let key = self.entropy.nth_spending_key(crate::SCANNED_KEY_TYPES[0], key_index);
        let address: neptune_wallet::address::ReceivingAddress = key.to_address();
        let receiver_digest = address.privacy_digest();
        Ok(ClaimToTerms {
            key_index,
            address: address.to_bech32m(self.state.network)?,
            lock_script_hash: address.lock_script_hash(),
            receiver_digest,
            sender_randomness: self.entropy.generate_sender_randomness(BlockHeight::from(key_index), receiver_digest),
        })
    }

    /// Scans the claim-to key a lock's note names (`ClaimToTerms::key_index`), as after a
    /// restore from the phrase: the wallet cannot tell from the chain which it handed out.
    pub fn claim_to_key_seen(&mut self, key_index: u64) -> Result<()> {
        ensure!(key_index.checked_sub(crate::CLAIM_TO_KEY_BASE).is_some_and(|i| i <= u64::from(u32::MAX)), "not a claim-to key");
        self.state.claim_to_keys.insert(key_index);
        self.derive_claim_to_keys();
        Ok(())
    }

    /// The index set of a located lock, for the node's membership proof.
    pub fn htlc_index_set(note: &HtlcNote, located: Located) -> AbsoluteIndexSet {
        note.index_set(located.aocl_index)
    }
}

/// A fresh 32-byte secret and its SHA-256 hash lock (the NPT giver's).
pub fn new_secret() -> ([u8; 32], [u8; 32]) {
    let secret: [u8; 32] = rand::random();
    (secret, hash_lock(&secret))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn hex_bytes(text: &str) -> Result<Vec<u8>> {
    let text = text.trim();
    if text.len() % 2 != 0 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("not hex");
    }
    Ok((0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect())
}

/// A claim to the claimer (docs/watchtower.md), built with no key: the lock's `note` (with its
/// claim-to terms), the secret, the fee step, and the lock's membership proof against
/// `mutator_set`. The only output is the claimer's own coin, with its on-chain notice so the
/// claimer's wallet finds it; the fee is the step's.
#[allow(clippy::too_many_arguments)]
pub fn build_htlc_claim_to(
    note: &HtlcNote,
    preimage: [u8; 32],
    fee_step: usize,
    membership: neptune_mutator_set::ms_membership_proof::MsMembershipProof,
    mutator_set: MutatorSetAccumulator,
    network: neptune_primitives::network::Network,
    now_ms: u64,
) -> Result<PrimitiveWitness> {
    note.check()?;
    let terms = note.claim_to.as_ref().context("this lock has no claim-to path")?;
    let htlc = note.htlc()?;
    let amount = note.utxo.get_native_currency_amount();
    let records = terms.records(amount)?;
    let (fee, _, record) = records.get(fee_step).cloned().context("no such fee step for this lock")?;
    ensure!(mutator_set.verify(Tip5::hash(&note.utxo), &membership), "the lock's membership proof does not verify");
    let address = neptune_wallet::address::ReceivingAddress::from_bech32m(&terms.address, network).context("the claim-to address")?;
    ensure!(
        address.lock_script_hash() == terms.lock_script_hash && address.privacy_digest() == terms.receiver_digest,
        "the claim-to address is not the one its terms name"
    );
    let output = TxOutput::onchain_native_currency(amount + -fee, terms.sender_randomness, address, false);
    ensure!(output.addition_record() == record, "the claimer's coin is not the lock's record");
    let input = UnlockedUtxo::unlock(note.utxo.clone(), LockScriptAndWitness::new_with_nondeterminism(htlc.program(), Default::default()), membership);
    // As for a refund: the witness proves kernel leaves, so it is assembled once, the paths read
    // from that kernel, and the claim-to witness put into that same object.
    let mut witness = TransactionDetails::new(vec![input], vec![output], fee, None, Timestamp::millis(now_ms), mutator_set, network).primitive_witness();
    let spend = Spend::ClaimTo {
        preimage,
        variant: fee_step,
        outputs_path: witness.kernel.mast_path(TransactionKernelField::Outputs),
        fee_path: witness.kernel.mast_path(TransactionKernelField::Fee),
    };
    witness.lock_scripts_and_witnesses[0] = LockScriptAndWitness::new_with_nondeterminism(htlc.program(), htlc.witness(&spend));
    Ok(witness)
}
