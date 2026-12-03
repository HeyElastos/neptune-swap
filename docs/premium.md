# Swap premiums

A hashed timelock swap gives the secret holder a free option: once the other side has locked
on Base, the holder may claim or walk away until the reveal deadline, and the other side's
funds wait until the refund time either way. A premium prices that option and makes walking
away cost something, without custody and without trusting anyone.

## Rule

The premium is posted on Base, in ETH, by the **receiver of the Base lock** (the NPT giver,
who holds the secret and claims on Base), before that lock is made. It names the exact lock
it covers (its id) and a time `lockBy` by which that lock must be made.

| What happens on Base | The premium goes to |
|---|---|
| The lock is made by `lockBy` and **claimed** | back to the poster |
| The lock is made by `lockBy` and **refunded** (the poster walked away) | the lock's sender |
| No lock by `lockBy` | back to the poster, from `lockBy` on |

Everything the premium depends on happens on Base, in the same contract, so the contract
settles it itself: a claim pays the premium back with the principal, a refund pays it to the
lock's sender with the principal. Each premium is paid to the address that receives the
principal in that same call, so it adds no new way for a claim or refund to fail.

- Only a premium posted by the lock's receiver binds; one posted by anyone else just returns
  to its poster after `lockBy`.
- A premium is posted only before its lock exists, and only once per lock id.
- A lock made after `lockBy` leaves its premium unbound: the poster takes it back.

## Both directions

**NPT → ETH/USDC.** The user locks NPT, then posts the premium for the solver's coming Base lock.
The solver locks on Base only once the premium is there. A user who walks away after the
solver locked pays the premium to the solver; a solver that never locks costs the user nothing
but time.

**ETH/USDC → NPT.** The solver locks NPT, then posts the premium for the user's coming Base lock.
The user locks on Base only once the premium is there. A solver that walks away after the user
locked (letting the user's lock refund) pays the premium to the user.

What the premium does **not** cover: in ETH → NPT, a user who never locks on Base after the
solver locked NPT. Base cannot see the solver's Neptune lock, so no premium there can be
settled without trusting the solver. The solver limits that with its caps (open deals, NPT
tied up, quotes a minute) and a short Neptune lock (about 8.5 h).

## The Base lock's terms are fixed in advance

The poster names the lock by id, so its terms must be known before it is made. The Base lock
refunds at the Neptune refund time less the chain's gap (`other_refund_at`), read from the
Neptune lock script; sender, receiver, token, amount and hash lock come from the accepted
quote. `lockBy` is the refund time less the chain's least lock time, so a lock made in time
always leaves the claimer that long.

## Size

The quote names the premium (wei; zero for none). The solver sets it per offer (`premium` in
its config) and prices it from the option the deal hands out. The app shows it before
accepting and refuses a quote that asks the user for more than `MAX_PREMIUM_WEI`.

## Who does what

| | NPT → ETH/USDC (the user posts) | ETH/USDC → NPT (the solver posts) |
|---|---|---|
| Posted | by the app while it waits for the solver's lock, through Wallet | by the solver once its NPT lock is asked for |
| Checked before the Base lock | by the solver (`premium_view`): amount, `lockBy`, unbound | by the app: the same |
| Not there in time | the solver locks nothing; the user refunds its NPT | the app locks nothing; the solver refunds its NPT |
| Taken back when unbound | by the app while it refunds its NPT | by the solver while it waits for the user's lock |

The solver locks only while 5 minutes are left before `lockBy`. The app locks until `lockBy`
itself (the chain's least lock time still left); a Wallet approval that takes long can land
the lock after it, which leaves the premium unbound (it then goes back to its poster) and the
swap otherwise as it was. Tested end to end both ways on the local chains
(`crates/intents-ui/tests/swap_e2e.rs`); the payouts in every case by the contract's unit and
invariant tests.

## Open

- The app takes an unbound premium back only while it refunds its NPT. One left unbound
  otherwise (a solver that locked after `lockBy`) stays in the contract until someone calls
  `premiumBack`, which anyone may do at any time and which always pays the poster.
- Only the primary Base source is read for the premium: a source that lies about it can make
  a side lock without its protection, never lose its principal.
