# Swap safety rules

How a Neptune Swap trade stays atomic, and what is still open. **Test networks only** (Neptune
regtest or testnet, a local anvil chain standing in for Base) until an independent audit; see
SECURITY.md.

A swap has two hashed timelocks: Neptune's HTLC lock script (`crates/htlc`) and the
`NeptuneHtlc` contract on Base (`contracts/htlc-evm`). Each pays its receiver with the
secret and returns to its sender after its timeout. On Base a claim closes at the refund
time; on Neptune (as on Bitcoin) the claim path never closes, so past the refund time a
claim and a refund race, and whoever lands first wins.

## 1. Who holds the secret

**The NPT giver holds the secret, in both directions.** Claiming a Neptune lock proves the
secret inside a STARK and publishes nothing, so the secret must first become public on the
other chain, where the NPT giver claims. If the NPT receiver held it, it could take the NPT
and leave the other side unable to claim. The protocol enforces this: the hash lock travels
only in the NPT giver's message (`check_holder` in `crates/intents-protocol`).

## 2. Order of the timeouts

The NPT giver locks first, with the **longer** timeout; the other side locks second, with the
shorter one, and the NPT giver reveals the secret by claiming it.

| Rule | Value (Base) | Where |
|---|---|---|
| Least lock on the other chain | 2 h | `Chain::min_lock_secs` |
| Gap: other chain's refund before the Neptune refund | ≥ 3 h, plus 2 h to prove and mine a Neptune claim | `gap_secs`, `NEPTUNE_SETTLE_SECS` |
| Longest Neptune lock | 48 h | `MAX_LOCK_SECS` |
| The second lock's refund time | `Neptune refund − gap`, fixed by the Neptune lock alone (a premium names that lock in advance); if less than the least lock remains, **lock nothing** | `other_refund_at` |
| Last moment to reveal | 1 h before the other chain's refund | `claim_margin_secs`, `may_reveal` |

- The Neptune refund time is read from the lock script itself, never from a message.
- A Neptune claim is still tried after the lock's refund time (app, solver and the finishing
  of locks found by a restore): the lock script allows it, and it races the giver's refund.
- Bitcoin (`crates/btc-htlc`) gets longer values (6 h least lock, 6 h gap, 3 h margin). Its
  refund counts in **seconds** like every other deadline (a time lock, BIP 113): it opens
  once the median time of the last 11 blocks passes the refund time, about an hour behind
  the clock, never early unless most miners date their blocks ahead. A height lock would
  drift by every slow or fast block over the whole lock and could open after the Neptune
  refund. The claim path never closes on chain, so the receiver stops revealing 3 h before
  the refund time (`may_reveal`) and confirms deeply. The receiver waits for 3 to 6
  confirmations of the funding and checks its output against the rebuilt script before
  revealing; claims are fee-bumped (RBF) as the refund time nears; a reveal in the mempool is
  already public.
- Neptune's timelock uses the transaction kernel's timestamp; nodes admit it at most about
  60 s ahead of their clock, and a proven kernel's timestamp never goes down.

- A premium (docs/premium.md), posted on Base by the NPT giver for the lock it will claim,
  prices the free option the timeouts hand it: back with its claim, to the lock's sender with
  the refund, back to the poster if no lock is made by its `lockBy`.

## 3. One secret, exactly 32 bytes, on both sides

- The secret is exactly 32 bytes and the hash lock is SHA-256 of those 32 bytes, on both
  chains. The Neptune lock script hashes one fixed 64-byte block (32 bytes of secret and
  fixed padding, every word range-checked to u32), so a secret of another length cannot open
  it. The contract takes a `bytes32` and hashes `abi.encodePacked(preimage)`, also exactly
  32 bytes. A secret that opens one side therefore opens the other (the classic
  length-mismatch attack, where one chain accepts a longer preimage, is ruled out).
