//! A solver's side of one deal with the app, in both directions, for ETH and USDC on an EVM
//! chain (Base; a local anvil chain in tests). Test networks only: the EVM key is a local
//! test key (`evm-signer`), the Neptune wallet the solver's own provider.
//!
//! - **The user gives NPT** (the solver gives ETH/USDC): quote, take the accept, check the
//!   user's NPT lock on the solver's own node (`htlc_check`), lock on the EVM chain, wait for
//!   the user's claim there (which reveals the secret), claim the NPT. Refund on the EVM
//!   chain if the user never claims.
//! - **The user gives ETH/USDC** (the solver gives NPT, so it holds the secret): quote with
//!   the hash lock, lock the NPT after the accept, check the user's EVM lock on chain, claim
//!   it (revealing the secret; the user then claims the NPT). Refund the NPT if the user
//!   never locks.
//!
//! Each deal is kept in the solver's own provider journal (`swap_save`, as the app keeps its
//! swaps) before every send, so a restarted solver picks it up and still claims or refunds.

use anyhow::{ensure, Context, Result};
use ed25519_dalek::SigningKey;
use evm_htlc::{decode_lock, decode_premium, hex, parse_address, parse_hex, parse_word, Address, LockView, PremiumView, Word, HTLC_ADDRESS};
use evm_signer::{Node, Wallet};
use intents_protocol::{
    asset_row, decode, may_reveal, other_refund_at, premium_lock_by, reveal_clock, MAX_VIEW_AGE_SECS, NPT_SETTLED_DEPTH, Accept, Amount, Chain, Decoded, EvmLocked, Intent, Message, Net, NptLocked, Offer, Quote,
    Signed, NEPTUNE_SETTLE_SECS, NPT_FEE, NPT_MIN_DEPTH, NPT_NEVER_LANDED_MS, PROTOCOL_VERSION,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::neptune::{npt_text, Provider};

/// How long a quote stands.
const QUOTE_SECS: u64 = 300;
/// Time quoted on top of the least EVM lock time for the user's Wallet approval.
const APPROVAL_SLACK_SECS: u64 = 30 * 60;
/// Added to the Neptune lock time a quote offers: the protocol's least leaves under two hours
/// for the six Neptune blocks a claim needs, and blocks can come slowly.
const NEPTUNE_SPARE_SECS: u64 = 3600;
/// How long our EVM claim is given to land before it is sent again.
const CLAIM_RESEND_SECS: u64 = 10 * 60;
/// Seconds before the solver's EVM lock that has not landed is sent again.
const LOCK_RESEND_SECS: u64 = 10 * 60;
/// Seconds before a premium post or take-back that has not landed is sent again.
const PREMIUM_RESEND_SECS: u64 = 10 * 60;
/// The solver locks for a premium only while this much is left before its `lockBy`, so the
/// lock lands in time for the premium to bind.
const PREMIUM_LAND_SECS: u64 = 5 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Quoted; waiting for the user's accept.
    Quoted,
    /// The user gives NPT: waiting for its NPT lock.
    AwaitNpt,
    /// The user gives NPT: the solver's EVM lock is recorded (its id and refund time fixed)
    /// and being sent; driven by what the chain shows of that one lock.
    LockingEvm,
    /// The user gives NPT: the solver's EVM lock is out; waiting for the user's claim.
    AwaitClaim,
    /// The solver gives NPT: its NPT lock is out; waiting for the user's EVM lock.
    AwaitEvm,
    /// The solver gives NPT: the user's EVM lock checked; claim it once deep enough.
    ClaimEvm,
    /// A Neptune claim or refund was submitted; done once the lock is seen spent.
    Settling,
    Done,
    Failed,
}

pub struct Chains<'a> {
    pub neptune: &'a Provider,
    pub evm: &'a Node,
    pub wallet: &'a Wallet,
    /// A second, independent endpoint of the same EVM chain, when configured: the user's lock
    /// must read the same on it, in the same block, before the secret goes out.
    pub evm2: Option<&'a Node>,
}

#[derive(Serialize, Deserialize)]
pub struct Deal {
    /// `step` in the journal, which prunes `done` and `failed` records first.
    #[serde(rename = "step")]
    pub stage: Stage,
    pub user: String,
    intent: Decoded<Intent>,
    quote: Decoded<Quote>,
    accept: Option<Decoded<Accept>>,
    /// The solver's Neptune swap key index (its claim key when it receives NPT).
    claim_index: u64,
    /// The solver gives NPT: the provider's id for the prepared secret.
    swap_id: Option<String>,
    /// The NPT lock's note and where to search from; its refund time (ms).
    note: Option<Value>,
    from_height: u64,
    neptune_refund_ms: u64,
    /// The EVM lock's id; the block its logs are searched from (the solver's own lock: the
    /// height before it went out; the user's lock: the height at the accept).
    evm_id: Option<Word>,
    evm_refund_after: u64,
    evm_from_block: Option<u64>,
    /// When the Neptune claim or refund was submitted, and which (true: claim).
    submitted: Option<(u64, bool)>,
    /// The node's height when the quote went out: a lock notice is never searched for below
    /// it (less the depth wanted), so a notice cannot make the solver search the whole chain.
    #[serde(default)]
    height_at_quote: Option<u64>,
    /// A record of an earlier daemon that may have sent its EVM lock: watched, never sent from.
    #[serde(default)]
    watch_only: bool,
    /// The solver gives NPT: its claim on the EVM chain is under way, so the secret counts as
    /// public; from here a refund first looks for our claim.
    claim_sent: bool,
    /// That claim as signed: its hash and when it was sent. Kept before it is sent.
    #[serde(default)]
    claim_tx: Option<(String, u64)>,
    /// That claim's nonce and gas price: a claim sent again replaces it.
    #[serde(default)]
    claim_nonce: Option<(u64, u128)>,
    /// The solver gives EVM: when its EVM lock was last sent, with its nonce and gas price
    /// (the native coin's lock; a token's goes out after its approval).
    #[serde(default)]
    lock_sent: Option<(u64, Option<(u64, u128)>)>,
    /// The solver gives EVM: when its EVM refund was last sent, and the first block at which
    /// its EVM lock read as absent past the refund time.
    #[serde(default)]
    evm_refund_sent: Option<u64>,
    #[serde(default)]
    absent_since: Option<u64>,
    /// The last message this deal sent the user (hex): sent again when the user repeats
    /// its own, which says ours was lost.
    #[serde(default)]
    pub last_sent: Option<String>,
    /// The solver gives NPT: when its premium for the user's EVM lock was last posted, and
    /// when it was last asked back (unbound past its `lockBy`).
    #[serde(default)]
    premium_sent: Option<u64>,
    #[serde(default)]
    premium_back_sent: Option<u64>,
    /// The solver gives NPT: nothing of its premium is left to take back (settled, bound to
    /// the user's lock, or never posted and now never can be). A finished deal is kept until then.
    #[serde(default)]
    premium_done: bool,
    /// The solver gives EVM: its lock, still pending past the premium's cutoff, was replaced by
    /// a transfer to itself (so it cannot land late, unbound, or hold later transactions up).
    #[serde(default)]
    lock_cancelled: bool,
    /// The EVM endpoint is not checked yet (it did not answer at start-up): only steps that
    /// touch Neptune alone run, and nothing is read or sent on the EVM chain.
    #[serde(skip)]
    pub evm_unchecked: bool,
    pub line: String,
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn no0x(a: &Address) -> String {
    hex(a)[2..].to_string()
}

fn token_of(chain: Chain, symbol: &str) -> Result<Address> {
    let (_, token) = asset_row(chain, symbol).context("not a listed asset")?;
    Ok(match token {
        Some(t) => parse_address(t).context("token")?,
        None => [0; 20],
    })
}

fn sign<T: Message>(body: &T, key: &SigningKey, net: Net) -> Result<(Decoded<T>, Vec<u8>)> {
    let bytes = Signed::sign(body, key, net)?.encode()?;
    Ok((decode(&bytes, now_secs(), net)?, bytes))
}

/// The offer an intent takes, if any: the user gives what the offer wants, wants what it
/// gives, within its limits and at least at its rate. Returns what the solver delivers.
pub fn matches(offer: &Offer, intent: &Intent) -> Option<Amount> {
    if intent.give != offer.want || intent.want != offer.give {
        return None;
    }
    let deliver = offer.amount_for(intent.give_amount)?;
    (deliver >= intent.min_want_amount).then_some(deliver)
}

impl Deal {
    /// Quotes `intent` (already decoded and checked) at `deliver`. Returns the deal and the
    /// signed quote to seal to the user.
    /// `premium`: wei the NPT giver posts for the EVM lock it claims (docs/premium.md).
    pub fn quote(intent: Decoded<Intent>, deliver: Amount, premium: Amount, key: &SigningKey, net: Net, c: &Chains) -> Result<(Self, Vec<u8>)> {
        let i = &intent.body;
        let other = i.other_chain();
        ensure!(other.is_evm(), "this solver trades EVM assets only");
        // Only the chain its endpoint is: a quote for another chain could never be watched.
        ensure!(endpoint_chain(c.evm.chain_id()?) == Some(other), "this solver's endpoint is not on {other:?}; not quoting");
        let solver_gives_npt = i.want.is_npt();
        // One note key for all the solver's swaps: the NPT lock carries its note sealed to it.
        let key_info = c.neptune.call("htlc_claim_lock", json!({ "one_key": true }))?;
        let neptune_key = key_info["claim_lock"].as_str().context("swap key")?.to_string();
        let claim_index = key_info["index"].as_u64().context("swap key index")?;
        let (hash_lock, swap_id) = if solver_gives_npt {
            let p = c.neptune.call("htlc_prepare", json!({}))?;
            (Some(p["hash_lock"].as_str().context("hash lock")?.to_string()), Some(p["swap_id"].as_str().context("swap id")?.to_string()))
        } else {
            (None, None)
        };
        let evm_key = no0x(&c.wallet.address);
        let (claim_key, refund_key) = if solver_gives_npt { (evm_key, neptune_key) } else { (neptune_key, evm_key) };
        // More than the least lock time: the user's EVM lock waits for its Wallet approval,
        // and must still leave the least lock time when it goes out.
        let other_lock_secs = other.min_lock_secs() + APPROVAL_SLACK_SECS;
        let body = Quote {
            v: PROTOCOL_VERSION,
            intent: intent.digest.clone(),
            want_amount: deliver,
            other_lock_secs,
            // A spare hour above the protocol's least: six Neptune blocks can come slowly.
            neptune_lock_secs: other_lock_secs + other.gap_secs() + NEPTUNE_SETTLE_SECS + NEPTUNE_SPARE_SECS,
            hash_lock,
            claim_key,
            refund_key,
            expires_at: now_secs() + QUOTE_SECS,
            // Named when the solver receives NPT.
            note_key: (!solver_gives_npt).then(|| key_info["note_key"].as_str().map(str::to_string)).flatten(),
            note_index: (!solver_gives_npt).then_some(claim_index),
            premium,
        };
        let (quote, bytes) = sign(&body, key, net)?;
        quote.body.answers(&intent)?;
        let user = intent.signer.to_string();
        let deal = Self {
            stage: Stage::Quoted,
            user,
            intent,
            quote,
            accept: None,
            claim_index,
            swap_id,
            note: None,
            from_height: 0,
            neptune_refund_ms: 0,
            evm_id: None,
            evm_refund_after: 0,
            evm_from_block: None,
            submitted: None,
            height_at_quote: c.neptune.node_height().ok(),
            watch_only: false,
            claim_sent: false,
            claim_tx: None,
            claim_nonce: None,
            lock_sent: None,
            evm_refund_sent: None,
            absent_since: None,
            last_sent: None,
            premium_sent: None,
            premium_back_sent: None,
            premium_done: false,
            lock_cancelled: false,
            evm_unchecked: false,
            line: "quoted".into(),
        };
        deal.save(c)?;
        Ok((deal, bytes))
    }

