use sha2::{Digest as _, Sha256};
use tasm_lib::twenty_first::prelude::MerkleTree;
use tasm_lib::twenty_first::util_types::merkle_tree::MerkleTreeInclusionProof;
use triton_vm::isa::instruction::InstructionError;

use super::*;

const T: u64 = 1_800_000_000_000;

fn secret(n: u64) -> Digest {
    Tip5::hash_varlen(&[bfe!(n), bfe!(7)])
}

fn htlc(preimage: &[u8; 32]) -> Htlc {
    Htlc {
        hash_lock: Sha256::digest(preimage).into(),
        refund_after: T,
        claim_lock: spending_lock(secret(1)),
        refund_lock: spending_lock(secret(2)),
        claim_to: vec![],
    }
}

/// Claim-to variant `j`'s leaves: stand-ins for the hash of `[R_j]` and of `F_j` (the real ones
/// are worked out and checked against a real kernel in light-core).
fn variant(j: u64) -> ClaimTo {
    ClaimTo { outputs_leaf: Tip5::hash_varlen(&[bfe!(77), bfe!(j)]), fee_leaf: Tip5::hash_varlen(&[bfe!(88), bfe!(j)]) }
}

/// A lock with claim-to variants 0..k.
fn htlc_to(preimage: &[u8; 32], k: u64) -> Htlc {
    Htlc { claim_to: (0..k).map(variant).collect(), ..htlc(preimage) }
}

/// A kernel-shaped MAST whose outputs and fee leaves are given: its root and both paths.
fn kernel_with(outputs_leaf: Digest, fee_leaf: Digest) -> (Digest, Vec<Digest>, Vec<Digest>) {
    let mut leafs: Vec<Digest> = (0..8u64).map(|i| Tip5::hash_varlen(&[bfe!(1000 + i)])).collect();
    leafs[OUTPUTS_LEAF] = outputs_leaf;
    leafs[FEE_LEAF] = fee_leaf;
    let tree = MerkleTree::sequential_new(&leafs).expect("tree");
    (tree.root(), tree.authentication_structure(&[OUTPUTS_LEAF]).expect("path"), tree.authentication_structure(&[FEE_LEAF]).expect("path"))
}

/// A kernel-shaped MAST: 8 leaves, height 3, leaf 5 the timestamp. Returns its root and the
/// timestamp's authentication path.
fn kernel(timestamp: u64) -> (Digest, Vec<Digest>) {
    let mut leafs: Vec<Digest> = (0..8u64).map(|i| Tip5::hash_varlen(&[bfe!(1000 + i)])).collect();
    leafs[TIMESTAMP_LEAF] = Tip5::hash_varlen(&[bfe!(timestamp)]);
    let tree = MerkleTree::sequential_new(&leafs).expect("tree");
    (tree.root(), tree.authentication_structure(&[TIMESTAMP_LEAF]).expect("path"))
}

/// Runs the lock script: Ok when it halts, else the error id of the check that failed.
fn run(htlc: &Htlc, kernel: Digest, witness: NonDeterminism) -> Result<(), Option<i128>> {
    match VM::run(htlc.program(), public_input(kernel), witness) {
        Ok(output) => {
            assert!(output.is_empty(), "a lock script writes no output");
            Ok(())
        }
        Err(e) => Err(match e.source {
            InstructionError::AssertionFailed(a) | InstructionError::VectorAssertionFailed(_, a) => a.id,
            _ => None,
        }),
    }
}

