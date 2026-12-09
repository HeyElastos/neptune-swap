//! The Neptune leg of swaps, per network: HTLC locks this wallet gave (with
//! their secrets) and the swap keys it handed out.
//!
//! Stored in `<network>/swaps.json`, owner-only (0600) like the phrase: it
//! holds the secrets of open locks. **Plain text: development only.**

use std::fs;

use anyhow::{bail, ensure, Context, Result};
use light_core::neptune_primitives::network::Network;
use light_core::rpc;
use intents_protocol::lock_note;
use light_core::swap::{block_records, hex, hex_bytes, locate, new_secret, record_announcement, spent_in, AdditionRecord, ClaimToTerms, HtlcNote, HtlcSpend, Located, ONE_NOTE_KEY};
use light_core::LightWallet;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::view::{self, Tip};
use super::{prove_and_submit, submit_witness, Node, Wallets};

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
    /// The wallet's own height when the lock was sent: the lock lands after it.
    sent_at_height: u64,
    located: Option<Located>,
    /// The index-set hashes of the coins the lock spends: if it never lands, one is spent
    /// back, which makes the lock impossible.
    #[serde(default)]
    inputs: Vec<String>,
    /// When that spend back was last sent (ms).
    #[serde(default)]
    cancel_sent_ms: Option<u64>,
    /// The background job sending the lock (its failure may still have sent it).
    #[serde(default)]
    job: Option<String>,
    /// Whether the node took the lock (a lock sent while the caller waited); a lock kept
    /// with neither this nor a job may have gone out or not, and is made again from the
    /// same coins when asked again.
    #[serde(default = "yes")]
    sent: bool,
    /// Known never to have reached the node (it refused it, or it failed before the submit):
    /// its coins are free again.
    #[serde(default)]
    never_sent: bool,
}

fn yes() -> bool {
    true
}

/// How often a spend back is sent again while it has not landed.
const CANCEL_RESEND_MS: u64 = 10 * 60 * 1000;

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
    /// Counterparties' locks for this wallet, found by a restore (sealed to its note keys).
    #[serde(default)]
    received: Vec<Received>,
    /// The outputs of this wallet's spends of each lock (by the lock coin's commitment): a
    /// spend is this wallet's only if its block holds one of these for that very lock.
    #[serde(default)]
    spends_by_lock: std::collections::BTreeMap<String, Vec<AdditionRecord>>,
    /// The keys of `spends_by_lock`, oldest first.
    #[serde(default)]
    spends_order: Vec<String>,
    /// The claim-to terms (docs/watchtower.md) handed out with each claim key, by its index:
    /// a counterparty's lock for that key is taken only with exactly these. Their keys are
    /// scanned for coins whenever the wallet loads.
    #[serde(default)]
    claim_to: std::collections::BTreeMap<u64, ClaimToTerms>,
}

/// A lock a counterparty made for this wallet, as its sealed copy on chain says.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Received {
    note: HtlcNote,
    claim_index: u64,
    height: u64,
}

/// The giver's own record of a lock, sealed into the lock's transaction to the giver's seed.
#[derive(Serialize, Deserialize)]
struct OwnRecord {
    secret: String,
    note: HtlcNote,
    refund_index: u64,
}

/// The note sealed to the receiver's note key; the claim index beside a key that serves all
/// the receiver's swaps.
#[derive(Serialize, Deserialize)]
struct TheirRecord {
    note: HtlcNote,
    #[serde(default)]
    claim_index: Option<u64>,
}

/// The swap file is missing: never read as "no swaps", since the locks may be on chain.
#[derive(Debug)]
pub struct NoSwapFile;

impl std::fmt::Display for NoSwapFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no swap file: restore this wallet's swaps from the chain first (htlc_restore)")
    }
}

impl std::error::Error for NoSwapFile {}

/// Note keys a restore tries beyond the highest swap key this wallet knows of.
const NOTE_KEYS_SEARCHED: u64 = 256;
/// The most note keys a restore tries.
const NOTE_KEYS_MAX: u64 = 1 << 16;

/// Where a restore that ran out of time goes on from.
#[derive(Default, Serialize, Deserialize)]
struct RestoreProgress {
    next: u64,
    last: Option<String>,
    /// Note keys this pass tries (0 before the first).
    #[serde(default)]
    searched: u64,
    locks: Vec<Lock>,
    received: Vec<Received>,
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

/// Prepared secrets kept at most.
const PREPARED_KEPT: usize = 1000;

/// Swap-key indices stay below this: far above any wallet's count, and every derived key's
/// height stays inside the field.
pub(crate) const SWAP_INDEX_MAX: u64 = 1 << 31;

/// Spend outputs kept (each claim or refund, resubmitted ones too, adds one); the oldest go.
const SPENDS_KEPT: usize = 1000;

impl Wallets {
    /// This wallet's lock `swap_id`, if it made one: whether it is known never to have been
    /// sent, and the coins it spends.
    pub(crate) fn lock_record(&self, network_id: &str, swap_id: &str) -> Result<Option<(bool, Vec<String>)>> {
        Ok(self.book_if_any(network_id)?.and_then(|b| b.locks.into_iter().find(|l| l.id == swap_id)).map(|l| (l.never_sent, l.inputs)))
    }

    fn book(&self, network_id: &str) -> Result<Book> {
        self.book_if_any(network_id)?.ok_or_else(|| NoSwapFile.into())
    }