    /// NPT this deal has locked, or will lock on accept, from the solver's wallet (smallest
    /// units): counted against the solver's cap on NPT tied up at once.
    /// Counted from the accept: a quote nobody accepted ties nothing up.
    pub fn npt_exposure(&self) -> u128 {
        let open = !matches!(self.stage, Stage::Quoted | Stage::Done | Stage::Failed);
        if open { self.npt_at_stake() } else { 0 }
    }

    /// NPT the solver locks once this deal is accepted (smallest units).
    pub fn npt_at_stake(&self) -> u128 {
        if self.solver_gives_npt() { self.quote.body.want_amount.units() } else { 0 }
    }

    /// Whether this deal's next step claims or refunds (served first in each pass).
    pub fn settles_funds(&self) -> bool {
        match self.stage {
            Stage::AwaitClaim | Stage::ClaimEvm | Stage::Settling => true,
            Stage::AwaitEvm => now_secs() * 1000 >= self.neptune_refund_ms && !self.claim_sent,
            _ => false,
        }
    }

    /// Until when a lock of the user's NPT is taken: counted from the quote, whatever a lock
    /// notice says, so a notice can never stretch the price the solver quoted.
    fn npt_lock_deadline(&self) -> u64 {
        self.quote.body.expires_at.saturating_sub(QUOTE_SECS) + NEPTUNE_SETTLE_SECS
    }

    /// Done or failed, with nothing of a premium of ours left to take back: the daemon may
    /// forget the deal.
    pub fn finished(&self) -> bool {
        let premium_left = self.solver_gives_npt() && self.quote.body.premium.units() != 0 && self.premium_sent.is_some() && !self.premium_done;
        matches!(self.stage, Stage::Done | Stage::Failed) && !premium_left
    }

    pub fn intent_digest(&self) -> &str {
        &self.intent.digest
    }

    /// Until when the intent decodes: a finished deal's digest is kept that long.
    pub fn intent_expires_at(&self) -> u64 {
        self.intent.body.expires_at
    }

    /// Keeps the deal in the provider's journal, under its intent's digest.
    pub fn save(&self, c: &Chains) -> Result<()> {
        c.neptune.call("swap_save", json!({ "id": self.intent.digest, "record": serde_json::to_value(self)? }))?;
        Ok(())
    }

    /// Every deal kept in the provider's journal.
    pub fn load(neptune: &Provider) -> Result<Vec<Self>> {
        let list = neptune.call("swap_list", json!({}))?;
        let records = list["swaps"].as_object().context("no journal")?;
        Ok(records
            .iter()
            // Locks found by a restore are kept beside the deals (`recovered`), and so are the
            // finished intents' digests (`finished_intents`).
            .filter(|(_, r)| r.get("recovered").is_none() && r.get("finished_intents").is_none())
            .filter_map(|(id, r)| serde_json::from_value::<Self>(r.clone()).map_err(|e| eprintln!("journal record {id} is not a deal: {e}")).ok())
            .map(|mut deal| {
                // A record of an earlier daemon that fixed its EVM refund time may have its lock
                // out: it is watched by id, never sent from.
                if deal.stage == Stage::AwaitNpt && deal.evm_refund_after != 0 {
                    deal.stage = Stage::LockingEvm;
                    deal.watch_only = true;
                }
                deal
            })
            .collect())
    }

    fn solver_gives_npt(&self) -> bool {
        self.intent.body.want.is_npt()
    }

    fn accept(&self) -> Result<&Decoded<Accept>> {
        self.accept.as_ref().context("no accept")
    }

    /// The user's accept. When the solver gives NPT it locks the NPT now and returns the
    /// signed `npt_locked` for the user.
    pub fn on_accept(&mut self, accept: Decoded<Accept>, key: &SigningKey, net: Net, c: &Chains) -> Result<Option<Vec<u8>>> {
        // The same accept again (a lost reply, a restart): the provider gives the same lock
        // back for this `swap_id`, never a second one.
        let again = self.stage == Stage::AwaitEvm && self.accept.as_ref().map(|a| &a.digest) == Some(&accept.digest);
        ensure!(self.stage == Stage::Quoted || again, "not waiting for an accept");
        if !again {
            accept.body.answers(&accept.signer, &self.intent, &self.quote, now_secs())?;
            self.accept = Some(accept);
            if !self.solver_gives_npt() {
                self.stage = Stage::AwaitNpt;
                self.line = "accepted; waiting for the user's NPT lock".into();
                return Ok(None);
            }
            self.from_height = c.neptune.tip()?.saturating_sub(intents_protocol::NPT_SEARCH_BACK);
            // Where the user's EVM lock is searched from: its own `Locked` log counts its depth.
            self.evm_from_block = Some(c.evm.block_number()?);
            self.neptune_refund_ms = (now_secs() + self.quote.body.neptune_lock_secs) * 1000;
            // Kept before the lock goes out: a restart then still refunds it.
            self.stage = Stage::AwaitEvm;
            self.line = "locking the NPT".into();
            self.save(c)?;
        }
        let locked = c.neptune.call(
            "htlc_lock",
            json!({
                "amount": npt_text(self.quote.body.want_amount.units()),
                "fee": NPT_FEE,
                "claim_lock": self.accept()?.body.claim_key,
                "refund_after_ms": self.neptune_refund_ms,
                "swap_id": self.swap_id,
                // The lock carries its note sealed to the user's note key.
                "note_key": self.accept()?.body.note_key,
                // And a claim-to variant for each fee step, to the user's terms only.
                "claim_to": self.accept()?.body.claim_to,
            }),
        )?;
        self.note = Some(locked["note"].clone());
        let body = NptLocked { v: PROTOCOL_VERSION, deal: self.accept()?.digest.clone(), note: locked["note"].clone(), from_height: self.from_height };
        let (_, bytes) = sign(&body, key, net)?;
        self.line = "NPT locked; waiting for the user's EVM lock".into();
        Ok(Some(bytes))
    }

    /// The user gives NPT: its `npt_locked`. Checks the lock on the solver's own node; when
    /// it is deep enough, locks on the EVM chain and returns the signed `evm_locked`.
    pub fn on_npt_locked(&mut self, locked: Decoded<NptLocked>, key: &SigningKey, net: Net, c: &Chains) -> Result<Option<Vec<u8>>> {
        ensure!(self.stage == Stage::AwaitNpt, "not waiting for an NPT lock");
        // Once the EVM lock's terms are fixed, the note it answers is fixed too.
        ensure!(self.evm_refund_after == 0, "the EVM lock is already under way");
        let accept = self.accept()?.clone();
        locked.body.answers(&locked.signer, &accept, &accept.signer)?;
        self.note = Some(locked.body.note.clone());
        // Never searched for below the node's height at the quote (less the depth wanted).
        let floor = self.height_at_quote.map_or(0, |h| h.saturating_sub(NPT_MIN_DEPTH));
        self.from_height = locked.body.from_height.max(floor);
        self.check_npt_and_lock(key, net, c)
    }

