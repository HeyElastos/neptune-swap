//! The Neptune half of an atomic swap: a hashed timelock (HTLC) lock script for Triton VM.
//!
//! The ways to spend, nothing else:
//! - claim: a 32-byte `p` with SHA-256(p) = H, and the claimer's spending secret;
//! - refund: the transaction timestamp is at least T, and the refunder's spending secret;
//! - claim to (only in a lock made with `claim_to` variants): `p` as for a claim, and the
//!   kernel's outputs are exactly one of the claimer's own records and its fee the matching
//!   one, so whoever builds it (a watcher with no key) can only pay the claimer
//!   (docs/watchtower.md).
//!
//! H, T, both locks and the claim-to variants are constants of the program, so its hash (the
//! UTXO's lock script hash) commits to them. A spend's proof reveals neither `p` nor a secret.
//! A lock with no claim-to variants is the same program as before they existed.
//!
//! Lock script contract (neptune-core `proof_collection.rs`): read the kernel MAST hash
//! (5 words) as public input, write nothing, accept by halting. The timestamp is the
//! kernel's leaf 5 of a height-3 tree (`transaction_kernel.rs`); a proven kernel's
//! timestamp never goes down, and nodes admit it at most ~60 s ahead of their clock.

#![forbid(unsafe_code)]

mod sha256;
#[cfg(test)]
mod tests;

use tasm_lib::arithmetic::u64::lt::Lt;
use tasm_lib::hashing::{hash_from_stack::HashFromStack, merkle_verify::MerkleVerify};
use tasm_lib::{library::Library, prelude::DataType};
use triton_vm::prelude::*;

pub use sha256::{ERROR_DIGEST, ERROR_NOT_U32};
pub const ERROR_SELECTOR: i128 = 2_000;
pub const ERROR_CLAIM_SECRET: i128 = 2_001;
pub const ERROR_TOO_EARLY: i128 = 2_002;
pub const ERROR_REFUND_SECRET: i128 = 2_003;
/// The kernel's leaves (neptune-core `TransactionKernelField`): outputs, fee, timestamp.
pub const OUTPUTS_LEAF: usize = 1;
pub const FEE_LEAF: usize = 3;
pub const TIMESTAMP_LEAF: usize = 5;
/// The kernel's MAST height: 8 leaves.
pub const KERNEL_HEIGHT: usize = 3;
/// The most claim-to variants a lock carries (one per fee step).
pub const CLAIM_TO_MAX: usize = 4;

/// One way a claim to the claimer may look: the kernel leaf its outputs must have (the hash of
/// the encoded list holding exactly the claimer's one record) and its fee leaf (the hash of
/// the encoded fee). Worked out by the claimer's wallet from its own record and the fee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaimTo {
    pub outputs_leaf: Digest,
    pub fee_leaf: Digest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Htlc {
    pub hash_lock: [u8; 32],
    /// Kernel timestamp (ms since the Unix epoch) from which the refund opens.
    pub refund_after: u64,
    pub claim_lock: Digest,
    pub refund_lock: Digest,
    /// The claim-to variants (at most `CLAIM_TO_MAX`); none: no claim-to path.
    pub claim_to: Vec<ClaimTo>,
}

pub enum Spend {
    Claim { preimage: [u8; 32], secret: Digest },
    /// Claim to the claimer by variant `variant`: `outputs_path` and `fee_path` authenticate the
    /// kernel's outputs and fee leaves.
    ClaimTo { preimage: [u8; 32], variant: usize, outputs_path: Vec<Digest>, fee_path: Vec<Digest> },
    /// `path`: the kernel's authentication path for the timestamp leaf.
    Refund { timestamp: u64, path: Vec<Digest>, secret: Digest },
}

/// The lock a spending secret opens: Neptune's standard hash lock.
pub fn spending_lock(secret: Digest) -> Digest {
    secret.hash()
}

pub fn public_input(kernel_mast_hash: Digest) -> PublicInput {
    PublicInput::new(kernel_mast_hash.reversed().values().to_vec())
}