    fn book_if_any(&self, network_id: &str) -> Result<Option<Book>> {
        match fs::read(self.dir(network_id)?.join("swaps.json")) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// An empty swap file, for a wallet that is new (it has no swaps anywhere).
    pub(crate) fn new_book(&self, network_id: &str) -> Result<()> {
        self.save_book(network_id, &Book::default())
    }

    pub(crate) fn has_book(&self, network_id: &str) -> bool {
        self.dir(network_id).is_ok_and(|d| d.join("swaps.json").exists())
    }

    fn save_book(&self, network_id: &str, book: &Book) -> Result<()> {
        super::write_flushed(&self.dir(network_id)?, "swaps.json", &serde_json::to_vec(book)?)
    }

    fn take_index(&self, network_id: &str, book: &mut Book) -> Result<u64> {
        let index = book.next_index;
        ensure!(index < SWAP_INDEX_MAX, "this wallet has used every swap key");
        book.next_index += 1;
        self.save_book(network_id, book)?;
        Ok(index)
    }

    /// A fresh swap key: its lock goes to the counterparty as this wallet's
    /// claim key.
    ///
    /// With it comes the note key the NPT giver seals the lock's note to: the key of this
    /// index, or with `one_key` (a solver) one key for all swaps.
    ///
    /// With `claim_to` (a user who receives NPT) come claim-to terms for the lock, for its
    /// accept: kept here before they leave, so the lock is checked against them and their coin
    /// is found.
    pub fn htlc_claim_lock(&self, network_id: &str, network: Network, one_key: bool, claim_to: bool) -> Result<Value> {
        let mut wallet = self.load(network_id, network)?.context("no wallet")?;
        let mut book = self.book(network_id)?;
        let index = self.take_index(network_id, &mut book)?;
        let note_key = lock_note::note_public(&wallet.note_key_secret(if one_key { ONE_NOTE_KEY } else { index }));
        let claim_to = if !claim_to {
            None
        } else {
            let terms = wallet.claim_to_terms()?;
            book.claim_to.insert(index, terms.clone());
            self.save_book(network_id, &book)?;
            Some(terms)
        };
        Ok(json!({ "index": index, "claim_lock": wallet.swap_lock(index).to_hex(), "note_key": hex(&note_key), "claim_to": claim_to }))
    }

    /// The claim-to keys this wallet's swaps name: those handed out, and those of the locks for
    /// it a restore found.
    pub(crate) fn claim_to_keys(&self, network_id: &str) -> Vec<u64> {
        let Ok(Some(book)) = self.book_if_any(network_id) else { return vec![] };
        let received = book.received.iter().filter_map(|r| r.note.claim_to.as_ref());
        book.claim_to.values().chain(received).map(|t| t.key_index).collect()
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
        // A bounded count, the oldest dropped first.
        book.prepared.drain(..book.prepared.len().saturating_sub(PREPARED_KEPT));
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
        note_key: Option<(&str, Option<u64>)>,
        claim_to: Option<ClaimToTerms>,
        now_ms: u64,
        node: &dyn Node,
        proving: Proving,
    ) -> Result<Value> {
        ensure!(refund_after_ms > now_ms, "the refund time must be in the future");
        let note_key: Option<([u8; 32], Option<u64>)> = match note_key {
            Some((key, index)) => Some((hex_bytes(key)?.try_into().map_err(|_| anyhow::anyhow!("a note key is 32 bytes"))?, index)),
            None => None,
        };
        let claim_lock = light_core::neptune_wallet::twenty_first::prelude::Digest::try_from_hex(claim_lock.trim())
            .context("the claim lock is not a digest")?;
        // A lock is made for a prepared swap only: asked again (a lost reply, a reloaded page,
        // the same approval) it is the same lock, never a second one.
        let id = prepared.context("a lock is made for a prepared swap (htlc_prepare)")?;
        let earlier = self.book(network_id)?.locks.into_iter().find(|l| l.id == id);
        let existing = |lock: &Lock| json!({ "swap_id": lock.id, "hash_lock": lock.note.hash_lock, "note": lock.note, "from_height": lock.sent_at_height, "existing": true });
        if let Some(lock) = &earlier {
            ensure!(lock.note.claim_lock.eq_ignore_ascii_case(&claim_lock.to_hex()), "that swap is locked for another claim key");
            ensure!(lock.note.claim_to == claim_to, "that swap is locked with other claim-to terms");
            // Sent (or being sent): the same lock, with no node asked. A job this process does
            // not know (lost in a restart mid-proof) and never marked sent counts as unsent: the
            // lock is made again from the very same coins below, so if the first did go out its
            // spent inputs make this answer the same lock after all.
            let unsent = lock.never_sent || lock.job.as_ref().map_or(!lock.sent, |job| self.job_failed(job) || (!lock.sent && !self.job_known(job)));
            if !unsent || now_ms >= lock.note.refund_after_ms {
                return Ok(existing(lock));
            }
        }
        let mut wallet = self.load(network_id, network)?.context("no wallet")?;
        let tip = self.catch_up(network_id, &mut wallet, node)?;
        if let Some(lock) = &earlier {
            let inputs: Vec<_> = lock.inputs.iter().filter_map(|h| light_core::neptune_wallet::twenty_first::prelude::Digest::try_from_hex(h).ok()).collect();
            // Made again only from the very same coins: if the first did go out after all,
            // at most one of the two lands, and both are the same lock coin. An input spent
            // (or coins that no longer cover this fee): the same lock, as it stands.
            if inputs.is_empty() || !wallet.plan_coins(&inputs, &lock.note.amount, fee).is_ok_and(|plan| plan.is_some()) {
                return Ok(existing(lock));
            }
            ensure!(light_core::send::parse_amount(amount)? == lock.note.utxo.get_native_currency_amount(), "that swap is locked for another amount");
        }
        if proving == Proving::Background {
            let jobs = self.jobs.lock().map_err(|_| anyhow::anyhow!("jobs lock"))?;
            ensure!(!Self::proving(&jobs, network_id), "a transaction is still being proven; wait for it first");
        }
        let secret: [u8; 32] = match &earlier {
            Some(lock) => hex_bytes(&lock.secret)?,
            None => {
                let book = self.book(network_id)?;
                hex_bytes(&book.prepared.iter().find(|p| p.id == id).context("no such prepared swap")?.secret)?
            }
        }
        .try_into()
        .map_err(|_| anyhow::anyhow!("a stored secret is not 32 bytes"))?;
        // On main net a swap starts only from a tip this wallet verified.
        if network == Network::Main {
            super::verify_at_tip(&mut wallet, node).context("a swap starts only from a tip this wallet verified")?;
        }
        // A refund time no later than the protocol allows from the chain's own clock: a
        // computer clock running ahead never locks the NPT for longer.
        let tip_ms = view::tip_now(node)?.timestamp_ms;
        ensure!(
            refund_after_ms <= tip_ms + (intents_protocol::MAX_LOCK_SECS + 600) * 1000,
            "the refund time lies further ahead of the chain's clock than any swap allows"
        );
        let plan = match &earlier {
            Some(lock) => {
                let inputs: Vec<_> = lock.inputs.iter().filter_map(|h| light_core::neptune_wallet::twenty_first::prelude::Digest::try_from_hex(h).ok()).collect();
                wallet.plan_coins(&inputs, amount, fee)?.context("the lock's coins are spent")?
            }
            // Never the coins of a lock that may still land.
            None => super::plan_around(&wallet, node, self.unlanded_lock_inputs(network_id, &wallet), amount, fee, now_ms)?,
        };
        let inputs: Vec<String> = plan.coins.iter().map(|&i| wallet.state().coins[i].index_set_hash.to_hex()).collect();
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
        let (refund_index, refund_after_ms) = match &earlier {
            Some(lock) => (lock.refund_index, lock.note.refund_after_ms),
            None => (self.take_index(network_id, &mut book)?, refund_after_ms),
        };
        let hash_lock = light_core::swap::hash_lock(&secret);
        book.prepared.retain(|p| p.id != id);
        let record_key = wallet.record_key();
        let records = |note: &HtlcNote| lock_records(&record_key, &hex(&secret), note, refund_index, note_key);
        let again = earlier.as_ref().map(|l| &l.note);
        let (details, note) =
            wallet.build_htlc_lock(&plan, hash_lock, refund_after_ms, claim_lock, refund_index, basis, now_ms, again, claim_to, records)?;
        // Searched for from a little below the tip: a block replaced after sending may put
        // the lock lower.
        let from_height = earlier.as_ref().map_or(tip.saturating_sub(intents_protocol::NPT_SEARCH_BACK), |l| l.sent_at_height);
        // Kept, secret and coins, before anything is sent: a lock whose secret was lost could
        // only be refunded, and its coins are held from any other transaction.
        book.locks.retain(|l| l.id != id);
        book.locks.push(Lock { id: id.to_string(), secret: hex(&secret), note: note.clone(), refund_index, sent_at_height: from_height, located: None, inputs, cancel_sent_ms: None, job: None, sent: false, never_sent: false });
        self.save_book(network_id, &book)?;
        wallet.record_pending(&plan, now_ms);
        let pending = wallet.pending_for(&plan, now_ms);
        let reply = json!({ "swap_id": id, "hash_lock": hex(&hash_lock), "note": note, "from_height": from_height });
        match proving {
            Proving::Wait => {
                // The change index moved on: kept before the lock leaves, so a lost answer
                // never makes the next transaction announce under the same key.
                self.save_state(network_id, &wallet)?;
                let sent = prove_and_submit(&details, node);
                let mut book = self.book(network_id)?;
                if let Some(lock) = book.locks.iter_mut().find(|l| l.id == id) {
                    lock.sent = sent.is_ok();
                    lock.never_sent = sent.as_ref().is_err_and(|e| e.is::<super::Unsent>());
                }
                self.save_book(network_id, &book)?;
                if sent.as_ref().is_err_and(|e| e.is::<super::Unsent>()) {
                    self.forget_pending(network_id, network, &pending)?;
                }
                sent?;
                Ok(reply)
            }
            Proving::Background => {
                let mut jobs = self.jobs.lock().map_err(|_| anyhow::anyhow!("jobs lock"))?;
                ensure!(!Self::proving(&jobs, network_id), "a transaction is still being proven; wait for it first");
                self.save_state(network_id, &wallet)?;
                let job = Self::spawn_job(&mut jobs, network_id, details.primitive_witness(), network, node, Some(pending), reply.clone(), now_ms);
                let mut book = self.book(network_id)?;
                if let Some(lock) = book.locks.iter_mut().find(|l| l.id == id) {
                    lock.job = Some(job.clone());
                }
                self.save_book(network_id, &book)?;
                let mut reply = reply;
                reply["job"] = json!(job);
                Ok(reply)
            }
        }
    }

    /// The lock sent by job `job`, if any, is known never to have reached the node.
    pub(crate) fn lock_never_sent(&self, network_id: &str, job: &str) -> Result<()> {
        let Ok(Some(mut book)) = self.book_if_any(network_id) else { return Ok(()) };
        if let Some(lock) = book.locks.iter_mut().find(|l| l.job.as_deref() == Some(job)) {
            lock.never_sent = true;
            self.save_book(network_id, &book)?;
        }
        Ok(())
    }

    /// The coins of this wallet's locks that may still land: every input of the lock still
    /// unspent here (once one is spent, by the lock or by a spend back, that lock never can).
    pub(crate) fn unlanded_lock_inputs(&self, network_id: &str, wallet: &LightWallet) -> Vec<light_core::neptune_wallet::twenty_first::prelude::Digest> {
        let Ok(book) = self.book(network_id) else { return vec![] };
        let unspent: std::collections::HashSet<String> = wallet.state().coins.iter().filter(|c| c.spent_height.is_none()).map(|c| c.index_set_hash.to_hex()).collect();
        book.locks
            .iter()
            .filter(|l| l.located.is_none() && !l.never_sent && !l.inputs.is_empty() && l.inputs.iter().all(|h| unspent.contains(h)))
            .flat_map(|l| l.inputs.iter())
            .filter_map(|h| light_core::neptune_wallet::twenty_first::prelude::Digest::try_from_hex(h).ok())
            .collect()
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
        let tip = view::tip_now(node)?;
        let located = match (swap_id, note) {
            (Some(id), _) if !self.book(network_id)?.locks.iter().any(|l| l.id == id) => {
                return Ok(json!({ "found": false, "locked": false, "tip": tip.height }))
            }
            (Some(id), _) => self.locate_own(network_id, id, &tip, node)?,
            (None, Some(note)) => {
                note.check()?;
                find(&note, from_height, &tip, node)?
            }
            (None, None) => bail!("name a swap_id or give a note"),
        };
        Ok(match located {
            Some(at) => json!({ "found": true, "height": at.height, "aocl_index": at.aocl_index, "depth": tip.height.saturating_sub(at.height) + 1, "tip": tip.height }),
            None => json!({ "found": false, "tip": tip.height }),
        })
    }

    /// Where this wallet's own lock is under `tip`. A place found before is only where the
    /// search starts: a block replaced since may have moved the lock (or dropped it), so the
    /// place is read again on the tip's chain every time.
    fn locate_own(&self, network_id: &str, swap_id: &str, tip: &Tip, node: &dyn Node) -> Result<Option<Located>> {
        let (note, sent_at, known) = {
            let book = self.book(network_id)?;
            let lock = book.locks.iter().find(|l| l.id == swap_id).context("no such swap")?;
            (lock.note.clone(), lock.sent_at_height, lock.located)
        };
        // The searches first; then the swap file is read, changed and written in one step,
        // so no copy read before a node call is ever written back.
        let mut located = match known {
            Some(at) => find(&note, at.height, tip, node)?.filter(|found| *found == at),
            None => None,
        };
        if located.is_none() {
            located = find(&note, sent_at, tip, node)?;
        }
        if located != known {
            let mut book = self.book(network_id)?;
            if let Some(lock) = book.locks.iter_mut().find(|l| l.id == swap_id) {
                lock.located = located;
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
        ensure!(claim_index < SWAP_INDEX_MAX, "a swap key index is below 2^31");
        let preimage: [u8; 32] = hex_bytes(preimage)?.try_into().map_err(|_| anyhow::anyhow!("the secret is 32 bytes"))?;
        // From the seed alone when the state does not read (never saved then).
        let (mut wallet, saveable) = self.spend_wallet(network_id, network)?;
        note.check()?;
        let tip = view::tip_now(node)?;
        let at = find(&note, from_height, &tip, node)?.context("the lock is not on chain (yet)")?;
        let reply = json!({ "claimed": note.amount, "fee": fee.trim(), "lock_height": at.height });
        self.spend(network_id, &mut wallet, saveable, &note, at, &tip, HtlcSpend::Claim { preimage, claim_index }, fee, now_ms, node, proving, reply)
    }

    /// Takes a lock this wallet gave back, from its refund time on.
    #[allow(clippy::too_many_arguments)]
    pub fn htlc_refund(&self, network_id: &str, network: Network, swap_id: &str, fee: &str, now_ms: u64, node: &dyn Node, proving: Proving) -> Result<Value> {
        let (mut wallet, saveable) = self.spend_wallet(network_id, network)?;
        let tip = view::tip_now(node)?;
        let at = self.locate_own(network_id, swap_id, &tip, node)?.context("the lock is not on chain (yet)")?;
        let book = self.book(network_id)?;
        let lock = book.locks.iter().find(|l| l.id == swap_id).context("no such swap")?;
        let reply = json!({ "refunded": lock.note.amount, "fee": fee.trim(), "lock_height": at.height });
        self.spend(network_id, &mut wallet, saveable, &lock.note, at, &tip, HtlcSpend::Refund { refund_index: lock.refund_index }, fee, now_ms, node, proving, reply)
    }

    #[allow(clippy::too_many_arguments)]
    fn spend(
        &self,
        network_id: &str,
        wallet: &mut LightWallet,
        saveable: bool,
        note: &HtlcNote,
        at: Located,
        tip: &Tip,
        spend: HtlcSpend,
        fee: &str,
        now_ms: u64,
        node: &dyn Node,
        proving: Proving,
        reply: Value,
    ) -> Result<Value> {
        within_max_fee(fee)?;
        let snapshot = rpc::parse_membership_snapshot(
            &node.call(rpc::restore_membership_proof_request(vec![LightWallet::htlc_index_set(note, at)]))?,
        )?;
        // Built on the chain the lock was found on, and nothing else.
        ensure!(snapshot.synced_hash == tip.hash, "the node's chain moved while the spend was built; nothing was sent, try again");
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
        let key = note.addition_record().canonical_commitment.to_hex();
        book.spends_by_lock.entry(key.clone()).or_default().extend(&witness.kernel.outputs);
        book.spends_order.retain(|k| *k != key);
        book.spends_order.push(key);
        // The oldest dropped first: entries from before the order was kept, then by age.
        while book.spends_by_lock.len() > SPENDS_KEPT {
            let order = &book.spends_order;
            let oldest = book.spends_by_lock.keys().find(|k| !order.contains(k)).cloned().or_else(|| order.first().cloned());
            let Some(oldest) = oldest else { break };
            book.spends_by_lock.remove(&oldest);
            book.spends_order.retain(|k| *k != oldest);
        }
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

    /// For a lock of this wallet's that has not shown up well past its refund time: makes
    /// sure it never can. The lock is looked for first (found: refund it, `lock_found`). Else
    /// an input it spends that is spent by a block holding no output of the lock is the
    /// answer (`input_spent`, with its depth: the lock can no longer land). Else one input is
    /// spent back to this wallet, whole, sent again every ten minutes (`sent`).
    #[allow(clippy::too_many_arguments)]
    pub fn htlc_cancel(&self, network_id: &str, network: Network, swap_id: &str, fee: &str, now_ms: u64, node: &dyn Node, proving: Proving) -> Result<Value> {
        within_max_fee(fee)?;
        let tip = view::tip_now(node)?;
        if self.locate_own(network_id, swap_id, &tip, node)?.is_some() {
            return Ok(json!({ "lock_found": true }));
        }
        let lock = self.book(network_id)?.locks.into_iter().find(|l| l.id == swap_id).context("no such swap")?;
        ensure!(!lock.inputs.is_empty(), "this lock was made before its inputs were kept: it can only be refunded");
        let mut wallet = self.load(network_id, network)?.context("no wallet")?;
        self.catch_up(network_id, &mut wallet, node)?;
        self.save_state(network_id, &wallet)?;
        for coin in wallet.state().coins.iter().filter(|c| lock.inputs.contains(&c.index_set_hash.to_hex())) {
            let Some(height) = coin.spent_height else { continue };
            let block = super::blocks(node, height, height)?;
            if locate(&lock.note, &block).is_some() {
                // Spent by the lock itself: the lock is on chain after all.
                return Ok(json!({ "lock_found": true }));
            }
            return Ok(json!({ "input_spent": true, "height": height, "depth": tip.height.saturating_sub(height) + 1 }));
        }
        // Spent back only once the node's chain is well past the lock's refund time: before,
        // the lock may still land, and a spend back would stop a swap under way.
        ensure!(
            tip.timestamp_ms >= lock.note.refund_after_ms.saturating_add(intents_protocol::NPT_NEVER_LANDED_MS),
            "a lock is given up only well past its refund time"
        );
        if lock.cancel_sent_ms.is_some_and(|at| now_ms < at + CANCEL_RESEND_MS) {
            return Ok(json!({ "sent": true, "waiting": true }));
        }
        let first = light_core::neptune_wallet::twenty_first::prelude::Digest::try_from_hex(&lock.inputs[0])?;
        let plan = wallet.plan_coin(first, fee)?;
        let basis = match wallet.own_basis(&plan) {
            Some(own) => own,
            None => wallet.node_basis(&plan, rpc::parse_membership_snapshot(&node.call(rpc::restore_membership_proof_request(plan.index_sets.clone()))?)?)?,
        };
        let to = wallet.receiving_address()?;
        let (details, _) = wallet.build_payment(&to, &plan, basis, now_ms)?;
        wallet.record_pending(&plan, now_ms);
        let pending = wallet.pending_for(&plan, now_ms);
        self.save_state(network_id, &wallet)?;
        let mut book = self.book(network_id)?;
        if let Some(l) = book.locks.iter_mut().find(|l| l.id == swap_id) {
            l.cancel_sent_ms = Some(now_ms);
        }
        self.save_book(network_id, &book)?;
        let reply = json!({ "sent": true });
        match proving {
            Proving::Wait => {
                let sent = prove_and_submit(&details, node);
                if sent.as_ref().is_err_and(|e| e.is::<super::Unsent>()) {
                    self.forget_pending(network_id, network, &pending)?;
                }
                sent?;
                Ok(reply)
            }
            Proving::Background => {
                let mut jobs = self.jobs.lock().map_err(|_| anyhow::anyhow!("jobs lock"))?;
                ensure!(!Self::proving(&jobs, network_id), "a transaction is still being proven; wait for it first");
                let job = Self::spawn_job(&mut jobs, network_id, details.primitive_witness(), network, node, Some(pending), reply.clone(), now_ms);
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
        // One walk to the tip: the lock, then its spend in the blocks from the lock's on.
        let tip = view::tip_now(node)?;
        let mut at = None;
        // This lock's own spends; the shared list only for spends made before they were kept
        // per lock.
        let ours = book.spends_by_lock.get(&note.addition_record().canonical_commitment.to_hex()).unwrap_or(&book.spends);
        let spent = view::walk(node, from, &tip, |batch| {
            at = at.or_else(|| locate(&note, batch));
            spent_in(&note, at?, batch, ours)
        })?;
        let Some(at) = at else {
            // The tip's time: "not found" means something only once the node's chain reaches
            // well past the lock's refund time (a node behind or syncing knows too little).
            return Ok(json!({ "found": false, "spent": false, "tip": tip.height, "tip_at_ms": tip.timestamp_ms }));
        };
        Ok(match spent {
            // Only the receiver claims and only the giver refunds: a spend of ours is the
            // refund of our own lock, or the claim of a counterparty's.
            Some((height, ours)) => {
                let by_claim = ours != swap_id.is_some();
                json!({ "found": true, "spent": true, "height": height, "depth": tip.height.saturating_sub(height) + 1, "by_claim": by_claim, "tip": tip.height })
            }
            None => json!({ "found": true, "spent": false, "height": at.height, "tip": tip.height }),
        })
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
        ensure!(claim_index < SWAP_INDEX_MAX, "a swap key index is below 2^31");
        let wallet = self.load(network_id, network)?.context("no wallet")?;
        note.check()?;
        ensure!(note.hash_lock.eq_ignore_ascii_case(hash_lock.trim()), "the lock is under another secret");
        ensure!(note.claim_lock.eq_ignore_ascii_case(&wallet.swap_lock(claim_index).to_hex()), "the lock is not claimable by this wallet");
        // Exactly the claim-to terms handed out with this key (none, if none were): any other
        // variant would let whoever holds the secret claim the lock elsewhere.
        let terms = self.book_if_any(network_id)?.and_then(|b| b.claim_to.get(&claim_index).cloned());
        ensure!(note.claim_to == terms, "the lock's claim-to terms are not the ones this wallet gave");
        let amount: i128 = amount_nau.trim().parse().context("the amount is not a whole number of nau")?;
        ensure!(note.utxo.get_native_currency_amount().to_nau() == amount, "the lock holds another amount than agreed");
        ensure!(note.refund_after_ms >= least_refund_after_ms, "the lock refunds too early");
        let tip = view::tip_now(node)?;
        Ok(match find(&note, from_height, &tip, node)? {
            Some(at) => {
                // The lock must carry this note sealed to this wallet: then its seed alone can
                // still claim it.
                let opens = |key: &[u8; 32], index: Option<u64>| {
                    super::blocks(node, at.height, at.height).ok().into_iter().flatten().flat_map(|b| block_records(&b)).any(|bytes| {
                        lock_note::open_sealed(key, &bytes)
                            .and_then(|plain| serde_json::from_slice::<TheirRecord>(&plain).ok())
                            .is_some_and(|r| r.note == note && (index.is_none() || r.claim_index == index))
                    })
                };
                ensure!(
                    opens(&wallet.note_key_secret(claim_index), None) || opens(&wallet.note_key_secret(ONE_NOTE_KEY), Some(claim_index)),
                    "the lock does not carry its note for this wallet"
                );
                let depth = tip.height.saturating_sub(at.height) + 1;
                // Deep enough also means spendable: its membership proof must verify (a party
                // that composes a block can set a lock's filter indices and freeze it). A proof
                // that cannot be had counts as "not yet", never as a verdict.
                let member = depth >= min_depth
                    && node
                        .call(rpc::restore_membership_proof_request(vec![LightWallet::htlc_index_set(&note, at)]))
                        .ok()
                        .and_then(|reply| rpc::parse_membership_snapshot(&reply).ok())
                        .is_some_and(|snapshot| LightWallet::htlc_member(&note, at, &snapshot));
                json!({ "found": true, "depth": depth, "deep_enough": member, "spendable": member, "height": at.height, "refund_after_ms": note.refund_after_ms, "tip": tip.height })
            }
            None => json!({ "found": false, "deep_enough": false, "refund_after_ms": note.refund_after_ms, "tip": tip.height }),
        })
    }
}

impl Wallets {
    /// Finds this wallet's swap locks on chain from its seed alone: its own locks (sealed to
    /// its record key) and counterparties' locks for it (sealed to its note keys). Scans from
    /// the wallet's first block to the node's tip; a scan that runs out of time keeps where it
    /// came and goes on at the next call. Only at the tip is the swap file written: what was
    /// found is added, nothing dropped, and a swap file that does not read is moved aside.
    /// The reply names locks and indices, never a secret.
    pub fn htlc_restore(&self, network_id: &str, network: Network, search_keys: Option<u64>, node: &dyn Node) -> Result<Value> {
        let wallet = self.load(network_id, network)?.context("no wallet")?;
        let dir = self.dir(network_id)?;
        let book = match self.book_if_any(network_id) {
            Ok(book) => book,
            Err(_) => {
                let aside = format!("swaps.json.unreadable-{}", super::now_ms());
                fs::rename(dir.join("swaps.json"), dir.join(&aside))?;
                return Ok(json!({ "done": false, "moved_aside": aside, "message": "the swap file did not read; it was moved aside, ask again" }));
            }
        };
        let next_index = book.as_ref().map_or(0, |b| b.next_index);
        let first = wallet.state().first_height.unwrap_or(1).max(1);
        let mut progress: RestoreProgress = match fs::read(dir.join("restore.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => RestoreProgress::default(),
        };
        if progress.next == 0 {
            progress.next = first;
        }
        // `search_keys: 0`: the one note key only (a solver's), and no search further.
        let one_key_only = search_keys == Some(0);
        if progress.searched == 0 && !one_key_only {
            progress.searched = search_keys.unwrap_or(NOTE_KEYS_SEARCHED).max(next_index.saturating_add(NOTE_KEYS_SEARCHED)).min(NOTE_KEYS_MAX);
        }
        let searched = progress.searched;
        let mut keys: Vec<([u8; 32], Option<u64>)> = vec![(wallet.note_key_secret(ONE_NOTE_KEY), None)];
        keys.extend((0..searched).map(|i| (wallet.note_key_secret(i), Some(i))));
        let record_key = wallet.record_key();
        // A record sealed to a note key names a claim key of this wallet's, or it is no lock
        // for this wallet (anyone can seal to the one key a solver publishes).
        let ours = |note: &HtlcNote, claim_index: u64| claim_index < SWAP_INDEX_MAX && note.claim_lock.eq_ignore_ascii_case(&wallet.swap_lock(claim_index).to_hex());
        let tip = view::tip_now(node)?;
        let last = progress.last.as_deref().map(light_core::neptune_wallet::twenty_first::prelude::Digest::try_from_hex).transpose()?;
        let mut found_locks = vec![];
        let mut found_received = vec![];
        let visit = |batch: &[light_core::neptune_rpc_api::model::wallet::block::RpcWalletBlock]| {
            for block in batch {
                let height = view::height_of(block);
                for bytes in block_records(block) {
                    if let Some(own) = lock_note::open_own(&record_key, &bytes).and_then(|p| serde_json::from_slice::<OwnRecord>(&p).ok()).filter(|own| own.refund_index < SWAP_INDEX_MAX) {
                        let id = own.note.hash_lock.get(..16).unwrap_or_default().to_string();
                        found_locks.push(Lock { id, secret: own.secret, note: own.note, refund_index: own.refund_index, sent_at_height: height.saturating_sub(intents_protocol::NPT_SEARCH_BACK), located: None, inputs: vec![], cancel_sent_ms: None, job: None, sent: true, never_sent: false });
                        continue;
                    }
                    for (key, index) in &keys {
                        if let Some(theirs) = lock_note::open_sealed(key, &bytes).and_then(|p| serde_json::from_slice::<TheirRecord>(&p).ok()) {
                            if let Some(claim_index) = index.or(theirs.claim_index).filter(|&i| ours(&theirs.note, i)) {
                                found_received.push(Received { note: theirs.note, claim_index, height });
                            }
                            break;
                        }
                    }
                }
            }
        };
        let walked = match view::walk_on(node, progress.next, last, &tip, std::time::Duration::from_secs(100), visit) {
            Ok(walked) => walked,
            // A block replaced since the last call: start over.
            Err(e) if format!("{e}").contains("does not link") || format!("{e}").contains("do not end") => {
                let _ = fs::remove_file(dir.join("restore.json"));
                bail!("the chain changed under the restore; ask again ({e})");
            }
            Err(e) => return Err(e),
        };
        progress.locks.extend(found_locks);
        progress.received.extend(found_received);
        progress.next = walked.next;
        progress.last = walked.last.map(|d| d.to_hex());
        // A swap key found near the top of the keys tried: later ones may be in use too, so
        // the search starts over with keys well past it.
        let top = progress.locks.iter().map(|l| l.refund_index).chain(progress.received.iter().map(|r| r.claim_index)).max();
        if walked.done && !one_key_only && searched < NOTE_KEYS_MAX && top.is_some_and(|top| top + NOTE_KEYS_SEARCHED / 2 >= searched) {
            let more = (top.unwrap_or(0) + NOTE_KEYS_SEARCHED).min(NOTE_KEYS_MAX);
            progress = RestoreProgress { next: first, searched: more, ..Default::default() };
            super::write_flushed(&dir, "restore.json", &serde_json::to_vec(&progress)?)?;
            return Ok(json!({ "done": false, "at": first, "tip": tip.height, "note_keys": more }));
        }
        if !walked.done {
            super::write_flushed(&dir, "restore.json", &serde_json::to_vec(&progress)?)?;
            return Ok(json!({ "done": false, "at": walked.next, "tip": tip.height }));
        }

        let mut book = book.unwrap_or_default();
        let (mut own, mut received) = (vec![], vec![]);
        for lock in progress.locks {
            book.next_index = book.next_index.max(lock.refund_index + 1);
            own.push(json!({ "swap_id": lock.id, "amount": lock.note.amount, "refund_after_ms": lock.note.refund_after_ms, "hash_lock": lock.note.hash_lock, "from_height": lock.sent_at_height }));
            if !book.locks.iter().any(|l| l.id == lock.id) {
                book.locks.push(lock);
            }
        }
        for r in progress.received {
            book.next_index = book.next_index.max(r.claim_index + 1);
            received.push(json!({ "note": r.note, "claim_index": r.claim_index, "from_height": r.height.saturating_sub(intents_protocol::NPT_SEARCH_BACK) }));
            if !book.received.iter().any(|k| k.note == r.note) {
                book.received.push(r);
            }
        }
        // A lock for this wallet with claim-to terms whose key the wallet did not scan: a claim
        // to it may lie in blocks the wallet has passed.
        let unscanned = book.received.iter().filter(|r| r.note.claim_to.as_ref().is_some_and(|t| !wallet.state().claim_to_keys.contains(&t.key_index)));
        let rescan_from = unscanned.map(|r| r.height).min();
        self.save_book(network_id, &book)?;
        if let Some(from) = rescan_from {
            self.scan_again(network_id, network, from, node)?;
        }
        let _ = fs::remove_file(dir.join("restore.json"));
        Ok(json!({ "done": true, "tip": tip.height, "from_height": first, "own": own, "received": received, "note_keys_searched": searched }))
    }

    /// Scans the blocks from `from` to the wallet's sync point again with every key the wallet
    /// now scans (the claim-to keys of the swap file among them), out of order: coins found are
    /// adopted, and spends marked. Blocks the wallet has not reached are left to its sync, and
    /// blocks no longer on the wallet's chain to its step back.
    fn scan_again(&self, network_id: &str, network: Network, from: u64, node: &dyn Node) -> Result<()> {
        let mut wallet = self.load(network_id, network)?.context("no wallet")?;
        let Some(sync) = wallet.state().sync.filter(|s| s.height >= from) else { return Ok(()) };
        let mut batches = vec![];
        let mut at = from;
        while at <= sync.height {
            let to = sync.height.min(at + rpc::MAX_BLOCKS_PER_CALL - 1);
            batches.push(super::blocks(node, at, to)?);
            at = to + 1;
        }
        if batches.last().and_then(|b| b.last()).map(|b| b.hash()) != Some(sync.hash) {
            return Ok(());
        }
        wallet.apply_unordered_blocks(batches.into_iter().flatten().collect())?;
        self.save_state(network_id, &wallet)
    }
}

/// A claim, refund or spend back pays at most the protocol's highest fee.
fn within_max_fee(fee: &str) -> Result<()> {
    ensure!(
        light_core::send::parse_amount(fee)? <= light_core::send::parse_amount(intents_protocol::NPT_MAX_FEE)?,
        "the fee is above {} NPT",
        intents_protocol::NPT_MAX_FEE
    );
    Ok(())
}

/// The records a lock's transaction carries: the giver's own (under its record key), and the
/// note sealed to the receiver's note key when one was named.
pub(crate) fn lock_records(
    record_key: &[u8; 32],
    secret: &str,
    note: &HtlcNote,
    refund_index: u64,
    note_key: Option<([u8; 32], Option<u64>)>,
) -> Result<Vec<light_core::neptune_consensus::transaction::announcement::Announcement>> {
    let own = OwnRecord { secret: secret.to_string(), note: note.clone(), refund_index };
    let mut records = vec![record_announcement(&lock_note::seal_own(record_key, &serde_json::to_vec(&own)?))];
    if let Some((key, claim_index)) = note_key {
        let theirs = TheirRecord { note: note.clone(), claim_index };
        let sealed = lock_note::seal_to(&key, &serde_json::to_vec(&theirs)?).context("the note key is not a usable key")?;
        records.push(record_announcement(&sealed));
    }
    Ok(records)
}

/// The note's coin in blocks `from..=tip`, on the tip's chain.
fn find(note: &HtlcNote, from: u64, tip: &Tip, node: &dyn Node) -> Result<Option<Located>> {
    view::walk(node, from, tip, |batch| locate(note, batch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::test_chain::{ChainNode, NETWORK, PHRASE};
    use light_core::neptune_consensus::transaction::utxo::Utxo;
    use light_core::neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount;

    const NET: &str = "neptune-regtest";

    fn root(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("swaps-{name}-{}-{}", std::process::id(), rand::random::<u32>()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A lock of 5 NPT as `giver` would make it, claimable by `claim_lock`.
    fn note(giver: &LightWallet, claim_lock: &str, hash_lock: &[u8; 32]) -> HtlcNote {
        let mut note = HtlcNote {
            hash_lock: hex(hash_lock),
            refund_after_ms: 1_900_000_000_000,
            claim_lock: claim_lock.to_string(),
            refund_lock: giver.swap_lock(0).to_hex(),
            amount: "5".into(),
            utxo: Utxo::new_native_currency(Default::default(), NativeCurrencyAmount::coins(5)),
            sender_randomness: rand::random(),
            receiver_preimage: rand::random(),

            claim_to: None,
        };
        note.utxo = Utxo::new_native_currency(note.htlc().unwrap().program().hash(), NativeCurrencyAmount::coins(5));
        note
    }

    #[test]
    fn a_seed_alone_finds_its_swap_locks_and_the_receiver_checks_its_sealed_note() {
        let node = ChainNode::new();
        node.mine(2);
        let (giver_root, receiver_root) = (root("giver"), root("receiver"));
        let giver = Wallets::new(Some(giver_root.clone()));
        let receiver = Wallets::new(Some(receiver_root.clone()));
        let other_phrase = light_core::new_phrase().join(" ");
        giver.import(NET, NETWORK, PHRASE, 0, &node).unwrap();
        receiver.import(NET, NETWORK, &other_phrase, 0, &node).unwrap();

        // An imported seed has no swap file: never read as "no swaps".
        let err = receiver.htlc_claim_lock(NET, NETWORK, false, false).unwrap_err();
        assert!(err.downcast_ref::<NoSwapFile>().is_some(), "{err:#}");
        let empty = receiver.htlc_restore(NET, NETWORK, None, &node).unwrap();
        assert_eq!((empty["done"].as_bool(), empty["own"].as_array().map(Vec::len)), (Some(true), Some(0)), "{empty}");
        let app_key = receiver.htlc_claim_lock(NET, NETWORK, false, false).unwrap();
        let solver_key = receiver.htlc_claim_lock(NET, NETWORK, true, false).unwrap();
        assert_ne!(app_key["note_key"], solver_key["note_key"]);

        // Two locks land: one sealed to the app key (index 0), one to the one key with index 1.
        let giver_wallet = LightWallet::from_phrase(PHRASE, NETWORK).unwrap();
        let key = |k: &Value| -> [u8; 32] { hex_bytes(k["note_key"].as_str().unwrap()).unwrap().try_into().unwrap() };
        let (secret, hash_lock) = new_secret();
        let first = note(&giver_wallet, app_key["claim_lock"].as_str().unwrap(), &hash_lock);
        let records = lock_records(&giver_wallet.record_key(), &hex(&secret), &first, 0, Some((key(&app_key), None))).unwrap();
        node.block_with(vec![first.addition_record()], records);
        let second = note(&giver_wallet, solver_key["claim_lock"].as_str().unwrap(), &new_secret().1);
        let records = lock_records(&giver_wallet.record_key(), &hex(&secret), &second, 1, Some((key(&solver_key), Some(1)))).unwrap();
        node.block_with(vec![second.addition_record()], records);
        // A lock without the receiver's sealed note.
        let bare = note(&giver_wallet, app_key["claim_lock"].as_str().unwrap(), &new_secret().1);
        node.block_with(vec![bare.addition_record()], lock_records(&giver_wallet.record_key(), &hex(&secret), &bare, 2, None).unwrap());
        // Records anyone can seal to the one key a solver publishes: an index far out of
        // range, and a claim key that is not the receiver's. Neither is a lock for it.
        for (claim_lock, index) in [(solver_key["claim_lock"].as_str().unwrap().to_string(), u64::MAX), (giver_wallet.swap_lock(9).to_hex(), 1)] {
            let forged = note(&giver_wallet, &claim_lock, &new_secret().1);
            node.block_with(vec![forged.addition_record()], lock_records(&giver_wallet.record_key(), &hex(&secret), &forged, 3, Some((key(&solver_key), Some(index)))).unwrap());
        }
        node.mine(2);

        let nau = |n: &HtlcNote| n.utxo.get_native_currency_amount().to_nau().to_string();
        let check = |n: &HtlcNote, index| receiver.htlc_check(NET, NETWORK, n.clone(), 1, &n.hash_lock, index, &nau(n), 0, 1, &node);
        // Found and deep; spendable only on a membership proof, which this test chain cannot
        // serve: a proof that cannot be had is "not yet", never a yes.
        for (n, index) in [(&first, 0), (&second, 1)] {
            let answer = check(n, index).unwrap();
            assert_eq!((answer["found"].as_bool(), answer["deep_enough"].as_bool()), (Some(true), Some(false)), "{answer}");
            assert!(answer["depth"].as_u64().unwrap() >= 1);
        }
        assert!(check(&bare, 0).unwrap_err().to_string().contains("does not carry its note"));

        // The giver's folder is gone: its seed finds its locks and their secrets again.
        let restored = giver.htlc_restore(NET, NETWORK, None, &node).unwrap();
        assert_eq!(restored["own"].as_array().unwrap().len(), 5, "{restored}");
        assert!(!restored.to_string().contains(&hex(&secret)), "no secret in the reply");
        let id = &hex(&hash_lock)[..16];
        assert_eq!(giver.htlc_secret(NET, id).unwrap()["secret"], hex(&secret));
        assert_eq!(giver.htlc_status(NET, Some(id), None, 0, &node).unwrap()["found"], true);
        assert!(giver.book(NET).unwrap().next_index >= 3, "no swap key used again");

        // The receiver's folder is gone: it finds both locks for it, with their claim indices.
        fs::remove_file(receiver_root.join(NET).join("swaps.json")).unwrap();
        let restored = receiver.htlc_restore(NET, NETWORK, None, &node).unwrap();
        let mut indices: Vec<u64> = restored["received"].as_array().unwrap().iter().map(|r| r["claim_index"].as_u64().unwrap()).collect();
        indices.sort();
        assert_eq!(indices, vec![0, 1], "{restored}");
        assert!((2..SWAP_INDEX_MAX).contains(&receiver.book(NET).unwrap().next_index));

        // A swap file that does not read is moved aside, never overwritten.
        fs::write(receiver_root.join(NET).join("swaps.json"), b"{ not json").unwrap();
        let moved = receiver.htlc_restore(NET, NETWORK, None, &node).unwrap();
        let aside = moved["moved_aside"].as_str().unwrap();
        assert_eq!(fs::read(receiver_root.join(NET).join(aside)).unwrap(), b"{ not json");
        assert_eq!(receiver.htlc_restore(NET, NETWORK, None, &node).unwrap()["received"].as_array().unwrap().len(), 2);
        for r in [giver_root, receiver_root] {
            fs::remove_dir_all(r).unwrap();
        }
    }

    /// A user who receives NPT (docs/watchtower.md): its claim key comes with claim-to terms,
    /// kept in the swap file; a lock for that key is taken only with exactly those terms; a
    /// claim to the user, made with no key, pays a coin the user's wallet finds, also after
    /// its swap file is gone and a restore found the lock again.
    #[test]
    fn a_lock_is_taken_only_with_the_users_claim_to_terms_whose_coin_the_wallet_finds() {
        let node = ChainNode::new();
        node.mine(2);
        let receiver_root = root("claim-to");
        let receiver = Wallets::new(Some(receiver_root.clone()));
        let phrase = light_core::new_phrase().join(" ");
        receiver.import(NET, NETWORK, &phrase, 0, &node).unwrap();
        receiver.new_book(NET).unwrap();
        let key = receiver.htlc_claim_lock(NET, NETWORK, false, true).unwrap();
        let terms: ClaimToTerms = serde_json::from_value(key["claim_to"].clone()).unwrap();
        assert_eq!(receiver.htlc_claim_lock(NET, NETWORK, false, false).unwrap()["claim_to"], Value::Null);
        let index = key["index"].as_u64().unwrap();
        let note_key: [u8; 32] = hex_bytes(key["note_key"].as_str().unwrap()).unwrap().try_into().unwrap();

        // Locks for the key: with the user's terms, with none, and with another wallet's.
        let giver = LightWallet::from_phrase(PHRASE, NETWORK).unwrap();
        let mut stranger = LightWallet::from_phrase(&light_core::new_phrase().join(" "), NETWORK).unwrap();
        let (secret, hash_lock) = new_secret();
        let lock = |claim_to: Option<ClaimToTerms>| {
            let mut n = note(&giver, key["claim_lock"].as_str().unwrap(), &hash_lock);
            n.claim_to = claim_to;
            n.utxo = Utxo::new_native_currency(n.htlc().unwrap().program().hash(), NativeCurrencyAmount::coins(5));
            node.block_with(vec![n.addition_record()], lock_records(&giver.record_key(), &hex(&secret), &n, 0, Some((note_key, None))).unwrap());
            n
        };
        let good = lock(Some(terms.clone()));
        let none = lock(None);
        let other = lock(Some(stranger.claim_to_terms().unwrap()));
        node.mine(1);
        let nau = good.utxo.get_native_currency_amount().to_nau().to_string();
        let check = |n: &HtlcNote| receiver.htlc_check(NET, NETWORK, n.clone(), 1, &n.hash_lock, index, &nau, 0, 1, &node);
        assert_eq!(check(&good).unwrap()["found"], true);
        for n in [&none, &other] {
            assert!(check(n).unwrap_err().to_string().contains("claim-to terms"));
        }

        // A claim to the user, made with no key (by a watcher): the user's wallet finds 4.7.
        let mut msa = neptune_mutator_set::mutator_set_accumulator::MutatorSetAccumulator::default();
        let membership = msa.prove(light_core::neptune_consensus::tasm_lib::prelude::Tip5::hash(&good.utxo), good.sender_randomness, good.receiver_preimage);
        msa.add(&good.addition_record());
        let claim = light_core::swap::build_htlc_claim_to(&good, secret, 1, membership, msa, NETWORK, 1_800_000_000_000).unwrap();
        node.block_with(claim.kernel.outputs.clone(), claim.kernel.announcements.clone());
        node.mine(1);
        let balance = |w: &Wallets| {
            while w.sync(NET, NETWORK, &node).unwrap()["synced_height"].as_u64() != Some(node.tip()) {}
            w.balance(NET, NETWORK, u64::MAX).unwrap()["balance"]["total"].clone()
        };
        assert_eq!(balance(&receiver), "4.7");

        // The same seed in a new folder, no swap file: the coin shows once a restore found the
        // lock (its note names the claim-to key).
        let restored_root = root("claim-to-restored");
        let restored = Wallets::new(Some(restored_root.clone()));
        restored.import(NET, NETWORK, &phrase, 0, &node).unwrap();
        assert_eq!(balance(&restored), "0");
        restored.htlc_restore(NET, NETWORK, None, &node).unwrap();
        assert!(restored.claim_to_keys(NET).contains(&terms.key_index));
        assert_eq!(balance(&restored), "4.7");
        // Asked again, nothing is counted twice.
        restored.htlc_restore(NET, NETWORK, None, &node).unwrap();
        assert_eq!(balance(&restored), "4.7");
        for r in [receiver_root, restored_root] {
            fs::remove_dir_all(r).unwrap();
        }
    }

    /// A lock whose proving job was lost in a restart, never marked sent, is not answered as
    /// "existing": it is made again from the very same coins (NS-a908f0-14).
    #[test]
    fn a_lock_whose_job_was_lost_in_a_restart_is_made_again() {
        let node = ChainNode::new();
        // The coin lands past the first 2,048 AOCL leaves: a coin whose filter indices stay below
        // the window size (2^20) has a lowest possible leaf of 0, which the lowered barrier
        // (index 0) would still make lustrate.
        node.mine(2);
        node.block_with((0..2_100).map(|_| AdditionRecord::new(rand::random())).collect(), vec![]);
        node.pay(&[(&crate::wallet::test_chain::first_key(), 3)]);
        node.mine(1);
        node.lift_barrier();
        let dir = root("lost-job");
        let tip = view::tip_now(&node).unwrap();
        let refund_ms = tip.timestamp_ms + 3_600_000;
        let claim_lock = LightWallet::from_phrase(PHRASE, NETWORK).unwrap().swap_lock(9).to_hex();
        let id = {
            let wallets = Wallets::new(Some(dir.clone()));
            wallets.import(NET, NETWORK, PHRASE, 0, &node).unwrap();
            wallets.new_book(NET).unwrap();
            let id = wallets.htlc_prepare(NET, NETWORK, tip.timestamp_ms).unwrap()["swap_id"].as_str().unwrap().to_string();
            let first = wallets.htlc_lock(NET, NETWORK, "1", "0.05", &claim_lock, refund_ms, Some(&id), None, None, tip.timestamp_ms, &node, Proving::Background).unwrap();
            assert!(first["job"].is_string(), "{first}");
            id
            // The provider stops here: its job, mid-proof, is gone with it.
        };
        let wallets = Wallets::new(Some(dir.clone()));
        let again = wallets.htlc_lock(NET, NETWORK, "1", "0.05", &claim_lock, refund_ms, Some(&id), None, None, tip.timestamp_ms, &node, Proving::Wait).unwrap();
        assert_ne!(again["existing"], true, "a lock never sent is made again: {again}");
        let book = wallets.book(NET).unwrap();
        assert_eq!(book.locks.iter().filter(|l| l.id == id).count(), 1, "one lock, the same one");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A swap whose own NPT lock is out and unspent is not marked finished; one whose lock never
    /// went out is (NS-a908f0-18).
    #[test]
    fn a_swap_with_its_lock_out_is_not_marked_finished() {
        let node = ChainNode::new();
        node.mine(2);
        let dir = root("ending");
        let wallets = Wallets::new(Some(dir.clone()));
        wallets.import(NET, NETWORK, PHRASE, 0, &node).unwrap();
        wallets.new_book(NET).unwrap();
        let wallet = LightWallet::from_phrase(PHRASE, NETWORK).unwrap();
        let (secret, hash_lock) = new_secret();
        let out = note(&wallet, &wallet.swap_lock(5).to_hex(), &hash_lock);
        let lock = |never_sent| Lock {
            id: "ab".repeat(8), secret: hex(&secret), note: out.clone(), refund_index: 0, sent_at_height: 2,
            located: None, inputs: vec!["00".repeat(40)], cancel_sent_ms: None, job: None, sent: true, never_sent,
        };
        let record = json!({ "gives_npt": true, "swap_id": "ab".repeat(8), "step": "refunding_npt" });
        let mut book = wallets.book(NET).unwrap();
        book.locks = vec![lock(false)];
        wallets.save_book(NET, &book).unwrap();
        node.block_with(vec![out.addition_record()], vec![]);
        node.mine(3);
        assert!(wallets.ending_settled(NET, NETWORK, &record, &node, &[]).unwrap().is_none(), "its lock is on chain, unspent");
        book.locks = vec![lock(true)];
        wallets.save_book(NET, &book).unwrap();
        assert!(wallets.ending_settled(NET, NETWORK, &record, &node, &[]).unwrap().is_some(), "never sent: nothing at stake");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_lock_on_chain_is_never_cancelled_and_one_without_inputs_only_refunded() {
        let node = ChainNode::new();
        node.mine(2);
        let dir = root("cancel");
        let wallets = Wallets::new(Some(dir.clone()));
        wallets.import(NET, NETWORK, PHRASE, 0, &node).unwrap();
        wallets.new_book(NET).unwrap();
        let wallet = LightWallet::from_phrase(PHRASE, NETWORK).unwrap();
        let (secret, hash_lock) = new_secret();
        let landed = note(&wallet, &wallet.swap_lock(5).to_hex(), &hash_lock);
        let lost = note(&wallet, &wallet.swap_lock(6).to_hex(), &new_secret().1);
        let lock = |note: &HtlcNote, inputs: Vec<String>| Lock {
            id: note.hash_lock[..16].to_string(), secret: hex(&secret), note: note.clone(), refund_index: 0,
            sent_at_height: 2, located: None, inputs, cancel_sent_ms: None, job: None, sent: true, never_sent: false,
        };
        let mut book = wallets.book(NET).unwrap();
        book.locks = vec![lock(&landed, vec!["00".repeat(40)]), lock(&lost, vec![])];
        wallets.save_book(NET, &book).unwrap();
        node.block_with(vec![landed.addition_record()], vec![]);
        node.mine(1);
        let found = wallets.htlc_cancel(NET, NETWORK, &landed.hash_lock[..16], "0.01", 0, &node, Proving::Wait).unwrap();
        assert_eq!(found["lock_found"], true, "{found}");
        let err = wallets.htlc_cancel(NET, NETWORK, &lost.hash_lock[..16], "0.01", 0, &node, Proving::Wait).unwrap_err();
        assert!(err.to_string().contains("can only be refunded"), "{err:#}");
        fs::remove_dir_all(dir).unwrap();
    }
}