    /// Checks the user's NPT lock again (until it is deep enough), then locks on the EVM chain.
    pub fn check_npt_and_lock(&mut self, key: &SigningKey, net: Net, c: &Chains) -> Result<Option<Vec<u8>>> {
        if now_secs() > self.npt_lock_deadline() {
            self.stage = Stage::Failed;
            self.line = "the user's NPT lock came too late for the quoted price".into();
            return Ok(None);
        }
        let accept = self.accept()?.clone();
        let least = (self.quote.body.expires_at.saturating_sub(QUOTE_SECS) + self.quote.body.neptune_lock_secs) * 1000 - 600_000;
        let check = c.neptune.call(
            "htlc_check",
            json!({
                "note": self.note.clone().context("no note")?,
                "from_height": self.from_height,
                "hash_lock": accept.body.hash_lock.clone().context("no hash lock")?,
                "claim_index": self.claim_index,
                "amount_nau": self.intent.body.give_amount.units().to_string(),
                "least_refund_after_ms": least,
                "min_depth": NPT_MIN_DEPTH,
            }),
        )?;
        if check["deep_enough"] != true {
            self.line = format!("the user's NPT lock: found {}, depth {}", check["found"], check["depth"]);
            return Ok(None);
        }
        let refund_ms = check["refund_after_ms"].as_u64().context("refund time")?;
        // Our EVM lock refunds the gap before the user's NPT refund: never later than the quote
        // allows (the user asks its refund time before the quote expires).
        if self.evm_refund_after == 0 && refund_ms > (self.quote.body.expires_at + self.quote.body.neptune_lock_secs + 600) * 1000 {
            self.stage = Stage::Failed;
            self.line = "the user's NPT lock refunds later than quoted; nothing locked".into();
            return Ok(None);
        }
        self.neptune_refund_ms = refund_ms;
        let other = self.intent.body.other_chain();
        // The refund time is fixed once: a retry after a lock that did land must find that
        // lock, never make a second one the user could also claim.
        if self.evm_refund_after == 0 {
            self.evm_refund_after = other_refund_at(other, self.neptune_refund_ms / 1000, c.evm.now()?)?;
        }
        let id = self.planned_evm_id(c)?;
        // Recorded and kept before anything goes out: from here the deal is driven by what the
        // chain shows of this one lock, and a restart resends the identical lock.
        if self.evm_from_block.is_none() {
            self.evm_from_block = Some(c.evm.block_number()?);
        }
        self.evm_id = Some(id);
        self.stage = Stage::LockingEvm;
        self.save(c)?;
        self.lock_evm(key, net, c)
    }

    /// The solver's EVM lock, recorded: seen on chain → `AwaitClaim` and the user is told;
    /// absent before its refund time → sent (again; an error means "outcome unknown"); absent
    /// at its refund time → the deal ends. A watched record of an earlier daemon never sends.
    fn lock_evm(&mut self, key: &SigningKey, net: Net, c: &Chains) -> Result<Option<Vec<u8>>> {
        // A record of an earlier daemon with its refund time fixed and no id kept: the id
        // follows from the fixed terms, and that lock is watched.
        let id = match self.evm_id {
            Some(id) => id,
            None => *self.evm_id.insert(self.planned_evm_id(c)?),
        };
        let accept = self.accept()?.clone();
        let chain_now = c.evm.now()?;
        if lock_view(c.evm, &id)?.sender == c.wallet.address {
            let body = EvmLocked { v: PROTOCOL_VERSION, deal: accept.digest.clone(), contract: no0x(&HTLC_ADDRESS), id: hex(&id)[2..].to_string() };
            let (_, bytes) = sign(&body, key, net)?;
            self.stage = Stage::AwaitClaim;
            self.line = "EVM locked; waiting for the user's claim".into();
            return Ok(Some(bytes));
        }
        if chain_now >= self.evm_refund_after {
            self.stage = Stage::Failed;
            self.line = "our EVM lock never landed before its refund time; nothing is locked".into();
            return Ok(None);
        }
        if self.watch_only {
            self.line = "watching for an EVM lock an earlier run may have sent".into();
            return Ok(None);
        }
        // A quoted premium: the first lock goes out only once the user's premium for it is
        // posted, and only while it lands in time for the premium to bind.
        if self.lock_sent.is_none() && self.quote.body.premium.units() != 0 {
            let lock_by = premium_lock_by(self.intent.body.other_chain(), self.evm_refund_after);
            let receiver = parse_address(&accept.body.claim_key).context("the user's EVM key")?;
            let premium = premium_view(c.evm, &id, &receiver)?;
            let ready = premium.amount >= self.quote.body.premium.units() && premium.lock_by >= lock_by && !premium.settled;
            if chain_now + PREMIUM_LAND_SECS > lock_by {
                self.stage = Stage::Failed;
                self.line = if ready { "too late to lock for the user's premium; nothing locked".into() } else { "the user posted no premium in time; nothing locked".into() };
                return Ok(None);
            }
            if !ready {
                self.line = "waiting for the user's premium".into();
                return Ok(None);
            }
        }
        let want = &self.intent.body.want;
        let token = token_of(want.chain, &want.symbol)?;
        let receiver = parse_address(&accept.body.claim_key).context("the user's EVM key")?;
        let hash_lock = parse_word(accept.body.hash_lock.as_deref().context("hash lock")?).context("hash lock")?;
        let amount = self.quote.body.want_amount.units();
        let refund_after = self.evm_refund_after;
        // Sent once, then again only after it had time to land, replacing the one before; with a
        // premium, never so late that it would land after the premium's lockBy.
        let earlier = match self.lock_sent {
            Some((at, _)) if now_secs() < at + LOCK_RESEND_SECS => {
                self.line = "EVM lock sent; waiting for it to land".into();
                return Ok(None);
            }
            Some((_, earlier)) if self.quote.body.premium.units() != 0 && chain_now + PREMIUM_LAND_SECS > premium_lock_by(self.intent.body.other_chain(), self.evm_refund_after) => {
                // Too late to land for the premium. A lock still pending could land late,
                // unbound, and holds the wallet's later transactions behind it: its nonce is
                // taken by a transfer to ourselves instead. (A token lock has no nonce kept.)
                if let Some((nonce, gas)) = earlier {
                    let count = c.evm.call("eth_getTransactionCount", json!([hex(&c.wallet.address), "latest"]))?;
                    let used = evm_signer::quantity(&count)? > u128::from(nonce);
                    if used && self.lock_cancelled {
                        self.stage = Stage::Failed;
                        self.line = "our EVM lock was replaced before it landed; nothing is locked".into();
                        return Ok(None);
                    }
                    if !used && !self.lock_cancelled {
                        let signed = c.evm.sign_replacing(c.wallet, &c.wallet.address, 0, vec![], Some((nonce, gas)))?;
                        self.lock_cancelled = true;
                        self.save(c)?;
                        let _ = c.evm.send_raw(&signed.raw);
                    }
                }
                self.line = "EVM lock too late for the premium; replacing it, watching for it".into();
                return Ok(None);
            }
            Some((_, earlier)) => earlier,
            None => None,
        };
        // Kept before it goes out: a restart then knows a lock may be in flight.
        let sent = if token == [0; 20] {
            match c.evm.sign_replacing(c.wallet, &HTLC_ADDRESS, amount, evm_htlc::lock(&receiver, &hash_lock, refund_after), earlier) {
                Ok(signed) => {
                    self.lock_sent = Some((now_secs(), Some((signed.nonce, signed.gas_price))));
                    self.save(c)?;
                    c.evm.send_raw(&signed.raw).map(|_| ())
                }
                Err(e) => Err(e),
            }
        } else {
            self.lock_sent = Some((now_secs(), None));
            self.save(c)?;
            c.evm
                .send(c.wallet, &token, 0, evm_htlc::approve(&HTLC_ADDRESS, amount))
                .and_then(|_| c.evm.broadcast(c.wallet, &HTLC_ADDRESS, 0, evm_htlc::lock_token(&token, amount, &receiver, &hash_lock, refund_after)))
                .map(|_| ())
        };
        self.line = match sent {
            Ok(()) => "EVM lock sent; waiting for it to land".into(),
            Err(e) => format!("EVM lock sent, outcome unknown ({e:#}); watching for it"),
        };
        Ok(None)
    }

    /// The id of the solver's EVM lock, from its fixed terms (the refund time fixed first).
    fn planned_evm_id(&self, c: &Chains) -> Result<Word> {
        let accept = self.accept()?;
        let want = &self.intent.body.want;
        let token = token_of(want.chain, &want.symbol)?;
        let receiver = parse_address(&accept.body.claim_key).context("the user's EVM key")?;
        let hash_lock = parse_word(accept.body.hash_lock.as_deref().context("hash lock")?).context("hash lock")?;
        ensure!(self.evm_refund_after != 0, "no EVM refund time fixed");
        Ok(evm_htlc::lock_id(&c.wallet.address, &receiver, &token, self.quote.body.want_amount.units(), &hash_lock, self.evm_refund_after))
    }