- A fresh random secret per swap (the provider's `htlc_prepare`); the contract refuses a
  second lock with the same terms (`LockExists`).

## 4. Checking the counterparty's lock before anything moves

- **Neptune lock:** the receiver checks the note against the agreed terms (lock script = the
  agreed HTLC, exactly one native-currency coin of the agreed amount, no time lock, nothing
  else), finds it on **its own** node, and waits for depth (`swap-guard`, `min_depth`).
- **Base lock:** read from the chain, never from the message, and only in the one swap
  contract: `evm_htlc::HTLC_ADDRESS`, fixed on every chain by `CREATE2` from its creation
  code. A contract elsewhere, even with identical code, is refused: its creation code could
  have pre-filled storage with fake locks. Then sender, receiver, token, amount, hash lock,
  unspent, and a refund at least the gap before the Neptune refund (`evm_leg::check_lock`).
- Tokens come from the protocol's asset table (Circle's USDC on Base), never from the
  counterparty. The contract refuses tokens that deliver less than the amount
  (fee-on-transfer), and the app approves exactly the amount, nothing more.

## 5. Chain reorganisations

- Neptune: a lock counts at a set depth on the receiver's own node (`min_depth`). Every swap
  read rests on one tip read when it runs: the blocks searched are walked whole, each linked to
  the one before, up to that tip; a gap or an unlinked block is an error, never "found" or
  "not found". A claim or refund is built only on that tip's mutator set. A lock place found
  before is read again on every use.
- Base: the app waits 20 blocks under the solver's lock (from the lock's own block) before
  revealing, reads the lock again right before the claim goes out (`ready_to_reveal`), and
  counts its own claim done at 20 blocks. A Base refund counts done only on a `Refunded` log
  20 blocks deep. A Base lock that reads as absent past its refund time (a reorganisation
  dropped it) is not refunded; its swap ends only after 20 blocks of absence and the
  counterparty's NPT refund time, and the ending names the contract, the lock id and the
  refund time, so it can be refunded by hand if it appears.

