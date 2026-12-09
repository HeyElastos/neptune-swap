//! Wire messages for private Neptune intents.
//!
//! A user's capsule sends an [`Intent`] (what it gives and the least it wants
//! back) to a few solver DIDs. Solvers answer with a [`Quote`]. The user picks
//! one with an [`Accept`]. Solvers may also publish standing [`Offer`]s on a
//! public topic, signed but not sealed, so users see who trades at what rate. Every message travels as a [`Signed`] envelope from a
//! `did:key` (Ed25519); a user signs each intent with a fresh key, so readers of
//! the topic cannot link one user's intents by their signer. A counterparty can:
//! a Home's swaps share one Wallet account, seen in every accept.
//!
//! # What binds what
//!
//! A signature covers the network ([`Net`]), the kind, the signer and the body's
//! canonical bytes; [`decode`] returns the SHA-256 of exactly those bytes as the
//! message's digest. A quote names its intent by that digest and an accept names
//! its quote by digest, so an accept commits to every term of the trade, both
//! signers and the network: nothing can be swapped underneath it.
//!
//! # Who holds the secret
//!
//! Both legs lock under one SHA-256 hash lock over a 32-byte secret. Claiming the
//! Neptune leg proves the preimage inside a STARK and makes nothing public, so the
//! preimage must first become public on the other chain. Hence one rule, in either
//! direction: **the NPT giver holds the secret.** It locks NPT first with the
//! longer timeout, claims the other asset (revealing the preimage), and the NPT
//! receiver claims last. The hash lock therefore travels in the NPT giver's
//! message: the [`Accept`] when the user gives NPT, the [`Quote`] when the solver
//! does.
//!
//! # Time
//!
//! Durations in a quote are offers. What protects funds is absolute: the NPT
//! receiver locks the other asset to refund at [`other_refund_at`], computed from
//! the Neptune HTLC's refund time as read from its lock script, and the NPT giver
//! reveals the secret only while [`may_reveal`] holds.
//!
//! Encryption to the recipients' DIDs happens in the transport layer, not here.

#![forbid(unsafe_code)]

mod canonical;
mod did;
mod error;
pub mod lock_note;
mod message;
mod offer;
mod seal;
mod signed;

#[cfg(test)]
mod tests;

pub use canonical::to_canonical_bytes;
pub use did::DidKey;
pub use error::Error;
pub use message::{may_reveal, other_refund_at, premium_lock_by, reveal_clock, MAX_VIEW_AGE_SECS, Accept, Amount, Asset, Chain, EvmLocked, Intent, Message, NptLocked, Quote, ASSETS};
pub use message::asset_row;
pub use signed::{decode, Decoded, Net, Signed};
pub use offer::{mul_div, Offer, DEALS_TOPIC_MAIN, DEALS_TOPIC_TEST, OFFERS_TOPIC_MAIN, OFFERS_TOPIC_TEST};
pub use seal::{open, seal, MAX_SEALED_BYTES};

/// The protocol version every message carries in its `v` field.
pub const PROTOCOL_VERSION: u16 = 5;

/// Largest encoded envelope a peer accepts. Anything larger is dropped unread.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

/// Intents and quotes expire at most this far ahead, so a signed offer cannot become a
/// long free option, whatever the sender's clock says.
pub const MAX_TTL_SECS: u64 = 3600;

/// Allowance for the NPT giver's lock to reach the confirmations the receiver waits for
/// ([`NPT_MIN_DEPTH`] Neptune blocks at a 588 s target, with room for slow blocks).
pub const NEPTUNE_SETTLE_SECS: u64 = 2 * 3600;

/// Neptune blocks the NPT giver's lock must be under on the receiver's own node (its own
/// block counted) before the receiver locks anything. One depth for every amount: a depth
/// that grows with the amount is still to be designed (PLAN.md, "Faster swaps").
pub const NPT_MIN_DEPTH: u64 = 6;
/// NPT fee per Neptune transaction of a swap (lock, claim, refund), app and solver alike: a
/// composer's default price for one leaf of a block's SWBF update tree (neptune-core
/// `min_fee_per_swbf_leaf`, 0.2), which is all a swap transaction's inputs add (up to 38 inputs
/// a leaf). Inputs below the block's proving floor ride free; a block whose tree is proven
/// already takes each transaction only at that price, so a lower fee can be passed over.
pub const NPT_FEE: &str = "0.2";

/// The fee of an NPT claim, rising as the lock's refund time (`deadline_ms`) nears: in a full
/// block a claim at the plain fee can be passed over, and a late claim must land first.
pub fn npt_claim_fee(now_ms: u64, deadline_ms: u64) -> &'static str {
    let left = deadline_ms.saturating_sub(now_ms) / 1000;
    match left {
        l if l > 2 * 3600 => NPT_FEE,
        l if l > 3600 => "0.3",
        l if l > 1800 => "0.4",
        _ => NPT_MAX_FEE,
    }
}

/// The fee of an NPT refund (or a spend back), rising with the time since it could first go
/// out (`opened_ms`): from then a claim may race it, and one sent again must outbid the last.
pub fn npt_refund_fee(now_ms: u64, opened_ms: u64) -> &'static str {
    let since = now_ms.saturating_sub(opened_ms) / 1000;
    match since {
        s if s < 3600 => NPT_FEE,
        s if s < 2 * 3600 => "0.3",
        _ => NPT_MAX_FEE,
    }
}
/// The highest fee a claim, refund or spend back pays (the claim fee nearest its deadline):
/// what pays only the wallet itself is never made to give its amount to the miner.
pub const NPT_MAX_FEE: &str = "0.5";
/// Blocks below the tip a lock is searched from: a block replaced after it was sent may put
/// it lower.
pub const NPT_SEARCH_BACK: u64 = 20;
/// The Base block a swap's logs are searched from after its records were lost, from the NPT
/// lock's refund time: the swap began at most the longest lock before it (a day more, to be
/// sure), and never searched less than the last three days, whatever refund time a lock
/// names. Base makes a block every two seconds.
pub fn base_search_from(latest_block: u64, chain_now_secs: u64, npt_refund_secs: u64) -> u64 {
    let began = npt_refund_secs.saturating_sub(MAX_LOCK_SECS + 86_400).min(chain_now_secs.saturating_sub(3 * 86_400));
    latest_block.saturating_sub(chain_now_secs.saturating_sub(began) / 2).max(1)
}

/// Neptune blocks under a claim or refund before it counts as done.
pub const NPT_SETTLED_DEPTH: u64 = 3;
/// A party's own NPT lock that its node never saw on chain counts as never landed once that
/// node has blocks this far past the lock's refund time (ms); a node behind knows too little.
pub const NPT_NEVER_LANDED_MS: u64 = 6 * 3_600_000;

/// No HTLC in a quote may lock funds longer than this.
pub const MAX_LOCK_SECS: u64 = 48 * 3600;