    /// The solver gives NPT: the user's `evm_locked`. Only the swap contract counts.
    pub fn on_evm_locked(&mut self, locked: Decoded<EvmLocked>) -> Result<()> {
        ensure!(self.stage == Stage::AwaitEvm, "not waiting for an EVM lock");
        // Once our claim is out, the lock it claims is the deal's for good.
        ensure!(!self.claim_sent, "our claim went out; the lock is kept");
        locked.body.answers(&locked.signer, self.accept()?, &self.quote)?;
        ensure!(parse_address(&locked.body.contract) == Some(HTLC_ADDRESS), "not the swap contract");
        // Only the lock the agreed terms give: a notice naming another can never draw the
        // solver away from the real one (which would then refund with our premium).
        let id = parse_word(&locked.body.id).context("lock id")?;
        ensure!(id == self.user_lock_id()?.0, "not the lock the agreed terms give");
        self.evm_id = Some(id);
        self.stage = Stage::ClaimEvm;
        self.line = "the user locked on the EVM chain; checking".into();
        Ok(())
    }

    /// The solver gives NPT: the id the user's EVM lock will have, from the accepted terms
    /// and our NPT lock's refund time, and the time it must be made by for a premium to bind.
    fn user_lock_id(&self) -> Result<(Word, u64)> {
        let accept = self.accept()?;
        let give = &self.intent.body.give;
        let token = token_of(give.chain, &give.symbol)?;
        let sender = parse_address(&accept.body.refund_key).context("the user's EVM key")?;
        let receiver = parse_address(&self.quote.body.claim_key).context("our EVM key")?;
        let hash_lock = parse_word(self.quote.body.hash_lock.as_deref().context("hash lock")?).context("hash lock")?;
        let other = self.intent.body.other_chain();
        let refund_after = (self.neptune_refund_ms / 1000).saturating_sub(other.gap_secs());
        let id = evm_htlc::lock_id(&sender, &receiver, &token, self.intent.body.give_amount.units(), &hash_lock, refund_after);
        Ok((id, premium_lock_by(other, refund_after)))
    }

    /// The solver gives NPT: posts its premium for the user's EVM lock before that lock is
    /// made, and takes it back once it can no longer bind (the user never locked in time).
    fn drive_premium(&mut self, c: &Chains) -> Result<()> {
        let (id, lock_by) = self.user_lock_id()?;
        let premium = premium_view(c.evm, &id, &c.wallet.address)?;
        let chain_now = c.evm.now()?;
        let due = |at: Option<u64>| at.is_none_or(|at| now_secs() >= at + PREMIUM_RESEND_SECS);
        // Nothing left to take back: settled, bound (a claim or refund of the user's lock settles
        // it), or never posted and past the time it could be.
        if premium.settled || premium.bound || (premium.poster == [0; 20] && chain_now > lock_by) {
            self.premium_done = true;
            return Ok(());
        }
        if premium.poster == [0; 20] {
            if self.stage == Stage::AwaitEvm && chain_now < lock_by && due(self.premium_sent) && lock_view(c.evm, &id)?.sender == [0; 20] {
                self.premium_sent = Some(now_secs());
                self.save(c)?;
                c.evm.broadcast(c.wallet, &HTLC_ADDRESS, self.quote.body.premium.units(), evm_htlc::post_premium(&id, lock_by))?;
                self.line = "NPT locked; premium posted; waiting for the user's EVM lock".into();
            }
        } else if !premium.bound && !premium.settled && chain_now > premium.lock_by && due(self.premium_back_sent) {
            self.premium_back_sent = Some(now_secs());
            self.save(c)?;
            c.evm.broadcast(c.wallet, &HTLC_ADDRESS, 0, evm_htlc::premium_back(&id, &c.wallet.address))?;
        }
        Ok(())
    }

    /// Whether this pass touches Neptune alone: an NPT refund due (nothing of ours revealed),
    /// or one submitted and settling.
    fn neptune_only_now(&self) -> bool {
        let refund_due = matches!(self.stage, Stage::AwaitEvm | Stage::ClaimEvm) && !self.claim_sent && now_secs() * 1000 >= self.neptune_refund_ms;
        refund_due || (self.stage == Stage::Settling && matches!(self.submitted, Some((_, false))))
    }

    /// One pass of whatever the deal waits for on chain.
    pub fn poll(&mut self, key: &SigningKey, net: Net, c: &Chains) -> Result<Option<Vec<u8>>> {
        let now = now_secs();
        if self.evm_unchecked && !self.neptune_only_now() {
            self.line = "the EVM endpoint is not checked yet; waiting for it".into();
            return Ok(None);
        }
        // The premium never holds up a claim or refund: its errors only show. Taken back
        // whenever it is left unbound, whatever the deal does meanwhile.
        let premium_due = self.stage == Stage::AwaitEvm || (self.premium_sent.is_some() && self.stage != Stage::Quoted);
        if premium_due && !self.evm_unchecked && self.solver_gives_npt() && self.quote.body.premium.units() != 0 && !self.premium_done {
            if let Err(e) = self.drive_premium(c) {
                self.line = format!("premium: {e:#}");
            }
        }
        // The user's EVM lock is looked for on chain too, by the id its terms give: a lock
        // whose notice never comes is still claimed (never left to refund with our premium).
        // A read that fails changes nothing: it never holds up the NPT refund.
        if self.stage == Stage::AwaitEvm && !self.claim_sent && !self.evm_unchecked {
            if let Some(id) = self.user_lock_id().ok().map(|(id, _)| id).filter(|id| lock_view(c.evm, id).is_ok_and(|v| v.sender != [0; 20])) {
                self.evm_id = Some(id);
                self.stage = Stage::ClaimEvm;
                self.line = "the user's EVM lock is on chain; checking".into();
            }
        }
        match self.stage {
            Stage::Quoted if now > self.quote.body.expires_at + 60 => {
                self.stage = Stage::Failed;
                self.line = "no accept".into();
            }
            // A time limit whatever a notice said: a lock note for a lock that never comes
            // holds the deal's place no longer than this.
            Stage::AwaitNpt if now > self.npt_lock_deadline() => {
                self.stage = Stage::Failed;
                self.line = "the user never locked".into();
            }
            Stage::AwaitNpt if self.note.is_some() => return self.check_npt_and_lock(key, net, c),
            Stage::LockingEvm => return self.lock_evm(key, net, c),
            Stage::AwaitClaim => self.await_claim(c)?,
            Stage::AwaitEvm | Stage::ClaimEvm if now * 1000 >= self.neptune_refund_ms => {
                let swap_id = self.swap_id.clone().context("no NPT lock")?;
                // Our claim may have landed: a `Claimed` log of our lock means the trade
                // completed, and the NPT is the user's to claim. Read before any refund.
                if self.claim_sent {
                    if let Some(id) = self.evm_id {
                        if matches!(self.log_block(c, b"Claimed(bytes32,bytes32)", &id), Ok(Some(_))) {
                            return self.claim_evm(c).map(|_| None);
                        }
                    }
                }
                // No lock in the provider's book by the refund time: none went out, and none
                // can now (`htlc_lock` takes no refund time in the past).
                let status = c.neptune.call("htlc_status", json!({ "swap_id": swap_id }))?;
                if status["locked"] == false {
                    self.stage = Stage::Failed;
                    self.line = "our NPT lock never went out; nothing to refund".into();
                    return Ok(None);
                }
                // Kept but not on chain: given up as the app does, once this node's chain is well
                // past the refund time. The provider keeps the lock, so it can still be refunded.
                if status["found"] == false {
                    let tip_at = c.neptune.call("htlc_spent", json!({ "swap_id": swap_id }))?["tip_at_ms"].as_u64().unwrap_or(0);
                    if tip_at <= self.neptune_refund_ms + NPT_NEVER_LANDED_MS {
                        self.line = "our NPT lock is not on chain; waiting before refunding".into();
                        return Ok(None);
                    }
                    // Made impossible (an input spent back); the deal ends only once that
                    // spend is settled: a lock held back by a node could still land.
                    let fee = intents_protocol::npt_refund_fee(now * 1000, self.neptune_refund_ms + NPT_NEVER_LANDED_MS);
                    let cancel = c.neptune.call("htlc_cancel", json!({ "swap_id": swap_id, "fee": fee }))?;
                    if cancel["input_spent"] == true {
                        if cancel["depth"].as_u64().unwrap_or(0) >= NPT_SETTLED_DEPTH {
                            self.stage = Stage::Failed;
                            self.line = "our NPT lock never reached the chain, and now cannot".into();
                        } else {
                            self.line = "our NPT lock's input is spent back; waiting for it to settle".into();
                        }
                        return Ok(None);
                    }
                    if cancel["lock_found"] != true {
                        self.line = "our NPT lock is not on chain; its input is being spent back".into();
                        return Ok(None);
                    }
                }
                // Spent already (the user's claim, or a refund that went out before): nothing
                // to send, the deal ends on what the chain shows.
                let spent = c.neptune.call("htlc_spent", json!({ "swap_id": swap_id }))?;
                if spent["spent"] == true {
                    self.submitted = Some((now, false));
                    self.stage = Stage::Settling;
                    self.line = if spent["by_claim"] == true { "the user claimed the NPT".into() } else { "NPT refund found on chain".into() };
                    return Ok(None);
                }
                c.neptune.call("htlc_refund", json!({ "swap_id": swap_id, "fee": intents_protocol::npt_refund_fee(now * 1000, self.neptune_refund_ms) }))?;
                self.submitted = Some((now, false));
                self.stage = Stage::Settling;
                self.line = "the user never locked; NPT refund submitted".into();
            }
            Stage::ClaimEvm => self.claim_evm(c)?,
            Stage::Settling => self.settle(c, now)?,
            _ => {}
        }
        Ok(None)
    }

