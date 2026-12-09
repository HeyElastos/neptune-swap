# A keyless watchtower for swaps (design, not built)

The review's NS-a908f0-09, last part: a user whose machine is asleep when the other side
reveals the secret must still get its side. The provider's lock watch (`htlc_watch`) covers a
closed page while the Home runs. This design covers a Home that is not running, with a watcher
elsewhere that **holds no key and can only ever pay the user**.

## What the code allows (read from it, not assumed)

- A Neptune lock script takes the transaction kernel's MAST hash as public input and may
  authenticate any kernel leaf with a Merkle path. Our HTLC already does this for the
  timestamp (`crates/htlc`, leaf 5).
- The kernel's leaves are inputs, outputs, announcements, fee, coinbase, timestamp, mutator
  set hash and merge bit (`TransactionKernelField`); outputs are leaf 1 (the encoded list of
  addition records) and the fee leaf 3.
- An output's addition record is `commit(hash(utxo), sender_randomness, receiver_digest)`
  (`neptune_mutator_set::commit`). Who knows the three inputs knows the record before it
  exists; only the holder of `receiver_preimage` can later spend it.
- On Base, `claim` and `refund` may be submitted by anyone and pay only the lock's receiver or
  sender (the contract, `docs/swap-safety.md` section 7).
- A lock script is proven against the kernel of the transaction it is built in, and composers
  never run it again: an update keeps that kernel's outputs and fee, a merge takes the union
  of outputs and adds the fees, and an output can be cut only by spending it (neptune-consensus
  `proof_collection.rs`, `update_branch.rs`, `merge_branch.rs`). What the script checked in its
  own kernel stays true.

## The one new piece: a "pay the user" claim path

The NPT lock gets a third spending path beside claim and refund:

> **claim to:** a 32-byte `p` with SHA-256(p) = H, and the transaction's outputs are **exactly**
> one of the program's records `[Ri]` (nothing else), and its fee is the matching Fi.

Each Ri is the user's own coin of the lock's amount less a fee Fi
(`commit(hash(utxo(A − Fi, user's lock)), sr, user's receiver_digest)`), worked out by the
user's wallet when it accepts and fixed in the lock program like H and T. A few fee steps
(0.2, 0.3, 0.5 NPT, as `npt_claim_fee` rises) let a late claim outbid others.

What follows:

- **No key, no theft.** Whoever knows `p` and the lock's opening can build the spend, but its
  outputs are only Ri and its fee only Fi, so the whole amount goes to the user. "Exactly
  `[Ri]`" matters: with "contains Ri", two such locks in one transaction (fees are per
  kernel, so `(A1 − F) + (A2 − F)` out and `F` paid) would leave one fee for the builder's own
  output. With exactly one output, no second lock fits, and the only other inputs possible are
  worth nothing. The fee is pinned above zero, so it cannot be negative either.
- **The user's coin is found as any payment is.** The user's wallet works out, at accept, an
  announcement for each Ri, sealed to its own key, and hands it to the watcher, which attaches
  it to the claim (the script need not require it): the wallet's ordinary scan then takes the
  coin. A watcher cannot freeze Ri: its filter indices need the user's `receiver_preimage`.
- **The user checks its own records in the lock.** The trader writes the lock program; the
  user's wallet rebuilds the program's hash with the Ri and Fi it worked out itself
  (`HtlcNote::check`) before locking anything, so a lock whose claim-to pays someone else is
  refused. A test substitutes a record.
- **Cost in the script:** two Merkle checks against constant leaves (the hash of `[Ri]` and of
  Fi are worked out by the wallet, so the script hashes no list) and the SHA-256 of `p`. Measured
  (`crates/htlc`, `the_cost_of_each_path`): 11,332 cycles against a plain claim's 11,267, the
  same padded trace height (65,536), so a claim to proves at a plain claim's cost.
- The existing claim path (the user's key) stays: the page and the user's own provider watch
  claim as today, and the watcher is only the fallback.

## The watcher

An elastOS provider like `htlc_watch`, on a node that is always on: the user's own second
device running elastOS, or an operator. It holds, per swap: the lock's note (its opening), H,
the Base lock id and the search start, and for each Ri its UTXO, sender randomness, receiver
digest and sealed announcement (to build the output and its proofs). No seed, no spending key,
never the user's secret. It needs a real prover (`neptune-prover`), as any claim does. Per
direction:

| The user… | Offline risk | What the watcher does | Needs |
|---|---|---|---|
| gets NPT (gives ETH/USDC) | the trader reveals late, the user's NPT claim window passes | reads the secret from the trader's Base claim, submits **claim to** | the new path |
| gets NPT | the trader never claims; the user's Base lock waits for its refund | submits the contract's `refund` (pays the user) from its refund time | a little ETH for gas |
| gives NPT (gets ETH/USDC) | the user's Base claim, once sent, does not land | reads the secret from that claim once it is public (the claim's hash, registered by the app), and sends the contract's `claim` again with more gas until it lands or the lock's refund time comes | nothing secret: only what is public |
| gives NPT | the swap fails; the user's NPT waits for its refund | submits **refund to**: the same construction for the refund path (from T, outputs exactly the user's refund record) | a second new path |