- A second Neptune node (`second_rpc` of a network in the provider's config): a verdict that
  moves money (a lock deep enough to lock against, a spend settled, a lock not found) counts
  only when it serves the same block as the first at the height the verdict rests on: the
  same chain up to there. Behind, unreadable or on another chain, the verdict waits. Without
  one configured, verdicts rest on the one node (swaps on main net stay off meanwhile).

## 6. Fee spikes near a timeout

- The claim margin (1 h on Base) is there so a claim confirms before a refund can race it.
- **A claim on Base reveals the secret once it is broadcast.** It names its own gas, so the
  host makes no estimate and its calldata reaches no endpoint before the person approves it.
  It is asked for only while the margin plus an approval's lifetime (10 min) is left, by the
  later of Base's clock and the computer's; after the approval Base's clock is read again,
  and it goes out only with the margin whole. Once broadcast it is sent again only while it
  can still land (Base's clock before the refund time). From the Neptune refund time a swap
  still claiming takes its NPT back.
- The solver does the same with its own claim: kept by hash before it is sent, sent again only
  after ten minutes and only before the refund time, each time replacing the one before (same
  nonce, a quarter more gas price), so a claim stuck at too low a price never holds it back.
  Every solver transaction refuses a gas price above a cap (`EVM_MAX_GAS_PRICE_WEI`, 100
  gwei by default). Its EVM lock is sent again only after ten minutes, likewise replacing.
  Once a block has used the earlier nonce, the next one is signed with a fresh nonce.
  **Open:** the solver's Base refunds and a token's approval and lock are sent again with a
  fresh nonce rather than replaced, so one stuck at a low price holds later ones back; a claim
  whose price reached the cap is not raised further.
- Wallet's approval signs a claim; the page then sends it. The claim counts as revealed from
  the moment the page asks for it to be sent, which is kept before it is asked: a page closed
  then keeps claiming on its next start. A claim only approved, never sent, is judged again in
  full (margin, both sources, depth) before it is asked for again.
- A Neptune claim pays more as its deadline nears (0.05 NPT, up to 0.5 in its last half hour).
- **Open:** a fee-bump policy for Base claims through Wallet, and a Neptune fee that follows
  the network.

## 6b. Never giving up money that is owed

From the independent review of the in-app swap flow (2026-11-17):
- **Look for the secret before any refund on Base.** A solver's claim in the last block before
  the refund time still pays the solver, so the user's NPT must still be claimed: the app
  searches the `Claimed` log (from a block kept before its own lock went out) before every
  Base refund and when it finds the lock spent.
- **Re-check before revealing.** The claim on Base is asked for only after the lock is read
  again and still leaves time to claim safely (section 6); the swap is saved before the
  request and again, with the claim's hash, as soon as it is broadcast.
- **A Neptune claim or refund counts once the lock is spent on chain** (`htlc_spent`), not
  when it is submitted; it is submitted again until then.
- **A lock note holds exactly one native coin of the amount.** Another coin under a type
  script the receiver cannot satisfy would make the lock unspendable while still adding up.
- **The NPT lock is idempotent per swap:** asked again (a lost reply, a reloaded page), the
  provider returns the same lock, never a second one.
- **Every open swap is driven**, not only the newest; finished records are pruned from the
  journal only when room is needed, never open ones; a failed save is shown and retried.
- **Messages are sent again** while unanswered (the carrier gives no delivery receipt).
- **A late Base lock is not made**: less than the chain's least lock time left means nothing
  is locked.

## 6c. Restoring from the seed

Every NPT lock carries, in its own transaction, the giver's record (the coin's opening, its
refund key and the secret) sealed to a key from the giver's seed, and the note sealed to the
receiver's note key (named in its quote or accept). The receiver checks that its sealed copy
is there before it locks anything. A wallet with no swap file (a seed imported again, a lost
folder) runs `htlc_restore`, which finds both kinds on chain; the app and the solver then
finish each: an own lock is taken back at its refund time, a lock for this wallet is claimed
with the secret published on Base, and the wallet's own Base lock under that hash lock is
taken back if no one claimed it. A missing swap file is never read as "no swaps".

## 7. Someone claiming on the user's behalf

- Base: anyone may submit `claim` with the secret, but the coins go only to the lock's
  receiver; anyone may submit `refund`, but the coins go only to its sender. A third party
  (a watchtower) can therefore finish a swap for an offline user and gains nothing.
- Neptune: a claim needs the secret **and** the receiver's spending key; a refund needs the
  sender's key. Nobody else can spend either path.
- The user's own wallet claims for a closed page: the app registers its received NPT lock with
  the provider (`htlc_watch`) before its Base lock goes out; while the Home runs, the provider
  reads the Base lock's `Claimed` log from the host's Base sources every 30 s and, once it
  shows the secret, claims the NPT itself (the secret counts only when it opens the hash lock,
  so a source can hide it, never forge it). The app tells the user until when the Home must
  run, before the Base lock and after. **Open:** a Home that is not running (a machine asleep)
  claims nothing; that needs a watchtower elsewhere, which only the receiver's key could use.

## 8. Messages and identities

- Every message is a signed, canonical envelope from a `did:key`, size-bounded, checked
  before parsing, and sealed to its recipient when private. A fresh `did:key` per intent.
- **What a fresh identity does not hide:** a Home's swaps share one Wallet account, which the
  solver sees in every accept and as a party to the lock on chain; and the gateway stamps one
  sender id per app launch on the deals topic. A solver can therefore link one Home's swaps.
- Quotes and intents expire (at most an hour ahead); an accept must answer the exact quote
  and intent it names.

## 9. Keys

Keys never enter the capsule. The Neptune seed and spending keys stay in the provider; Base
keys stay in elastOS Wallet, which shows each transaction and asks the user to approve it.
One exception by design: the NPT giver's swap secret is handed to the app to build the Base
claim (`htlc_secret`, declared as a `rights` method).

What the app may do on its launch token alone, and what needs the user: an NPT payment, a swap
lock, the swap secret and a new or imported seed each wait for a passkey approval in Wallet,
bound to the operation's exact terms. Claims and refunds run without one, by design: they
only pay this wallet back (a refund only from its time), and the provider caps their fee at
the highest claim fee (0.5 NPT) and spends a lock's input back only well past its refund
time. A lock is made only for a prepared swap: asked again, it is the same lock, so one
approval never makes a second. The swap journal is written without one, but the provider
refuses a write that would undo what a swap committed to (its terms and keys, a lock asked
for or sent and the times it rests on, a secret revealed, the lock it was revealed against).
An open swap is marked finished only once its money is settled on chain, which the provider
checks itself: giving NPT, its own lock never went out, is spent three blocks deep, or has an
input spent back that deep; getting NPT, no Base lock of the user's went out (or none was
found), its NPT claim is three deep, or a Base source shows its Base lock spent, or absent past
its refund time. A page holding the launch token cannot make the app stop driving a swap that
holds money.

Claims, refunds, spends back and the lock watch stay without a prompt of their own, by
design: each only pays this wallet (fees capped at 0.5 NPT), and a prompt would stop the
wallet claiming for a closed page (the watch).