    /// The user gives NPT: once its claim on the EVM chain reveals the secret, claim the NPT.
    fn await_claim(&mut self, c: &Chains) -> Result<()> {
        let id = self.evm_id.context("no EVM lock")?;
        let accept = self.accept()?.clone();
        let hash_lock = parse_word(accept.body.hash_lock.as_deref().context("hash lock")?).context("hash lock")?;
        // The secret from either endpoint: it counts only if it opens the hash lock, so an
        // endpoint can hide it, never forge it.
        let from = self.evm_from_block.context("no EVM lock")?;
        let topic = evm_htlc::keccak(b"Claimed(bytes32,bytes32)");
        let find = |evm: &Node| -> Result<Option<Word>> {
            Ok(evm.logs(&HTLC_ADDRESS, &topic, &id, from)?.iter().find_map(|l| evm_htlc::claimed_secret(&l.as_log(), &HTLC_ADDRESS, &id, &hash_lock)))
        };
        let first = find(c.evm);
        let secret = match (&first, c.evm2) {
            (Ok(Some(secret)), _) => Some(*secret),
            (_, Some(evm2)) => match (find(evm2), first) {
                (Ok(found), _) => found,
                (Err(_), Err(e)) => return Err(e),
                (Err(_), Ok(found)) => found,
            },
            (_, None) => first?,
        };
        if let Some(secret) = secret {
            // The lock read first: a claim of ours that landed with its answer lost (or anyone's
            // spend) is never claimed again; the deal settles on what the chain shows.
            let spent = c.neptune.call("htlc_spent", json!({ "note": self.note.clone().context("no note")?, "from_height": self.from_height }))?;
            if spent["spent"] == true {
                self.submitted = Some((now_secs(), true));
                self.stage = Stage::Settling;
                self.line = "the NPT lock is spent already; settling on what the chain shows".into();
                return Ok(());
            }
            c.neptune.call(
                "htlc_claim",
                json!({
                    "note": self.note.clone().context("no note")?,
                    "preimage": hex(&secret)[2..],
                    "claim_index": self.claim_index,
                    "fee": intents_protocol::npt_claim_fee(now_secs() * 1000, self.neptune_refund_ms),
                    "from_height": self.from_height,
                }),
            )?;
            self.submitted = Some((now_secs(), true));
            self.stage = Stage::Settling;
            self.line = "the user claimed; NPT claim submitted".into();
        } else if c.evm.now()? >= self.evm_refund_after {
            let view = lock_view(c.evm, &id)?;
            if view.sender == [0; 20] {
                // No such lock on chain (a reorganisation dropped it): nothing to refund. Ended
                // only once it read absent for the confirmation depth and the user's NPT refund
                // time has come: until then a claim of it may still show up.
                let latest = c.evm.block_number()?;
                let since = *self.absent_since.get_or_insert(latest);
                if latest.saturating_sub(since) + 1 >= self.intent.body.other_chain().confirmations() && now_secs() * 1000 >= self.neptune_refund_ms {
                    self.stage = Stage::Failed;
                    self.line = format!("our EVM lock {} was not found on chain; anyone may refund it at the swap contract if it appears", hex(&id));
                } else {
                    self.line = "our EVM lock is not on chain; watching for it and for a claim of it".into();
                }
                return Ok(());
            }
            self.absent_since = None;
            // Spent already (our refund, or anyone's on our behalf): done once its `Refunded`
            // log is deep.
            if view.spent {
                match self.log_block(c, b"Refunded(bytes32)", &id)? {
                    Some(at) if self.deep(c, at)? => {
                        self.stage = Stage::Done;
                        self.line = "the user never claimed; EVM lock refunded (confirmed)".into();
                    }
                    _ => self.line = "EVM refund in a block; waiting for confirmations".into(),
                }
                return Ok(());
            }
            // Sent again only if it has not landed in a while: never a second refund queued
            // behind the first.
            if self.evm_refund_sent.is_none_or(|at| now_secs() >= at + 10 * 60) {
                c.evm.broadcast(c.wallet, &HTLC_ADDRESS, 0, evm_htlc::refund(&id))?;
                self.evm_refund_sent = Some(now_secs());
                self.line = "the user never claimed; EVM refund sent".into();
            }
        }
        Ok(())
    }

    /// A submitted Neptune claim or refund counts once the lock is spent on chain; submitted
    /// again when it has not landed after a while.
    fn settle(&mut self, c: &Chains, now: u64) -> Result<()> {
        let Some((at, claim)) = self.submitted else { return Ok(()) };
        let spent = if claim {
            c.neptune.call("htlc_spent", json!({ "note": self.note.clone().context("no note")?, "from_height": self.from_height }))?
        } else {
            c.neptune.call("htlc_spent", json!({ "swap_id": self.swap_id }))?
        };
        if spent["spent"] == true && spent["depth"].as_u64().unwrap_or(0) < NPT_SETTLED_DEPTH {
            self.line = "the NPT spend is in a block; waiting for it to settle".into();
        } else if spent["spent"] == true {
            self.stage = Stage::Done;
            self.line = match (claim, spent["by_claim"] == true) {
                (true, true) => "NPT claimed (on chain)".into(),
                (true, false) => "the NPT lock was refunded to the user, not claimed by us".into(),
                (false, true) => "the user claimed the NPT (on chain)".into(),
                (false, false) => "NPT refunded (on chain)".into(),
            };
        } else if now > at + 20 * 60 {
            // Not landed: back to the step that submits it.
            self.submitted = None;
            self.stage = if claim { Stage::AwaitClaim } else { Stage::AwaitEvm };
        }
        Ok(())
    }

    /// The solver gives NPT: check the user's EVM lock on chain, then claim it (revealing the
    /// secret) once deep enough and while there is time.
    fn claim_evm(&mut self, c: &Chains) -> Result<()> {
        let id = self.evm_id.context("no EVM lock")?;
        if self.claim_sent {
            // The secret may be public: done only once our claim's `Claimed` log is deep.
            if let Some(at) = self.log_block(c, b"Claimed(bytes32,bytes32)", &id)? {
                if self.deep(c, at)? {
                    self.stage = Stage::Done;
                    self.line = "claimed on the EVM chain (confirmed)".into();
                } else {
                    self.line = "our EVM claim is in a block; waiting for confirmations".into();
                }
                return Ok(());
            }
            let view = lock_view(c.evm, &id)?;
            if view.spent {
                // Spent with no `Claimed` log: refunded by the user. Never claimed by us; the
                // NPT comes back at its refund time (the refund arm).
                self.line = "the user's EVM lock was refunded, not claimed; our NPT comes back at its refund time".into();
                return Ok(());
            }
            match self.claim_tx.clone() {
                // Sent: given time to land, then sent again only while it can still land.
                Some((hash, at)) => {
                    match c.evm.receipt(&hash)? {
                        Some(receipt) if receipt.ok => {
                            self.line = "our EVM claim is mined; waiting for its log".into();
                            return Ok(());
                        }
                        None if now_secs() < at + CLAIM_RESEND_SECS => {
                            self.line = "EVM claim sent; waiting for it to land".into();
                            return Ok(());
                        }
                        _ => {}
                    }
                    if c.evm.now()? < view.refund_after {
                        self.send_claim(c, &id)?;
                        self.line = "our EVM claim did not land; sent again".into();
                    } else {
                        self.line = "our EVM claim did not land in time; our NPT comes back at its refund time".into();
                    }
                }
                // Asked for but never signed: judged again as a first claim.
                None => match self.reveal_ok(c, view.refund_after)? {
                    Some(true) => {
                        self.send_claim(c, &id)?;
                        self.line = "EVM claim sent; waiting for it to land".into();
                    }
                    Some(false) => self.line = "too late to claim safely; our NPT comes back at its refund time".into(),
                    None => self.line = "the EVM endpoint is behind the clock; waiting".into(),
                },
            }
            return Ok(());
        }
        let view = lock_view(c.evm, &id)?;
        let accept = self.accept()?;
        let give = &self.intent.body.give;
        let hash_lock = parse_word(self.quote.body.hash_lock.as_deref().context("hash lock")?).context("hash lock")?;
        let checks = [
            (view.sender == parse_address(&accept.body.refund_key).context("user key")?, "not from the user"),
            (view.receiver == c.wallet.address, "not for this solver"),
            (view.token == token_of(give.chain, &give.symbol)?, "another token"),
            (view.amount == self.intent.body.give_amount.units(), "another amount"),
            (view.hash_lock == hash_lock, "another hash lock"),
            (!view.spent, "already spent"),
        ];
        if let Some((_, why)) = checks.iter().find(|(ok, _)| !ok) {
            self.line = format!("the user's EVM lock is wrong ({why}); waiting for the NPT refund");
            self.stage = Stage::AwaitEvm;
            return Ok(());
        }
        // Depth from this lock's own `Locked` log, read now: never from a block noted for an
        // earlier lock or an earlier look, so a second lock notice or a reorganisation that moves
        // the lock counts from where the lock is.
        let latest = c.evm.block_number()?;
        let from = self.evm_from_block.unwrap_or_else(|| latest.saturating_sub(evm_htlc::LOG_PAGE * 45));
        let locked = c.evm.logs(&HTLC_ADDRESS, &evm_htlc::keccak(b"Locked(bytes32,address,address,address,uint256,bytes32,uint64)"), &id, from)?;
        let Some(at) = locked.iter().filter(|l| l.address == HTLC_ADDRESS).filter_map(|l| l.block).max() else {
            self.line = "the user's EVM lock is not in a block yet".into();
            return Ok(());
        };
        // The second endpoint must show the same lock in the same block; depth is the lesser.
        let mut latest = latest;
        if let Some(evm2) = c.evm2 {
            let locked2 = evm2.logs(&HTLC_ADDRESS, &evm_htlc::keccak(b"Locked(bytes32,address,address,address,uint256,bytes32,uint64)"), &id, from)?;
            let at2 = locked2.iter().filter(|l| l.address == HTLC_ADDRESS).filter_map(|l| l.block).max();
            if lock_view(evm2, &id)? != view || at2 != Some(at) {
                self.line = "the two EVM endpoints disagree about the user's lock; not claiming".into();
                return Ok(());
            }
            latest = latest.min(evm2.block_number()?);
        }
        if latest.saturating_sub(at) + 1 < self.intent.body.other_chain().confirmations() {
            self.line = "the user's EVM lock is good; waiting for confirmations".into();
            return Ok(());
        }
        match self.reveal_ok(c, view.refund_after)? {
            None => {
                self.line = "the EVM endpoint is behind the clock; waiting".into();
                return Ok(());
            }
            Some(false) => {
                self.line = "too late to claim safely; waiting for the NPT refund".into();
                self.stage = Stage::AwaitEvm;
                return Ok(());
            }
            Some(true) => {}
        }
        self.claim_sent = true;
        // Kept before the secret goes out: from here a refund first looks for our claim.
        self.save(c)?;
        self.send_claim(c, &id)?;
        self.line = "EVM claim sent; waiting for it to land".into();
        Ok(())
    }