The watcher never gets the user's secret before the user has made it public. A secret handed
over earlier would let a watcher that leaks it, or sides with the trader, have the trader claim
the NPT and never lock on Base. Without it, the user who gives NPT and stays offline loses
nothing: the secret stays private and the NPT comes back at T (row 4). Once the user's claim
has made the secret public, its claim is pushed until the lock's refund time, not only within
the reveal margin (`docs/swap-safety.md` section 6).

The app registers each swap with the watcher at the same moment it registers it with the
Home's own lock watch, sealed to the watcher's `did:key` over the carrier.

## Known limits of the path (from its review)

- Anyone who knows `p` picks the variant, so the claimer can lose up to the highest fee step
  (0.5 NPT) to fees, never more: the outputs and fee are pinned, and the balance rule stops
  extra inputs and coinbase.
- `HtlcNote::htlc()` rebuilds a lock with no variants: until the note carries them (step 2),
  a lock with variants cannot be rebuilt from its note.
- Neptune's `can_unlock` runs a lock script against a random kernel hash, so it answers no
  for claim to, as it already does for the refund: wallet code must not ask it.
- Neptune's Rust reference check for chained transactions runs lock scripts on a hash of the
  whole witness, not the kernel (`link_primitive_witness.rs`); consensus itself (the forge)
  uses the inner kernel. Any path that reads the kernel (the refund already does) meets this
  upstream, in whether such a transaction is accepted, not in what the lock allows.

## What stays open

- **The lock freeze (NS-a908f0-25).** Any spend needs the lock's filter indices, and those are
  what a freeze needs: no watcher can claim without them. A watcher that also composes blocks
  could freeze the lock; it gains nothing, the user loses. A second watcher helps uptime, not
  this. What does help: hand the watcher the opening only once the lock is past the window in
  which freezing coins can still be placed (about 2,048 AOCL leaves after the lock), so the
  indices can no longer be aimed at. Whether that fits inside a swap's timeouts depends on how
  fast the chain fills; to be measured.
- **Who runs it.** elastOS settles where the watcher runs, not who keeps it up. An operator
  publishes its uptime, how fast it reacts and what happens if it misses one; the app refuses
  a swap whose claim window is shorter than the watcher's published reaction time plus the
  reorganisation margin, and says plainly when there is no watcher.
- **Paying the watcher.** Not part of the lock: a watcher could take a bounty output fixed in
  the same way, but that needs its address at accept time. Left to the operator model.
- **The host hooks.** The watcher needs the provider tick loop the lock watch already uses, a
  Base read and the carrier; nothing new in the runtime as far as read, to be confirmed.

## Order of work

1. **Built:** the **claim to** path in `crates/htlc` (selector 2 + variant, at most four
   variants; a lock with none is the program it always was, pinned by its hash), tested on a
   stand-in kernel and against a real Neptune kernel in light-core (`claim_to_variant`: the
   claimer's record with the variant's fee is taken; another fee, a lower fee, an extra
   output, two records bundled and someone else's record are refused), and proven and verified
   as consensus checks lock scripts.
2. **Built:** the wallet (light-core). `claim_to_terms` hands out a fresh Generation key of
   its own range (index 2^40 onward, scanned by name, outside the address window and its
   counters) and the sender randomness; `ClaimToTerms` gives the records R1…Rk (fee steps
   0.2 to 0.5 NPT, those the amount covers) and the lock's variants; the note carries the
   terms, so a lock made again is the same lock. `build_htlc_claim_to` builds the claim with
   no key: the one output is the claimer's coin with its on-chain notice, its record checked
   against the terms. Tested end to end in the wallet: the claim passes the check proving
   makes, the wrong secret and a missing fee step are refused, the claimer's wallet finds
   its coin (4.7 of 5 at the 0.3 step) with the address window unmoved, and keeps it on
   resume. A wallet restored from its phrase alone sees the coin only once the lock's note
   names the key (`claim_to_key_seen`), so the journal must keep the note.
3. **Built:** the protocol, version 5. A user who receives NPT asks its provider for claim-to
   terms with its claim key (`htlc_claim_lock` with `claim_to`): a random claim-to key index
   (so the solver learns nothing of the user's other swaps), kept in the swap file before
   the accept leaves. The accept carries the terms (`claim_to`, present exactly when the
   user receives NPT); the solver locks with their variants (`htlc_lock` with `claim_to`) and
   the note carries the terms, sealed to the user on chain like the rest of the note. The
   user's provider takes the solver's lock only with exactly the terms it gave for that key
   (none, if none): a variant of the solver's choosing would let it, once the secret is out
   on Base, claim the NPT to itself. The terms are about 3.8 KB (the Generation address
   3.5 KB): within a sealed message, and small beside a Neptune proof. The swap file's
   claim-to keys are scanned whenever the wallet loads; a restore that finds a lock whose key
   the wallet did not scan scans again, out of order, the blocks from that lock to the
   wallet's sync point. Tested in the provider: the lock with the user's terms is taken, one
   with none and one with another wallet's are refused; a keyless claim to the user pays a
   coin the wallet finds, and the same seed in a new folder finds it after a restore.
4. The watcher provider and its registration; offline tests in the end-to-end test (the page
   and the Home both stopped).
5. **refund to** and the Base-side rows.
6. All of it into the external audit before main net.
