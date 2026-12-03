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

The quote names the premium (wei). The solver prices it from the option the deal hands out:
a share of the amount for the time the lock stays open. The app shows it before accepting.