    /// Signs our claim of lock `id`, keeps its hash, then sends it. (Gas is estimated on our
    /// own node, which may see the secret first.)
    fn send_claim(&mut self, c: &Chains, id: &Word) -> Result<()> {
        let secret = c.neptune.call("htlc_secret", json!({ "swap_id": self.swap_id }))?;
        let secret = parse_word(secret["secret"].as_str().context("secret")?).context("secret")?;
        // Sent again, it replaces the claim before it: one stuck at too low a price never
        // holds it back.
        let signed = c.evm.sign_replacing(c.wallet, &HTLC_ADDRESS, 0, evm_htlc::claim(id, &secret), self.claim_nonce)?;
        self.claim_sent = true;
        self.claim_tx = Some((signed.hash, now_secs()));
        self.claim_nonce = Some((signed.nonce, signed.gas_price));
        self.save(c)?;
        c.evm.send_raw(&signed.raw)?;
        Ok(())
    }

    /// Whether revealing now is safe: `None` when the endpoint's latest block is older than
    /// `MAX_VIEW_AGE_SECS` against the computer's clock (nothing is judged on such a view),
    /// else `may_reveal` on the later of the two clocks.
    fn reveal_ok(&self, c: &Chains, refund_after: u64) -> Result<Option<bool>> {
        let (chain_now, local) = (c.evm.now()?, now_secs());
        if chain_now.saturating_add(MAX_VIEW_AGE_SECS) < local {
            return Ok(None);
        }
        Ok(Some(may_reveal(self.intent.body.other_chain(), refund_after, reveal_clock(chain_now, local))))
    }

    /// The block of the newest `event` log of lock `id` in the swap contract, if any.
    fn log_block(&self, c: &Chains, event: &[u8], id: &Word) -> Result<Option<u64>> {
        let from = match self.evm_from_block {
            Some(from) => from,
            None => c.evm.block_number()?.saturating_sub(evm_htlc::LOG_PAGE * 45),
        };
        let logs = c.evm.logs(&HTLC_ADDRESS, &evm_htlc::keccak(event), id, from)?;
        Ok(logs.iter().filter(|l| l.address == HTLC_ADDRESS).filter_map(|l| l.block).max())
    }

    /// Whether a log in block `at` has the other chain's confirmations under it.
    fn deep(&self, c: &Chains, at: u64) -> Result<bool> {
        Ok(c.evm.block_number()?.saturating_sub(at) + 1 >= self.intent.body.other_chain().confirmations())
    }
}

/// The chain an EVM endpoint is on, by its chain id (31337: a local chain standing in for Base).
pub fn endpoint_chain(chain_id: u64) -> Option<Chain> {
    match chain_id {
        8453 | 31337 => Some(Chain::Base),
        1 => Some(Chain::Ethereum),
        _ => None,
    }
}

/// The journal record of finished intents' digests (a prefix of each, with its expiry): a
/// replayed intent opens no new deal until it expires, however the journal prunes finished
/// deals and across restarts.
/// (A journal id is 16 to 64 lowercase hex; a deal's is its 64-hex intent digest.)
pub const FINISHED_RECORD: &str = "f1f1f1f1f1f1f1f1";
/// Digest characters kept: 48 bits, far past any chance of two intents meeting in an hour.
pub const FINISHED_PREFIX: usize = 12;

/// The record for `finished` (digest → expiry), at most `max` of them, the soonest to expire
/// going first: one string of 20 hex characters each (the digest's prefix, then the expiry as
/// 8 hex digits), so an hour of quotes at the quote limit fits a journal record.
pub fn finished_record(finished: &std::collections::HashMap<String, u64>, max: usize) -> Value {
    let mut kept: Vec<(&String, &u64)> = finished.iter().collect();
    kept.sort_by_key(|(_, e)| std::cmp::Reverse(**e));
    kept.truncate(max);
    let packed: String = kept
        .into_iter()
        .filter(|(d, e)| d.len() >= FINISHED_PREFIX && **e <= u64::from(u32::MAX))
        .map(|(d, e)| format!("{}{:08x}", &d[..FINISHED_PREFIX], e))
        .collect();
    json!({ "finished_intents": packed })
}

/// The unexpired digest prefixes a record holds.
pub fn finished_from(record: &Value, now: u64) -> std::collections::HashMap<String, u64> {
    let packed = record["finished_intents"].as_str().unwrap_or_default();
    packed
        .as_bytes()
        .chunks_exact(FINISHED_PREFIX + 8)
        .filter_map(|entry| {
            let entry = std::str::from_utf8(entry).ok()?;
            Some((entry[..FINISHED_PREFIX].to_string(), u64::from_str_radix(&entry[FINISHED_PREFIX..], 16).ok()?))
        })
        .filter(|(_, e)| *e > now)
        .collect()
}

/// `poster`'s premium for the lock `id` (all zero when none was posted).
pub fn premium_view(evm: &Node, id: &Word, poster: &Address) -> Result<PremiumView> {
    let data = evm_htlc::premiums(&evm_htlc::premium_key(id, poster));
    let ret = evm.call("eth_call", json!([{ "to": hex(&HTLC_ADDRESS), "data": hex(&data) }, "latest"]))?;
    ret.as_str().and_then(parse_hex).as_deref().and_then(decode_premium).context("not a premium")
}

pub fn lock_view(evm: &Node, id: &Word) -> Result<LockView> {
    let ret = evm.call("eth_call", json!([{ "to": hex(&HTLC_ADDRESS), "data": hex(&evm_htlc::locks(id)) }, "latest"]))?;
    ret.as_str().and_then(parse_hex).as_deref().and_then(decode_lock).context("not a lock")
}

#[cfg(test)]
mod tests {
    use super::*;
    use intents_protocol::Asset;

    #[test]
    fn an_intent_takes_an_offer_only_on_its_pair_limits_and_rate() {
        let npt = Asset::npt();
        let usdc = Asset { chain: Chain::Base, symbol: "USDC".into() };
        // The solver gives NPT: 1 NPT for 0.15 USDC, 1 to 1000 NPT a swap.
        let nau = 4 * 10u128.pow(30);
        let offer = Offer {
            v: PROTOCOL_VERSION,
            id: "00".repeat(16),
            give: npt.clone(),
            want: usdc.clone(),
            rate_give: Amount::new(nau),
            rate_want: Amount::new(150_000),
            min_give: Amount::new(nau),
            max_give: Amount::new(1000 * nau),
            expires_at: 2_000_000_000,
            withdrawn: false,
        };
        let intent = |give_amount: u128, min_want: u128| Intent {
            v: PROTOCOL_VERSION,
            id: "11".repeat(16),
            give: usdc.clone(),
            give_amount: Amount::new(give_amount),
            want: npt.clone(),
            min_want_amount: Amount::new(min_want),
            expires_at: 2_000_000_000,
        };
        assert_eq!(matches(&offer, &intent(15_000_000, 100 * nau)), Some(Amount::new(100 * nau)));
        assert_eq!(matches(&offer, &intent(15_000_000, 101 * nau)), None, "asks more than the rate");
        assert_eq!(matches(&offer, &intent(100_000, 1)), None, "below the offer's least");
        let swapped = Intent { give: npt.clone(), want: usdc.clone(), ..intent(15_000_000, 1) };
        assert_eq!(matches(&offer, &swapped), None, "the other direction");
    }