## 10. ELA on the Elastos main chain

The main chain has no hash lock and no refund path, so ELA swaps there use a scriptless swap
(PLAN.md, "ELA main chain"): ELA is paid to a key split between the two parties, and the
Neptune lock script forces the right half public on claim or refund, with a punish path if
the NPT giver stalls. Each party proves it knows its key share before any ELA is paid
(otherwise a rogue share could make the joint key one party's alone). Not built yet; it
needs P-256 arithmetic in Triton VM and its own review.

## Tests that hold the contract to the rules

`contracts/htlc-evm/test/NeptuneHtlc.invariant.t.sol`: a handler drives the contract with
random locks, claims (right and wrong secrets) and refunds (early and late) from several
parties, 128,000 calls a run, and three invariants must hold after every call: the contract
holds exactly the open locks; every party holds exactly what the rules give it; no forbidden
claim or refund went through, no allowed one failed, and no lock paid twice. A stateless
fuzz test checks that only the exact secret opens a lock and only before its time.

## Closed before main net (2026-11-17)

- **Base's own clock.** Every Base deadline (the last moment to reveal, the refund of the
  user's Base lock, whether a Base lock can still be made) is checked against Base's clock
  as the contract itself reads it (`chainTime()`, read through the Wallet bridge), never the
  computer's. Neptune deadlines follow the computer's clock, which Neptune nodes hold
  transaction timestamps to.
- **Confirmations from the lock's own block** (its `Locked` log), 20 Base blocks (96 on
  Ethereum, past its 64 to 95 slots to finality), before revealing; and as many under the
  user's claim before the swap counts as done. A Neptune claim or refund counts at 3 blocks.
  App and solver take these depths, and the 6 Neptune blocks under a lock, from one place
  (`intents-protocol`: `NPT_MIN_DEPTH`, `NPT_SETTLED_DEPTH`, `Chain::confirmations`); the
  depth does not grow with the amount yet.
- **One swap at a time.** The app starts no new swap while one is open, so one Wallet wait
  never holds up another swap's deadlines (older open swaps found in the journal run in
  order of their deadlines).
- **"Never reached the chain"** for an NPT lock is not decided from a node's view: from six
  hours past the refund time the lock is made impossible instead (one of its inputs is spent
  back to the wallet, `htlc_cancel`), and the swap ends only once that spend is settled. A
  lock that shows up after all is refunded.
- **Bitcoin** (the crate; no caller yet): a claim takes only a funding output checked for the
  lock's script and at least the agreed amount (`Htlc::verify_funding`).

## Before main net

An independent audit of the Neptune lock script (including its SHA-256 in tasm), the contract,
the timeout rules and the Runtime patch; the open items above closed; small amounts first.

**Two sources for Base.** The host reads Base from two endpoints when a second is configured
(`BASE_SECOND_RPC_URL`), and the app starts no swap without one. Before revealing, the
solver's lock and its block must agree on both, with depth the lesser of the two, and "too
late" takes the later of their clocks, the lock's depth read again on the pass that reveals;
a claim (and its secret) either shows counts, and the secret is kept once found; a lock
counts as never landed (by the earlier of their clocks), absent or refunded only on both; a
Base refund starts once either clock is past its refund time and is never held back by the
second source, nor is a claim asked again once the secret may be out. The second source must
be another host than the first (a loopback test chain excepted), or it is left out. Both
sources are only as independent as the endpoints chosen; the second one's chain id is not
read back yet. The solver reads its own node.

**Restore.** A swap lock found on the chain after the swap file was lost is finished from the
chain alone. A lock this wallet received counts as settled only once this wallet's own Base
lock under the same hash lock was looked for (with a Wallet account connected, from before
the swap began, at least the last three days) and is settled or not there. Only the account
connected is searched; when none is found the ending names that account, so a lock made from
another account can be looked for by connecting it. Records sealed to a note key count only for this wallet's own claim keys.

Open from the review of December 2026: the signed claim sent through the second source as
well; a party that composes a Neptune block can still make a
lock unspendable (both parties know its opening); a user who receives NPT must have the app
open within the claim window (a watchtower would remove that); coins at or below the
lustration barrier are left out of payments and locks rather than lustrated; a per-message sender id on the carrier (the
gateway tracks 256 per launch); the lockfile's RustSec advisories.