/// The lock script's rule in plain Rust (with the audited `sha2`): the program is held to it.
fn accepts(htlc: &Htlc, kernel_mast_hash: Digest, spend: &Spend) -> bool {
    let leaf_ok = |index: usize, leaf: Digest, path: &[Digest]| {
        MerkleTreeInclusionProof { tree_height: 3, indexed_leafs: vec![(index, leaf)], authentication_structure: path.to_vec() }.verify(kernel_mast_hash)
    };
    match spend {
        Spend::ClaimTo { preimage, variant, outputs_path, fee_path } => htlc.claim_to.get(*variant).is_some_and(|c| {
            hash_lock(preimage) == htlc.hash_lock && leaf_ok(OUTPUTS_LEAF, c.outputs_leaf, outputs_path) && leaf_ok(FEE_LEAF, c.fee_leaf, fee_path)
        }),
        Spend::Claim { preimage, secret } => hash_lock(preimage) == htlc.hash_lock && spending_lock(*secret) == htlc.claim_lock,
        Spend::Refund { timestamp, path, secret } => {
            let ts = bfe!(*timestamp);
            let leaf = (TIMESTAMP_LEAF, Tip5::hash_varlen(&[ts]));
            let proof = MerkleTreeInclusionProof { tree_height: 3, indexed_leafs: vec![leaf], authentication_structure: path.clone() };
            proof.verify(kernel_mast_hash) && ts.value() >= htlc.refund_after && spending_lock(*secret) == htlc.refund_lock
        }
    }
}

/// Spends by the program and by the Rust model, and checks they agree.
fn spend(htlc: &Htlc, kernel: Digest, how: &Spend) -> Result<(), Option<i128>> {
    let result = run(htlc, kernel, htlc.witness(how));
    assert_eq!(result.is_ok(), accepts(htlc, kernel, how), "program and model disagree");
    result
}

/// Deterministic test bytes (xorshift), so failures reproduce.
fn bytes(seed: u64) -> [u8; 32] {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    core::array::from_fn(|_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u8
    })
}

#[test]
fn sha256_matches_the_sha2_crate_and_known_vectors() {
    // `shasum -a 256` of 32 zero bytes, and of "abcdefghijklmnopqrstuvwxyz012345".
    let vectors: [([u8; 32], &str); 2] = [
        ([0; 32], "66687aadf862bd776c8fc18b8e9f8e20089714856ee233b3902a591d0d5f2925"),
        (*b"abcdefghijklmnopqrstuvwxyz012345", "653bb1245e828fcda4fa53fcd5a3def5bd7654e651f54b4132b73d74e64435c4"),
    ];
    for (preimage, hex) in vectors {
        let digest: [u8; 32] = Sha256::digest(preimage).into();
        assert_eq!(digest.iter().map(|b| format!("{b:02x}")).collect::<String>(), hex);
        let h = htlc(&preimage);
        assert_eq!(spend(&h, kernel(0).0, &Spend::Claim { preimage, secret: secret(1) }), Ok(()));
    }
    for seed in 0..64 {
        let preimage = bytes(seed);
        let h = htlc(&preimage);
        assert_eq!(spend(&h, kernel(0).0, &Spend::Claim { preimage, secret: secret(1) }), Ok(()), "seed {seed}");
        // One flipped bit anywhere in the preimage fails on the digest.
        let mut wrong = preimage;
        wrong[(seed % 32) as usize] ^= 1 << (seed % 8);
        let failed = spend(&h, kernel(0).0, &Spend::Claim { preimage: wrong, secret: secret(1) });
        assert!(matches!(failed, Err(Some(id)) if (ERROR_DIGEST..ERROR_DIGEST + 8).contains(&id)), "seed {seed}: {failed:?}");
    }
}

#[test]
fn a_claim_needs_the_claimers_secret() {
    let preimage = bytes(1);
    let h = htlc(&preimage);
    for wrong in [secret(2), secret(3)] {
        assert_eq!(
            spend(&h, kernel(0).0, &Spend::Claim { preimage, secret: wrong }),
            Err(Some(ERROR_CLAIM_SECRET))
        );
    }
}

#[test]
fn a_preimage_word_beyond_u32_is_refused() {
    let preimage = bytes(2);
    let h = htlc(&preimage);
    let mut tokens = h.witness(&Spend::Claim { preimage, secret: secret(1) }).individual_tokens;
    // Same low 32 bits, one more 2^32: equal modulo 2^32, so only the range check stops it.
    tokens[1] = bfe!(tokens[1].value() + (1 << 32));
    assert_eq!(run(&h, kernel(0).0, NonDeterminism::new(tokens)), Err(Some(ERROR_NOT_U32)));
}