    fn a_deal() -> Deal {
        let signer = intents_protocol::DidKey::new(SigningKey::from_bytes(&[7; 32]).verifying_key());
        let usdc = Asset { chain: Chain::Base, symbol: "USDC".into() };
        let intent = Intent {
            v: PROTOCOL_VERSION,
            id: "11".repeat(16),
            give: Asset::npt(),
            give_amount: Amount::new(4),
            want: usdc,
            min_want_amount: Amount::new(1),
            expires_at: 2_000_000_000,
        };
        let quote = Quote {
            v: PROTOCOL_VERSION,
            intent: "22".repeat(32),
            want_amount: Amount::new(1),
            other_lock_secs: 7_200,
            neptune_lock_secs: 25_200,
            hash_lock: None,
            claim_key: "33".repeat(40),
            refund_key: "44".repeat(20),
            expires_at: 2_000_000_000,
            note_key: Some("5e".repeat(32)),
            note_index: Some(3),
            premium: Amount::new(7),
        };
        Deal {
            stage: Stage::AwaitClaim,
            user: signer.to_string(),
            intent: Decoded { body: intent, signer, digest: "55".repeat(32) },
            quote: Decoded { body: quote, signer, digest: "66".repeat(32) },
            accept: None,
            claim_index: 3,
            swap_id: None,
            note: Some(json!({ "amount": "1" })),
            from_height: 10,
            neptune_refund_ms: 1_900_000_000_000,
            evm_id: Some([9; 32]),
            evm_refund_after: 1_899_990_000,
            evm_from_block: None,
            submitted: Some((5, true)),
            height_at_quote: None,
            watch_only: false,
            claim_sent: false,
            claim_tx: None,
            claim_nonce: None,
            lock_sent: None,
            evm_refund_sent: None,
            absent_since: None,
            last_sent: None,
            premium_sent: Some(4),
            premium_back_sent: None,
            premium_done: false,
            lock_cancelled: false,
            evm_unchecked: false,
            line: "EVM locked".into(),
        }
    }

    #[test]
    fn a_deal_comes_back_whole_from_its_journal_record() {
        let deal = a_deal();
        let signer = deal.intent.signer;
        let record = serde_json::to_value(&deal).unwrap();
        assert_eq!(record["step"], "await_claim", "the journal prunes by step");
        assert_eq!(record["intent"]["signer"], signer.to_string());
        let back: Deal = serde_json::from_value(record.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), record);
    }

    /// A provider that answers `htlc_status` and `htlc_spent` as given and logs every op it is asked.
    fn fake_provider(name: &str, status: &str, spent: &str) -> Provider {
        fake_provider_with(name, status, spent, "{}")
    }