impl Htlc {
    pub fn program(&self) -> Program {
        let mut lib = Library::new();
        let leaf = lib.import(Box::new(HashFromStack::new(DataType::Bfe)));
        let verify = lib.import(Box::new(MerkleVerify));
        let lt = lib.import(Box::new(Lt));
        let (t_hi, t_lo) = (self.refund_after >> 32, self.refund_after & 0xffff_ffff);
        let lock = |d: Digest| d.values().iter().rev().map(|e| format!("push {} ", e.value())).collect::<String>();
        let (claim, refund) = (lock(self.claim_lock), lock(self.refund_lock));
        // Selector 2 + j takes claim-to variant j; anything else but 0 and 1 fails the selector
        // check below. Each variant authenticates the kernel's outputs and fee leaves against
        // its constants (the kernel hash kept for the second check), then checks the secret.
        assert!(self.claim_to.len() <= CLAIM_TO_MAX, "at most {CLAIM_TO_MAX} claim-to variants");
        let dispatch: String = (0..self.claim_to.len()).map(|j| format!("dup 0 push {} eq skiz call htlc_claim_to_{j} ", 2 + j)).collect();
        let variants: String = self
            .claim_to
            .iter()
            .enumerate()
            .map(|(j, c)| {
                format!(
                    "htlc_claim_to_{j}: pop 1 dup 4 dup 4 dup 4 dup 4 dup 4
                       push {KERNEL_HEIGHT} push {OUTPUTS_LEAF} {} call {verify}
                       push {KERNEL_HEIGHT} push {FEE_LEAF} {} call {verify}
                       call htlc_sha256 halt\n",
                    lock(c.outputs_leaf),
                    lock(c.fee_leaf)
                )
            })
            .collect();
        let snippets: Vec<String> = lib.all_imports().iter().map(|i| i.to_string()).collect();
        let code = format!(
            "read_io 5 divine 1 {dispatch}dup 0 dup 0 mul dup 1 eq assert error_id {ERROR_SELECTOR}
             skiz call htlc_claim call htlc_refund halt
             htlc_claim: pop 5 call htlc_sha256
               push 0 push 0 push 0 push 0 push 0 divine 5 hash {claim}
               assert_vector error_id {ERROR_CLAIM_SECRET} halt
             htlc_refund: divine 1 place 5 push 3 push {TIMESTAMP_LEAF} dup 7 call {leaf} call {verify}
               split push {t_hi} push {t_lo} pick 3 pick 3 call {lt}
               push 0 eq assert error_id {ERROR_TOO_EARLY}
               push 0 push 0 push 0 push 0 push 0 divine 5 hash {refund}
               assert_vector error_id {ERROR_REFUND_SECRET} halt
             {variants}
             {}
             {}",
            sha256::check("htlc_sha256", words(&self.hash_lock), 0),
            snippets.join("\n"),
        );
        Program::from_code(&code).expect("the HTLC program parses")
    }

    /// The secret inputs of a spend, in the order the program divines them.
    pub fn witness(&self, spend: &Spend) -> NonDeterminism {
        match spend {
            Spend::Claim { preimage, secret } => {
                let p = words(preimage).map(|w| bfe!(w));
                NonDeterminism::new([&[bfe!(1)], &p[..], &secret.reversed().values()].concat())
            }
            Spend::Refund { timestamp, path, secret } => {
                NonDeterminism::new([&[bfe!(0), bfe!(*timestamp)][..], &secret.reversed().values()].concat())
                    .with_digests(path.clone())
            }
            Spend::ClaimTo { preimage, variant, outputs_path, fee_path } => {
                let p = words(preimage).map(|w| bfe!(w));
                NonDeterminism::new([&[bfe!(2 + *variant as u64)], &p[..]].concat()).with_digests([outputs_path.clone(), fee_path.clone()].concat())
            }
        }
    }
}

/// SHA-256 of the 32-byte secret: the hash lock on every chain of the swap.
pub fn hash_lock(secret: &[u8; 32]) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(secret).into()
}

/// 32 bytes as 8 big-endian u32 words, SHA-256's word order.
fn words(bytes: &[u8; 32]) -> [u32; 8] {
    core::array::from_fn(|i| u32::from_be_bytes([bytes[4 * i], bytes[4 * i + 1], bytes[4 * i + 2], bytes[4 * i + 3]]))
}
