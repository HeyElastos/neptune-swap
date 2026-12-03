//! The Neptune leg of swaps, per network: HTLC locks this wallet gave (with
//! their secrets) and the swap keys it handed out.
//!
//! Stored in `<network>/swaps.json`, owner-only (0600) like the phrase: it
//! holds the secrets of open locks. **Plain text: development only.**

use std::fs;

use anyhow::{bail, ensure, Context, Result};
use light_core::neptune_primitives::network::Network;
use light_core::rpc;
use light_core::swap::{hex, hex_bytes, locate, new_secret, spent_in, AdditionRecord, HtlcNote, HtlcSpend, Located};
use light_core::LightWallet;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{blocks, prove_and_submit, submit_witness, Node, Wallets, BATCH};

/// How a lock, claim or refund is proven: here and now (a stdio caller that waits), or on a
/// background thread the caller follows with `job_status` (the Runtime, which does not wait
/// minutes for one reply).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Proving {
    Wait,
    Background,
}

/// A lock this wallet gave.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Lock {
    id: String,
    /// The 32-byte secret, hex. The NPT giver holds it and reveals it by
    /// claiming the other chain.
    secret: String,
    note: HtlcNote,
    refund_index: u64,
    /// The node's tip when the lock was sent: the lock lands after it.
    sent_at_height: u64,
    located: Option<Located>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Book {
    /// The next swap key index (claim and refund keys share the sequence).
    next_index: u64,
    locks: Vec<Lock>,
    /// Secrets made before their lock (`htlc_prepare`): the NPT giver puts the
    /// hash lock in its Accept, then locks.
    #[serde(default)]
    prepared: Vec<Prepared>,
    /// The outputs of this wallet's claims and refunds, newest last: they mark a spend as its own.
    #[serde(default)]
    spends: Vec<AdditionRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Prepared {
    id: String,
    secret: String,
    /// When it was made (ms; 0 in books from before this was kept).
    #[serde(default)]
    made_ms: u64,
}

/// A prepared secret is dropped a day after it was made: the quote it answered is long gone
/// by then, and a secret with no lock guards nothing (a late `htlc_lock` fails, locking nothing).
const PREPARED_MS: u64 = 24 * 3600 * 1000;

/// Spend outputs kept (each claim or refund, resubmitted ones too, adds one); the oldest go.
const SPENDS_KEPT: usize = 1000;

impl Wallets {
    fn book(&self, network_id: &str) -> Result<Book> {
        match fs::read(self.dir(network_id)?.join("swaps.json")) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Book::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save_book(&self, network_id: &str, book: &Book) -> Result<()> {
        super::write_flushed(&self.dir(network_id)?, "swaps.json", &serde_json::to_vec(book)?)
    }

    fn take_index(&self, network_id: &str, book: &mut Book) -> Result<u64> {
        let index = book.next_index;
        book.next_index += 1;
        self.save_book(network_id, book)?;
        Ok(index)
    }

    /// A fresh swap key: its lock goes to the counterparty as this wallet's
    /// claim key.
    pub fn htlc_claim_lock(&self, network_id: &str, network: Network) -> Result<Value> {
        let wallet = self.load(network_id, network)?.context("no wallet")?;
        let mut book = self.book(network_id)?;
        let index = self.take_index(network_id, &mut book)?;
        Ok(json!({ "index": index, "claim_lock": wallet.swap_lock(index).to_hex() }))
    }

    /// Makes a swap's secret ahead of its lock and returns the hash lock, for
    /// the NPT giver's Accept. `htlc_lock` with this `swap_id` uses it.
    pub fn htlc_prepare(&self, network_id: &str, network: Network, now_ms: u64) -> Result<Value> {
        self.load(network_id, network)?.context("no wallet")?;
        let (secret, hash_lock) = new_secret();
        let id = hex(&hash_lock)[..16].to_string();
        let mut book = self.book(network_id)?;
        book.prepared.retain(|p| now_ms.saturating_sub(p.made_ms) < PREPARED_MS);
        book.prepared.push(Prepared { id: id.clone(), secret: hex(&secret), made_ms: now_ms });
        self.save_book(network_id, &book)?;
        Ok(json!({ "swap_id": id, "hash_lock": hex(&hash_lock) }))
    }

    /// Locks `amount` NPT for the holder of `claim_lock`, refundable to this
    /// wallet from `refund_after_ms`. The secret is made here, or taken from
    /// `htlc_prepare` (`swap_id`): the NPT giver holds it.
    pub fn htlc_lock(
        &self,
        network_id: &str,
        network: Network,
        amount: &str,
        fee: &str,
        claim_lock: &str,
        refund_after_ms: u64,
        prepared: Option<&str>,
        now_ms: u64,
        node: &dyn Node,
        proving: Proving,
    ) -> Result<Value> {
        ensure!(refund_after_ms > now_ms, "the refund time must be in the future");
        let claim_lock = light_core::neptune_wallet::twenty_first::prelude::Digest::try_from_hex(claim_lock.trim())
            .context("the claim lock is not a digest")?;
        // Asked again for a prepared swap that is already locked (a lost reply, a reloaded
        // page): the same lock, never a second one.
        if let Some(id) = prepared {
            let book = self.book(network_id)?;
            if let Some(lock) = book.locks.iter().find(|l| l.id == id) {
                ensure!(lock.note.claim_lock.eq_ignore_ascii_case(&claim_lock.to_hex()), "that swap is locked for another claim key");
                return Ok(json!({ "swap_id": lock.id, "hash_lock": lock.note.hash_lock, "note": lock.note, "from_height": lock.sent_at_height, "existing": true }));
            }
        }
        if proving == Proving::Background {
            let jobs = self.jobs.lock().map_err(|_| anyhow::anyhow!("jobs lock"))?;
            ensure!(!Self::proving(&jobs, network_id), "a transaction is still being proven; wait for it first");
        }
        let prepared = match prepared {
            None => None,
            Some(id) => {
                let book = self.book(network_id)?;
                let p = book.prepared.iter().find(|p| p.id == id).context("no such prepared swap")?;
                let secret: [u8; 32] =
                    hex_bytes(&p.secret)?.try_into().map_err(|_| anyhow::anyhow!("a stored secret is not 32 bytes"))?;
                Some((id.to_string(), secret))
            }
        };
        let mut wallet = self.load(network_id, network)?.context("no wallet")?;
        let tip = self.catch_up(network_id, &mut wallet, node)?;
        let plan = wallet.plan_spend(amount, fee, now_ms)?;
        // The wallet's own membership proofs when it has them: the node then
        // does not learn which coins fund the lock.
        let basis = match wallet.own_basis(&plan) {
            Some(own) => own,
            None => wallet.node_basis(
                &plan,
                rpc::parse_membership_snapshot(&node.call(rpc::restore_membership_proof_request(plan.index_sets.clone()))?)?,
            )?,
        };
        let mut book = self.book(network_id)?;
        let refund_index = self.take_index(network_id, &mut book)?;
        let (secret, hash_lock) = match prepared {
            None => new_secret(),
            Some((id, secret)) => {
                book.prepared.retain(|p| p.id != id);
                (secret, light_core::swap::hash_lock(&secret))
            }
        };
        let (details, note) =
            wallet.build_htlc_lock(&plan, hash_lock, refund_after_ms, claim_lock, refund_index, basis, now_ms)?;
        // Keep the secret before anything is sent: a lock whose secret was
        // lost could only be refunded.
        let id = hex(&hash_lock)[..16].to_string();
        book.locks.push(Lock { id: id.clone(), secret: hex(&secret), note: note.clone(), refund_index, sent_at_height: tip, located: None });
        self.save_book(network_id, &book)?;
        let reply = json!({ "swap_id": id, "hash_lock": hex(&hash_lock), "note": note, "from_height": tip });
        match proving {
            Proving::Wait => {
                prove_and_submit(&details, node)?;
                self.save_state(network_id, &wallet)?;
                Ok(reply)
            }
            Proving::Background => {
                let mut jobs = self.jobs.lock().map_err(|_| anyhow::anyhow!("jobs lock"))?;
                ensure!(!Self::proving(&jobs, network_id), "a transaction is still being proven; wait for it first");
                self.save_state(network_id, &wallet)?;
                let job = Self::spawn_job(&mut jobs, network_id, details.primitive_witness(), network, node, None, reply.clone(), now_ms);
                let mut reply = reply;
                reply["job"] = json!(job);
                Ok(reply)
            }
        }
    }

    /// The secret of a lock this wallet gave.
    pub fn htlc_secret(&self, network_id: &str, swap_id: &str) -> Result<Value> {
        let book = self.book(network_id)?;
        let lock = book.locks.iter().find(|l| l.id == swap_id).context("no such swap")?;
        Ok(json!({ "secret": lock.secret }))
    }

    /// Where a lock is on chain: this wallet's own (by id) or a note from a
    /// counterparty, searched from `from_height`. `locked: false`: this wallet made no lock
    /// with that id, so none went out (`htlc_lock` keeps a lock before sending it).
    pub fn htlc_status(&self, network_id: &str, swap_id: Option<&str>, note: Option<HtlcNote>, from_height: u64, node: &dyn Node) -> Result<Value> {
        let tip = rpc::parse_height(&node.call(rpc::height_request())?)?;
        let located = match (swap_id, note) {
            (Some(id), _) if !self.book(network_id)?.locks.iter().any(|l| l.id == id) => {
                return Ok(json!({ "found": false, "locked": false, "tip": tip }))
            }
            (Some(id), _) => self.locate_own(network_id, id, node)?,
            (None, Some(note)) => {
                note.check()?;
                find(&note, from_height, tip, node)?
            }
            (None, None) => bail!("name a swap_id or give a note"),
        };
        Ok(match located {
            Some(at) => json!({ "found": true, "height": at.height, "aocl_index": at.aocl_index, "depth": tip.saturating_sub(at.height) + 1, "tip": tip }),
            None => json!({ "found": false, "tip": tip }),
        })
    }

    fn locate_own(&self, network_id: &str, swap_id: &str, node: &dyn Node) -> Result<Option<Located>> {
        let (note, from) = {
            let book = self.book(network_id)?;
            let lock = book.locks.iter().find(|l| l.id == swap_id).context("no such swap")?;
            if lock.located.is_some() {
                return Ok(lock.located);
            }
            (lock.note.clone(), lock.sent_at_height)
        };
        // The search first; then the swap file is read, changed and written in
        // one step, so no copy read before a node call is ever written back.
        let tip = rpc::parse_height(&node.call(rpc::height_request())?)?;
        let located = find(&note, from, tip, node)?;
        if let Some(at) = located {
            let mut book = self.book(network_id)?;
            if let Some(lock) = book.locks.iter_mut().find(|l| l.id == swap_id) {
                lock.located = Some(at);
                self.save_book(network_id, &book)?;
            }
        }
        Ok(located)
    }

    /// Claims a counterparty's lock with the revealed secret and this
    /// wallet's swap key `claim_index`, to this wallet's address.
    #[allow(clippy::too_many_arguments)]
    pub fn htlc_claim(
        &self,
        network_id: &str,
        network: Network,
        note: HtlcNote,
        preimage: &str,
        claim_index: u64,
        fee: &str,
        from_height: u64,
        now_ms: u64,
        node: &dyn Node,
        proving: Proving,
    ) -> Result<Value> {
        let preimage: [u8; 32] = hex_bytes(preimage)?.try_into().map_err(|_| anyhow::anyhow!("the secret is 32 bytes"))?;
        // From the seed alone when the state does not read (never saved then).
        let (mut wallet, saveable) = self.spend_wallet(network_id, network)?;
        note.check()?;
        let tip = rpc::parse_height(&node.call(rpc::height_request())?)?;
        let at = find(&note, from_height, tip, node)?.context("the lock is not on chain (yet)")?;
        let reply = json!({ "claimed": note.amount, "fee": fee.trim(), "lock_height": at.height });
        self.spend(network_id, &mut wallet, saveable, &note, at, HtlcSpend::Claim { preimage, claim_index }, fee, now_ms, node, proving, reply)
    }

    /// Takes a lock this wallet gave back, from its refund time on.
    #[allow(clippy::too_many_arguments)]
    pub fn htlc_refund(&self, network_id: &str, network: Network, swap_id: &str, fee: &str, now_ms: u64, node: &dyn Node, proving: Proving) -> Result<Value> {
        let (mut wallet, saveable) = self.spend_wallet(network_id, network)?;
        let at = self.locate_own(network_id, swap_id, node)?.context("the lock is not on chain (yet)")?;
        let book = self.book(network_id)?;
        let lock = book.locks.iter().find(|l| l.id == swap_id).context("no such swap")?;
        let reply = json!({ "refunded": lock.note.amount, "fee": fee.trim(), "lock_height": at.height });
        self.spend(network_id, &mut wallet, saveable, &lock.note, at, HtlcSpend::Refund { refund_index: lock.refund_index }, fee, now_ms, node, proving, reply)
    }

    #[allow(clippy::too_many_arguments)]
    fn spend(
        &self,
        network_id: &str,
        wallet: &mut LightWallet,
        saveable: bool,
        note: &HtlcNote,
        at: Located,
        spend: HtlcSpend,
        fee: &str,
        now_ms: u64,
        node: &dyn Node,
        proving: Proving,
        reply: Value,
    ) -> Result<Value> {
        let snapshot = rpc::parse_membership_snapshot(
            &node.call(rpc::restore_membership_proof_request(vec![LightWallet::htlc_index_set(note, at)]))?,
        )?;
        let witness = wallet.build_htlc_spend(note, at, spend, fee, snapshot, now_ms)?;
        // The key this spend pays is kept before anything is sent, so a spend
        // built again pays the same one and no other spend ever does. A wallet
        // built from the seed alone (its state did not read) is never saved.
        if saveable {
            self.save_state(network_id, wallet)?;
        }
        // Kept before anything is sent: by it `htlc_spent` knows the spend as this wallet's.
        let mut book = self.book(network_id)?;
        book.spends.extend(&witness.kernel.outputs);
        book.spends.drain(..book.spends.len().saturating_sub(SPENDS_KEPT));
        self.save_book(network_id, &book)?;
        match proving {
            Proving::Wait => {
                submit_witness(witness, wallet.network(), node)?;
                Ok(reply)
            }
            Proving::Background => {
                let mut jobs = self.jobs.lock().map_err(|_| anyhow::anyhow!("jobs lock"))?;
                ensure!(!Self::proving(&jobs, network_id), "a transaction is still being proven; wait for it first");
                let job = Self::spawn_job(&mut jobs, network_id, witness, wallet.network(), node, None, reply.clone(), now_ms);
                let mut reply = reply;
                reply["job"] = json!(job);
                Ok(reply)
            }
        }
    }

    /// Whether a lock (this wallet's own by `swap_id`, or a counterparty's `note`) has been
    /// spent on chain, and how deep that spend is.
    pub fn htlc_spent(&self, network_id: &str, swap_id: Option<&str>, note: Option<HtlcNote>, from_height: u64, node: &dyn Node) -> Result<Value> {
        let book = self.book(network_id)?;
        let (note, from) = match (swap_id, note) {
            (Some(id), _) => {
                let lock = book.locks.iter().find(|l| l.id == id).context("no such swap")?;
                (lock.note.clone(), lock.sent_at_height)
            }
            (None, Some(note)) => (note, from_height),
            (None, None) => bail!("name a swap_id or give a note"),
        };
        let tip = rpc::parse_height(&node.call(rpc::height_request())?)?;
        let Some(at) = find(&note, from, tip, node)? else {
            // The tip's time: "not found" means something only once the node's chain reaches
            // well past the lock's refund time (a node behind or syncing knows too little).
            let tip_at_ms = blocks(node, tip, tip)?
                .first()
                .map(|b| light_core::neptune_consensus::block::block_kernel::BlockKernel::from(b.kernel.clone()).header.timestamp.to_millis())
                .unwrap_or(0);
            return Ok(json!({ "found": false, "spent": false, "tip": tip, "tip_at_ms": tip_at_ms }));
        };
        let mut start = at.height;
        let deadline = std::time::Instant::now() + SEARCH_LIMIT;
        while start <= tip {
            if std::time::Instant::now() >= deadline {
                bail!("the search for the lock's spend reached block {start} of {tip} in time; ask again");
            }
            let end = tip.min(start + BATCH - 1);
            if let Some((height, ours)) = spent_in(&note, at, &blocks(node, start, end)?, &book.spends) {
                // Only the receiver claims and only the giver refunds: a spend of ours is the
                // refund of our own lock, or the claim of a counterparty's.
                let by_claim = ours != swap_id.is_some();
                return Ok(json!({ "found": true, "spent": true, "height": height, "depth": tip.saturating_sub(height) + 1, "by_claim": by_claim, "tip": tip }));
            }
            start = end + 1;
        }
        Ok(json!({ "found": true, "spent": false, "tip": tip }))
    }

    /// The NPT receiver's check of a counterparty's lock before it locks anything itself:
    /// the note is exactly the agreed lock (hash lock, this wallet's claim key at
    /// `claim_index`, `amount_nau`, no other coin, no time lock), it refunds no earlier than
    /// `least_refund_after_ms`, and it is on this provider's own node at `min_depth` or more.
    #[allow(clippy::too_many_arguments)]
    pub fn htlc_check(
        &self,
        network_id: &str,
        network: Network,
        note: HtlcNote,
        from_height: u64,
        hash_lock: &str,
        claim_index: u64,
        amount_nau: &str,
        least_refund_after_ms: u64,
        min_depth: u64,
        node: &dyn Node,
    ) -> Result<Value> {
        let wallet = self.load(network_id, network)?.context("no wallet")?;
        note.check()?;
        ensure!(note.hash_lock.eq_ignore_ascii_case(hash_lock.trim()), "the lock is under another secret");
        ensure!(note.claim_lock.eq_ignore_ascii_case(&wallet.swap_lock(claim_index).to_hex()), "the lock is not claimable by this wallet");
        let amount: i128 = amount_nau.trim().parse().context("the amount is not a whole number of nau")?;
        ensure!(note.utxo.get_native_currency_amount().to_nau() == amount, "the lock holds another amount than agreed");
        ensure!(note.refund_after_ms >= least_refund_after_ms, "the lock refunds too early");
        let tip = rpc::parse_height(&node.call(rpc::height_request())?)?;
        Ok(match find(&note, from_height, tip, node)? {
            Some(at) => {
                let depth = tip.saturating_sub(at.height) + 1;
                json!({ "found": true, "depth": depth, "deep_enough": depth >= min_depth, "height": at.height, "refund_after_ms": note.refund_after_ms, "tip": tip })
            }
            None => json!({ "found": false, "deep_enough": false, "refund_after_ms": note.refund_after_ms, "tip": tip }),
        })
    }
}

/// How long one search of the chain may run: a slow or far-behind node must never hold a
/// caller (the solver drives other deals' claims) for longer.
const SEARCH_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

/// Searches blocks `from..=tip` for the note's coin (never block 0: genesis
/// holds no lock, and nodes serve no range that starts there).
fn find(note: &HtlcNote, from: u64, tip: u64, node: &dyn Node) -> Result<Option<Located>> {
    let mut start = from.max(1);
    let deadline = std::time::Instant::now() + SEARCH_LIMIT;
    while start <= tip {
        if std::time::Instant::now() >= deadline {
            bail!("the search for the lock reached block {start} of {tip} in time; ask again");
        }
        let end = tip.min(start + BATCH - 1);
        if let Some(at) = locate(note, &blocks(node, start, end)?) {
            return Ok(Some(at));
        }
        start = end + 1;
    }
    Ok(None)
}