    /// As [`fake_provider`], answering `htlc_cancel` with `cancel`.
    fn fake_provider_with(name: &str, status: &str, spent: &str, cancel: &str) -> Provider {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("solver-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("provider");
        let ok = r#"{"status":"ok","data":{}}"#;
        let secret = "77".repeat(32);
        std::fs::write(&script, format!("#!/bin/sh\nread l\necho \"$l\" >> \"$NEPTUNE_PROVIDER_DATA/ops\"\ncase \"$l\" in *htlc_cancel*) echo '{{\"status\":\"ok\",\"data\":{cancel}}}';; *htlc_secret*) echo '{{\"status\":\"ok\",\"data\":{{\"secret\":\"{secret}\"}}}}';; *htlc_status*) echo '{{\"status\":\"ok\",\"data\":{status}}}';; *htlc_spent*) echo '{{\"status\":\"ok\",\"data\":{spent}}}';; *) echo '{ok}';; esac\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        Provider { binary: script, data: dir, network: "neptune-regtest".into(), config: String::new() }
    }

    #[test]
    fn a_lock_that_never_went_out_closes_the_deal_and_one_that_did_is_refunded() {
        let evm = Node::local("http://127.0.0.1:1").unwrap();
        let wallet = Wallet::from_hex(&"11".repeat(32)).unwrap();
        let due = |deal: &mut Deal| {
            std::mem::swap(&mut deal.intent.body.give, &mut deal.intent.body.want);
            deal.stage = Stage::AwaitEvm;
            deal.swap_id = Some("aa".repeat(8));
            deal.neptune_refund_ms = 1_000;
        };
        let key = SigningKey::from_bytes(&[7; 32]);
        let never = fake_provider("never", r#"{"found":false,"locked":false,"tip":5}"#, "{}");
        let mut deal = a_deal();
        due(&mut deal);
        assert!(deal.npt_exposure() > 0);
        let c = Chains { neptune: &never, evm: &evm, wallet: &wallet, evm2: None };
        deal.poll(&key, Net::Test, &c).unwrap();
        deal.poll(&key, Net::Test, &c).unwrap();
        assert_eq!(deal.stage, Stage::Failed, "closed: the daemon frees its slot");
        assert_eq!(deal.npt_exposure(), 0);
        let ops = std::fs::read_to_string(never.data.join("ops")).unwrap();
        assert_eq!(ops.lines().count(), 1, "asked once, never refunded: {ops}");

        let sent = fake_provider("sent", r#"{"found":true,"height":3,"aocl_index":0,"depth":3,"tip":5}"#, "{}");
        let mut deal = a_deal();
        due(&mut deal);
        deal.poll(&key, Net::Test, &Chains { neptune: &sent, evm: &evm, wallet: &wallet, evm2: None }).unwrap();
        assert_eq!(deal.stage, Stage::Settling);
        assert!(std::fs::read_to_string(sent.data.join("ops")).unwrap().contains("htlc_refund"));
        for p in [never, sent] {
            std::fs::remove_dir_all(p.data).unwrap();
        }
    }

    #[test]
    fn finished_intents_are_kept_until_they_expire_and_bounded() {
        let finished: std::collections::HashMap<String, u64> = (0..5u64).map(|i| (format!("{i:x}{}", "0".repeat(63)), 100 + i)).collect();
        let record = finished_record(&finished, 3);
        let full: std::collections::HashMap<String, u64> = (0..1_200u64).map(|i| (format!("{i:064x}"), 1_800_000_000 + i)).collect();
        let bytes = serde_json::to_vec(&finished_record(&full, 1_200)).unwrap().len();
        assert!(bytes < 32 * 1024, "an hour of quotes fits a journal record: {bytes} bytes");
        let back = finished_from(&record, 102);
        let mut kept: Vec<_> = back.iter().map(|(d, e)| (d.len(), *e)).collect();
        kept.sort();
        assert_eq!(kept, [(FINISHED_PREFIX, 103), (FINISHED_PREFIX, 104)], "the latest three kept, the expired dropped on reading");
    }

    /// An EVM endpoint not checked yet (it did not answer at start-up) holds back no NPT
    /// refund, and nothing that needs the EVM chain runs meanwhile.
    #[test]
    fn an_unchecked_evm_endpoint_holds_back_no_npt_refund() {
        let evm = Node::local("http://127.0.0.1:1").unwrap();
        let wallet = Wallet::from_hex(&"11".repeat(32)).unwrap();
        let key = SigningKey::from_bytes(&[7; 32]);
        let sent = fake_provider("unchecked", r#"{"found":true,"height":3,"aocl_index":0,"depth":3,"tip":5}"#, "{}");
        let c = Chains { neptune: &sent, evm: &evm, wallet: &wallet, evm2: None };
        let mut deal = a_deal();
        std::mem::swap(&mut deal.intent.body.give, &mut deal.intent.body.want);
        (deal.stage, deal.swap_id, deal.neptune_refund_ms, deal.evm_unchecked) = (Stage::AwaitEvm, Some("aa".repeat(8)), 1_000, true);
        deal.poll(&key, Net::Test, &c).unwrap();
        assert_eq!(deal.stage, Stage::Settling, "the NPT refund went out");
        let mut waiting = a_deal();
        waiting.evm_unchecked = true;
        waiting.poll(&key, Net::Test, &c).unwrap();
        assert_eq!(waiting.stage, Stage::AwaitClaim, "a step that reads the EVM chain waits");
        let ops = std::fs::read_to_string(sent.data.join("ops")).unwrap();
        assert!(ops.contains("htlc_refund") && !ops.contains("htlc_claim"), "{ops}");
        std::fs::remove_dir_all(sent.data).unwrap();
    }

    #[test]
    fn a_lock_notice_holds_a_deal_no_longer_than_its_time_limit() {
        let evm = Node::local("http://127.0.0.1:1").unwrap();
        let wallet = Wallet::from_hex(&"11".repeat(32)).unwrap();
        let provider = fake_provider("limit", "{}", "{}");
        let key = SigningKey::from_bytes(&[7; 32]);
        let mut deal = a_deal();
        (deal.stage, deal.note) = (Stage::AwaitNpt, Some(json!({"amount": "1"})));
        deal.quote.body.expires_at = now_secs() - 3 * 3600 - 1;
        deal.poll(&key, Net::Test, &Chains { neptune: &provider, evm: &evm, wallet: &wallet, evm2: None }).unwrap();
        assert_eq!(deal.stage, Stage::Failed, "{}", deal.line);
        assert!(std::fs::read_to_string(provider.data.join("ops")).is_err(), "no chain search for a lock past its time");
        std::fs::remove_dir_all(provider.data).unwrap();
    }

    #[test]
    fn a_neptune_claim_counts_only_once_it_has_settled() {
        let evm = Node::local("http://127.0.0.1:1").unwrap();
        let wallet = Wallet::from_hex(&"11".repeat(32)).unwrap();
        for (name, depth, done) in [("shallow", 1, false), ("settled", NPT_SETTLED_DEPTH, true)] {
            let spent = format!(r#"{{"found":true,"spent":true,"by_claim":true,"depth":{depth},"tip":9}}"#);
            let provider = fake_provider(name, "{}", &spent);
            let mut deal = a_deal();
            (deal.stage, deal.submitted) = (Stage::Settling, Some((now_secs(), true)));
            deal.settle(&Chains { neptune: &provider, evm: &evm, wallet: &wallet, evm2: None }, now_secs()).unwrap();
            assert_eq!(deal.stage == Stage::Done, done, "{name}: {}", deal.line);
            std::fs::remove_dir_all(provider.data).unwrap();
        }
    }

    #[test]
    fn a_kept_lock_never_on_chain_closes_the_deal_only_once_its_input_is_spent_back() {
        let evm = Node::local("http://127.0.0.1:1").unwrap();
        let wallet = Wallet::from_hex(&"11".repeat(32)).unwrap();
        let key = SigningKey::from_bytes(&[7; 32]);
        let settled = format!(r#"{{"input_spent":true,"depth":{NPT_SETTLED_DEPTH}}}"#);
        // (name, past the wait, what htlc_cancel answers, stage after, cancel asked)
        let cases = [
            ("early", 0, "{}", Stage::AwaitEvm, false),
            ("spending back", 1, r#"{"sent":true}"#, Stage::AwaitEvm, true),
            ("spent back, shallow", 1, r#"{"input_spent":true,"depth":1}"#, Stage::AwaitEvm, true),
            ("spent back, settled", 1, settled.as_str(), Stage::Failed, true),
        ];
        for (name, past, cancel, stage, asked) in cases {
            let tip_at_ms = 1_000 + NPT_NEVER_LANDED_MS + past;
            let spent = format!(r#"{{"found":false,"spent":false,"tip":5,"tip_at_ms":{tip_at_ms}}}"#);
            let provider = fake_provider_with(&name.replace([' ', ','], "-"), r#"{"found":false,"tip":5}"#, &spent, cancel);
            let mut deal = a_deal();
            std::mem::swap(&mut deal.intent.body.give, &mut deal.intent.body.want);
            (deal.stage, deal.swap_id, deal.neptune_refund_ms) = (Stage::AwaitEvm, Some("aa".repeat(8)), 1_000);
            deal.poll(&key, Net::Test, &Chains { neptune: &provider, evm: &evm, wallet: &wallet, evm2: None }).unwrap();
            assert_eq!(deal.stage, stage, "{name}: {}", deal.line);
            let ops = std::fs::read_to_string(provider.data.join("ops")).unwrap();
            assert_eq!(ops.contains("htlc_cancel"), asked, "{name}");
            assert!(!ops.contains("htlc_refund"), "{name}: no refund of a lock not on chain");
            std::fs::remove_dir_all(provider.data).unwrap();
        }
    }

    /// An EVM endpoint on this computer that answers each method as given and logs the
    /// methods it is asked for.
    fn fake_evm(answers: Vec<(&'static str, Value)>) -> (Node, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some(at) = text.find("\r\n\r\n") {
                        let length = text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()));
                        if text.len() >= at + 4 + length.unwrap_or(0) {
                            break Some(text[at + 4..].to_string());
                        }
                    }
                };
                let Some(body) = body else { continue };
                let call: Value = serde_json::from_str(&body).unwrap();
                let method = call["method"].as_str().unwrap().to_string();
                log.lock().unwrap().push(method.clone());
                let result = answers.iter().find(|(m, _)| *m == method).map(|(_, v)| v.clone()).unwrap_or(Value::Null);
                let reply = json!({ "jsonrpc": "2.0", "id": call["id"], "result": result }).to_string();
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
            }
        });
        (Node::local(&url).unwrap(), asked)
    }

    /// `locks(id)` as the contract answers it: unspent, refunding at `refund_after`.
    fn lock_answer(refund_after: u64) -> Value {
        let mut ret = vec![0u8; 7 * 32];
        ret[3 * 32 + 24..4 * 32].copy_from_slice(&refund_after.to_be_bytes());
        json!(hex(&ret))
    }

    #[test]
    fn our_evm_claim_is_sent_again_only_after_a_wait_and_only_before_the_refund_time() {
        let wallet = Wallet::from_hex(&"11".repeat(32)).unwrap();
        let key = SigningKey::from_bytes(&[7; 32]);
        let now = now_secs();
        let refund_after = now + 7_200;
        // (name, claim kept, Base's clock, sent again)
        let cases = [
            ("just sent", Some(now), now, false),
            ("sent a while ago", Some(now - CLAIM_RESEND_SECS - 1), now, true),
            ("past the refund time", Some(now - CLAIM_RESEND_SECS - 1), refund_after, false),
            ("asked, never signed, margin whole", None, now, true),
            ("asked, never signed, margin gone", None, refund_after - 3_599, false),
        ];
        for (name, kept, chain_now, again) in cases {
            let (evm, asked) = fake_evm(vec![
                ("eth_getLogs", json!([])),
                ("eth_blockNumber", json!("0x20")),
                ("eth_call", lock_answer(refund_after)),
                ("eth_getBlockByNumber", json!({ "timestamp": format!("0x{chain_now:x}") })),
                ("eth_getTransactionCount", json!("0x0")),
                ("eth_gasPrice", json!("0x1")),
                ("eth_estimateGas", json!("0x5208")),
                ("eth_chainId", json!("0x2105")),
                ("eth_sendRawTransaction", json!(format!("0x{}", "ab".repeat(32)))),
            ]);
            let provider = fake_provider(&format!("resend-{}", name.replace(' ', "-")), "{}", "{}");
            let mut deal = a_deal();
            std::mem::swap(&mut deal.intent.body.give, &mut deal.intent.body.want);
            (deal.stage, deal.swap_id, deal.neptune_refund_ms, deal.evm_from_block) = (Stage::ClaimEvm, Some("aa".repeat(8)), 4_000_000_000_000, Some(1));
            deal.claim_sent = true;
            deal.claim_tx = kept.map(|at| (format!("0x{}", "cd".repeat(32)), at));
            deal.claim_nonce = kept.map(|_| (5, 100));
            deal.poll(&key, Net::Test, &Chains { neptune: &provider, evm: &evm, wallet: &wallet, evm2: None }).unwrap();
            let sent = asked.lock().unwrap().iter().any(|m| m == "eth_sendRawTransaction");
            assert_eq!(sent, again, "{name}: {}", deal.line);
            if again && kept.is_some() {
                // Sent again: the claim before it replaced, same nonce at a higher price.
                assert_eq!(deal.claim_nonce, Some((5, 126)), "{name}");
            }
            assert_eq!(deal.stage, Stage::ClaimEvm, "{name}: the deal keeps its claim");
            if again {
                let (hash, at) = deal.claim_tx.clone().unwrap();
                assert!(hash != format!("0x{}", "cd".repeat(32)) && at >= now, "{name}: the new claim is kept");
                let ops = std::fs::read_to_string(provider.data.join("ops")).unwrap();
                assert!(ops.contains("swap_save"), "{name}: kept before it was sent");
            }
            std::fs::remove_dir_all(provider.data).unwrap();
        }

        // A block used the earlier claim's nonce (another transaction of ours): signed anew
        // with a fresh nonce at the asked price, never stuck on "nonce too low".
        let (evm, _) = fake_evm(vec![
            ("eth_getLogs", json!([])),
            ("eth_blockNumber", json!("0x20")),
            ("eth_call", lock_answer(refund_after)),
            ("eth_getBlockByNumber", json!({ "timestamp": format!("0x{now:x}") })),
            ("eth_getTransactionCount", json!("0x9")),
            ("eth_gasPrice", json!("0x1")),
            ("eth_estimateGas", json!("0x5208")),
            ("eth_chainId", json!("0x2105")),
            ("eth_sendRawTransaction", json!(format!("0x{}", "ab".repeat(32)))),
        ]);
        let provider = fake_provider("resend-fresh-nonce", "{}", "{}");
        let mut deal = a_deal();
        std::mem::swap(&mut deal.intent.body.give, &mut deal.intent.body.want);
        (deal.stage, deal.swap_id, deal.neptune_refund_ms, deal.evm_from_block) = (Stage::ClaimEvm, Some("aa".repeat(8)), 4_000_000_000_000, Some(1));
        (deal.claim_sent, deal.claim_tx, deal.claim_nonce) = (true, Some((format!("0x{}", "cd".repeat(32)), now - CLAIM_RESEND_SECS - 1)), Some((5, 100)));
        deal.poll(&key, Net::Test, &Chains { neptune: &provider, evm: &evm, wallet: &wallet, evm2: None }).unwrap();
        assert_eq!(deal.claim_nonce, Some((9, 1)));
        std::fs::remove_dir_all(provider.data).unwrap();

        // Once our claim is out, no lock notice can name another lock.
        let mut deal = a_deal();
        (deal.stage, deal.claim_sent) = (Stage::AwaitEvm, true);
        let notice = EvmLocked { v: PROTOCOL_VERSION, deal: "00".repeat(32), contract: hex(&HTLC_ADDRESS)[2..].to_string(), id: "01".repeat(32) };
        let signer = deal.intent.signer;
        assert!(deal.on_evm_locked(Decoded { body: notice, signer, digest: String::new() }).unwrap_err().to_string().contains("kept"));
        assert_eq!(deal.evm_id, Some([9; 32]));
    }
}