#[test]
fn the_selector_must_be_zero_or_one() {
    let preimage = bytes(3);
    let h = htlc(&preimage);
    for selector in [2, 3, u64::MAX - 1] {
        let mut tokens = h.witness(&Spend::Claim { preimage, secret: secret(1) }).individual_tokens;
        tokens[0] = bfe!(selector);
        assert_eq!(run(&h, kernel(0).0, NonDeterminism::new(tokens)), Err(Some(ERROR_SELECTOR)), "selector {selector}");
    }
}

#[test]
fn a_refund_opens_at_t_and_not_a_millisecond_before() {
    let h = htlc(&bytes(4));
    for (timestamp, opens) in [(T, true), (T + 1, true), (T + (1 << 33), true), (T - 1, false), (0, false)] {
        let (root, path) = kernel(timestamp);
        let result = spend(&h, root, &Spend::Refund { timestamp, path, secret: secret(2) });
        assert_eq!(result.is_ok(), opens, "timestamp {timestamp}: {result:?}");
        if !opens {
            assert_eq!(result, Err(Some(ERROR_TOO_EARLY)));
        }
    }
}

#[test]
fn a_refund_cannot_claim_a_timestamp_the_kernel_does_not_hold() {
    let h = htlc(&bytes(5));
    let (root, path) = kernel(T - 1);
    // A later timestamp with the real kernel's path does not authenticate.
    let forged = spend(&h, root, &Spend::Refund { timestamp: T + 10, path: path.clone(), secret: secret(2) });
    assert!(forged.is_err());
    // Nor does the right timestamp with another kernel's path.
    let (_, other_path) = kernel(T + 10);
    assert!(spend(&h, root, &Spend::Refund { timestamp: T + 10, path: other_path, secret: secret(2) }).is_err());
}

#[test]
fn a_refund_needs_the_refunders_secret() {
    let h = htlc(&bytes(6));
    let (root, path) = kernel(T + 5);
    assert_eq!(
        spend(&h, root, &Spend::Refund { timestamp: T + 5, path, secret: secret(1) }),
        Err(Some(ERROR_REFUND_SECRET))
    );
}

#[test]
fn the_claimer_cannot_take_the_refund_branch_nor_the_refunder_the_claim() {
    let preimage = bytes(7);
    let h = htlc(&preimage);
    let (root, path) = kernel(T + 5);
    assert!(spend(&h, root, &Spend::Refund { timestamp: T + 5, path, secret: secret(1) }).is_err());
    assert!(spend(&h, root, &Spend::Claim { preimage, secret: secret(2) }).is_err());
}

#[test]
fn the_lock_script_hash_commits_to_every_parameter() {
    let h = htlc(&bytes(8));
    let base = h.program().hash();
    let changed = [
        Htlc { hash_lock: [0; 32], ..h.clone() },
        Htlc { refund_after: T + 1, ..h.clone() },
        Htlc { claim_lock: spending_lock(secret(9)), ..h.clone() },
        Htlc { refund_lock: spending_lock(secret(9)), ..h.clone() },
    ];
    for other in changed {
        assert_ne!(other.program().hash(), base);
    }
    assert_eq!(htlc(&bytes(8)).program().hash(), base, "the program is deterministic");
}

#[test]
fn missing_witness_is_a_crash_not_an_accept() {
    let preimage = bytes(9);
    let h = htlc(&preimage);
    let tokens = h.witness(&Spend::Claim { preimage, secret: secret(1) }).individual_tokens;
    for cut in 0..tokens.len() {
        assert!(run(&h, kernel(0).0, NonDeterminism::new(tokens[..cut].to_vec())).is_err(), "cut at {cut}");
    }
}

