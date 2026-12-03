# A swap lock a block composer can freeze (open)

The security review's NS-a908f0-25. Read from the vendored Neptune code, not assumed.

## What happens

- A coin counts as spent once **all** 45 of its Bloom filter indices are set
  (`MutatorSetAccumulator::verify`: valid only while one index is absent).
- Its indices follow from the coin, its sender randomness, its receiver preimage and its place
  in the append-only commitment list (`AbsoluteIndexSet::compute`). They lie in a window of
  2^20 slots that moves 4,096 slots every 8 coins.
- In a swap lock both parties know all of that: the giver made the coin, and the receiver gets
  the full opening in the lock's note, because the claim needs it. The giver needs it too: a
  refund spends the same coin.
- So either party can compute the lock's 45 indices. A party that composes blocks fixes where
  its own coins land, grinds each coin's sender randomness until one of its indices hits one of
  the lock's (about 23,000 tries per index, 45/2^20 a try), and places 45 such coins within
  about 2,048 coins after the lock. Spending them sets every index: the lock can then be
  neither claimed nor refunded.
- The giver gains by it: once it has claimed the other side's coins on Base (which reveals the
  secret), it freezes the lock before the receiver's claim lands. The receiver has paid and
  gets nothing.

## Why it cannot be closed in this repository

Every way round it that keeps a refund fails on the same point:

- **The receiver keeps its preimage to itself.** Then the giver cannot refund without the
  receiver, and a receiver who never locks on Base freezes the giver's NPT for free.
- **The receiver releases its preimage only by refunding on Base.** Same: before the receiver
  has locked anything, the giver's refund already depends on it.
- **The roles turned round** (the NPT receiver holds the secret; a Neptune claim publishes it in
  an announcement the lock script requires). The giver still knows its own lock's indices for
  its refund, and freezes in the block that would carry the receiver's claim, once that claim
  shows in the mempool.
- **A detector** (in place: `htlc_check` asks for the lock's membership proof before the
  receiver locks on Base) sees only a freeze already done. The giver sets the last index after
  the receiver has locked.

The review's three readers came to the same result.

## What would close it (for the Neptune developers)

The attack needs the freezer's own indices to be known when its coins are made. If a coin's
indices also depended on a value fixed only after the coin is final and that its maker cannot
choose, for example the hash of a block some depth after the coin's own, a freezer could no
longer aim its coins: it would have to grind blocks, which proof of work makes far too costly.
Wallets would learn a coin's indices only after that depth. This changes consensus (the
mutator set's index derivation), so it is Neptune's to decide.

## Until then

- Main net stays off for swaps (`neptune-provider` refuses swap starts there).
- The detector stays. The provider refuses `htlc_check`'s "deep enough" while the lock's
  membership proof does not verify.
- The attacker must compose blocks itself (or have a composer place its coins). It ends where a
  completed swap would have left it (its NPT gone, the other side's coins taken): it gains
  nothing over completing the swap, and the receiver loses its side.