/// A real STARK for each branch, verified against the claim consensus checks. Slow (proving).
#[test]
#[ignore = "proves; run with --ignored"]
fn both_branches_prove_and_verify_as_neptune_checks_them() {
    let preimage = bytes(10);
    let h = htlc(&preimage);
    let (root, path) = kernel(T);
    let h = Htlc { claim_to: (0..CLAIM_TO_MAX as u64).map(variant).collect(), ..h };
    let c = variant(2);
    let (to_root, outputs_path, fee_path) = kernel_with(c.outputs_leaf, c.fee_leaf);
    let spends = [
        (root, Spend::Claim { preimage, secret: secret(1) }),
        (root, Spend::Refund { timestamp: T, path, secret: secret(2) }),
        (to_root, Spend::ClaimTo { preimage, variant: 2, outputs_path, fee_path }),
    ];
    for (root, how) in spends {
        let program = h.program();
        let claim = Claim::about_program(&program).with_input(public_input(root).individual_tokens);
        let proof = triton_vm::prove(Stark::default(), &claim, program, h.witness(&how)).expect("proves");
        assert!(triton_vm::verify(Stark::default(), &claim, &proof));
    }
}


/// A lock with no claim-to variants is the very program locks were made with before: a lock
/// already on chain is still spent by the same program.
#[test]
fn a_lock_without_claim_to_is_the_program_it_always_was() {
    assert_eq!(
        htlc(&bytes(8)).program().hash().to_hex(),
        "7a1dfdb55841758c73a0657691af84dd54889c93eb6b25591f653c61aae5b98a483ca4a5f939d66a"
    );
}

#[test]
fn a_claim_to_pays_only_the_kernel_with_the_claimers_record_and_fee() {
    let preimage = bytes(11);
    let h = htlc_to(&preimage, 3);
    for j in 0..3u64 {
        let c = variant(j);
        let (root, outputs_path, fee_path) = kernel_with(c.outputs_leaf, c.fee_leaf);
        let how = |variant: usize, outputs_path: Vec<Digest>, fee_path: Vec<Digest>| Spend::ClaimTo { preimage, variant, outputs_path, fee_path };
        assert_eq!(spend(&h, root, &how(j as usize, outputs_path.clone(), fee_path.clone())), Ok(()), "variant {j}");
        // The same kernel under another variant: its leaves are not that variant's.
        let other = ((j + 1) % 3) as usize;
        assert!(spend(&h, root, &how(other, outputs_path.clone(), fee_path.clone())).is_err(), "variant {j} as {other}");
    }
    let c = variant(1);
    let how = |root_paths: (Digest, Vec<Digest>, Vec<Digest>)| (root_paths.0, Spend::ClaimTo { preimage, variant: 1, outputs_path: root_paths.1, fee_path: root_paths.2 });
    // Outputs other than exactly the claimer's record (another list, or the record beside more).
    let (root, s) = how(kernel_with(Tip5::hash_varlen(&[bfe!(1), bfe!(2)]), c.fee_leaf));
    assert!(spend(&h, root, &s).is_err(), "other outputs");
    // Another fee.
    let (root, s) = how(kernel_with(c.outputs_leaf, Tip5::hash_varlen(&[bfe!(3)])));
    assert!(spend(&h, root, &s).is_err(), "another fee");
    // Paths of another kernel.
    let (_, s) = how(kernel_with(c.outputs_leaf, c.fee_leaf));
    let (other_root, ..) = kernel_with(variant(2).outputs_leaf, variant(2).fee_leaf);
    assert!(spend(&h, other_root, &s).is_err(), "another kernel");
}

#[test]
fn a_claim_to_needs_the_secret() {
    let preimage = bytes(12);
    let h = htlc_to(&preimage, 2);
    let c = variant(0);
    let (root, outputs_path, fee_path) = kernel_with(c.outputs_leaf, c.fee_leaf);
    let mut wrong = preimage;
    wrong[3] ^= 1;
    let failed = spend(&h, root, &Spend::ClaimTo { preimage: wrong, variant: 0, outputs_path, fee_path });
    assert!(matches!(failed, Err(Some(id)) if (ERROR_DIGEST..ERROR_DIGEST + 8).contains(&id)), "{failed:?}");
}

#[test]
fn only_the_locks_own_variants_are_taken() {
    let preimage = bytes(13);
    let c = variant(0);
    let (root, outputs_path, fee_path) = kernel_with(c.outputs_leaf, c.fee_leaf);
    let tokens = |h: &Htlc, selector: u64| {
        let mut t = h.witness(&Spend::ClaimTo { preimage, variant: 0, outputs_path: outputs_path.clone(), fee_path: fee_path.clone() });
        t.individual_tokens[0] = bfe!(selector);
        t
    };
    // A lock without claim-to: selector 2 is no selector.
    let plain = htlc(&preimage);
    assert_eq!(run(&plain, root, tokens(&plain, 2)), Err(Some(ERROR_SELECTOR)));
    // A lock with two variants: 2 and 3 are taken, 4 is no selector.
    let two = htlc_to(&preimage, 2);
    assert_eq!(run(&two, root, tokens(&two, 2)), Ok(()));
    assert_eq!(run(&two, root, tokens(&two, 4)), Err(Some(ERROR_SELECTOR)));
}

#[test]
fn a_claim_to_with_missing_witness_crashes() {
    let preimage = bytes(14);
    let h = htlc_to(&preimage, 1);
    let c = variant(0);
    let (root, outputs_path, fee_path) = kernel_with(c.outputs_leaf, c.fee_leaf);
    let full = h.witness(&Spend::ClaimTo { preimage, variant: 0, outputs_path: outputs_path.clone(), fee_path: fee_path.clone() });
    for cut in 0..full.individual_tokens.len() {
        let w = NonDeterminism::new(full.individual_tokens[..cut].to_vec()).with_digests(full.digests.clone());
        assert!(run(&h, root, w).is_err(), "tokens cut at {cut}");
    }
    for cut in 0..full.digests.len() {
        let w = NonDeterminism::new(full.individual_tokens.clone()).with_digests(full.digests[..cut].to_vec());
        assert!(run(&h, root, w).is_err(), "digests cut at {cut}");
    }
}

#[test]
fn the_lock_script_hash_commits_to_its_claim_to_variants() {
    let h = htlc_to(&bytes(15), 2);
    let base = h.program().hash();
    let mut moved = h.clone();
    moved.claim_to[1].fee_leaf = Tip5::hash_varlen(&[bfe!(9)]);
    let mut fewer = h.clone();
    fewer.claim_to.pop();
    for other in [moved, fewer, htlc(&bytes(15))] {
        assert_ne!(other.program().hash(), base);
    }
}

/// The cost of each path (cycles and the padded trace height that sets the proving work), for
/// a lock with the most claim-to variants. Run with `--ignored --nocapture` to see it.
#[test]
#[ignore = "prints a measurement"]
fn the_cost_of_each_path() {
    let preimage = bytes(16);
    let h = htlc_to(&preimage, CLAIM_TO_MAX as u64);
    let (root, path) = kernel(T);
    let c = variant(2);
    let (to_root, outputs_path, fee_path) = kernel_with(c.outputs_leaf, c.fee_leaf);
    for (name, root, how) in [
        ("claim", root, Spend::Claim { preimage, secret: secret(1) }),
        ("refund", root, Spend::Refund { timestamp: T, path, secret: secret(2) }),
        ("claim to", to_root, Spend::ClaimTo { preimage, variant: 2, outputs_path, fee_path }),
    ] {
        let (aet, _) = VM::trace_execution(h.program(), public_input(root), h.witness(&how)).expect("runs");
        println!("{name}: {} cycles, padded height {}", aet.processor_trace.nrows(), aet.padded_height());
    }
}
