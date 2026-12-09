//! The Neptune wallet the provider holds for one network: seed, scanned coins,
//! balance. The capsule never sees key material except the phrase when it
//! creates or imports a wallet (the user writes it down or types it in).
//!
//! Storage, per network under `NEPTUNE_PROVIDER_DATA/<network id>/`:
//! - `phrase`: the 18 seed words, owner-only (0600). **Plain text: development
//!   only.** Main net needs it sealed (elastOS key provider or a passphrase).
//! - `state.json`: light-core's `WalletState` (coins, sync point). Private, but
//!   it cannot spend. `state.copy.json` is a second copy, read when
//!   `state.json` does not; when neither reads, claims and refunds are built
//!   from the seed and the wallet can be rebuilt from it (`rebuild`).

mod journal;
mod swaps;
pub use swaps::NoSwapFile;
mod view;
mod watch;
pub(crate) use watch::{Base, HttpBase};
#[cfg(test)]
pub(crate) mod test_chain;

pub use swaps::Proving;

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use light_core::history::AddressKind;
use light_core::{rpc, LightWallet, WalletState};
use light_core::neptune_primitives::network::Network;
use serde_json::{json, Value};

/// Blocks fetched per `wallet_getBlocks` call: the node's own cap.
const BATCH: u64 = rpc::MAX_BLOCKS_PER_CALL;
/// Blocks one `wallet_sync` call applies at most, so a call stays short.
pub const SYNC_STEP: u64 = 500;

/// Sends one JSON-RPC body to the node and returns its reply.
pub trait Node {
    fn call(&self, body: String) -> Result<String>;
    /// An owned handle to the same node, for a background job.
    fn handle(&self) -> Box<dyn Node + Send>;
}

/// A payment being proven in the background. Real proving takes about half a
/// minute per input, longer than the Runtime waits for one provider reply.
enum JobState {
    Proving,
    Sent { recorded: bool },
    /// Failed; `unsent`: known never to have reached the node.
    Failed { message: String, unsent: bool },
}

struct Job {
    network_id: String,
    /// When proving began (ms): a job proving far longer than any proof takes is failed.
    started_ms: u64,
    state: std::sync::Arc<std::sync::Mutex<JobState>>,
    /// A payment's pending entry for the history; swap locks, claims and refunds have none.
    pending: Option<light_core::history::PendingSend>,
    reply: Value,
}

pub struct Wallets {
    root: Option<PathBuf>,
    jobs: std::sync::Mutex<std::collections::HashMap<String, Job>>,
    /// When offers were signed (Unix seconds): a page cannot spend the
    /// solver's name on a flood of offers.
    offers_signed: std::sync::Mutex<Vec<u64>>,
    /// The exclusive lock on the data folder, taken at the first operation
    /// that touches the folder and held for the life of the process.
    folder_lock: std::sync::Mutex<Option<fs::File>>,
}

/// The wallet's state file and its second copy.
const STATE: &str = "state.json";
const STATE_COPY: &str = "state.copy.json";

/// Neither the state file nor its copy reads (missing or cut short): the
/// wallet can be rebuilt from its seed, and claims and refunds are built from
/// the seed meanwhile.
#[derive(Debug)]
pub struct StateUnreadable;

impl std::fmt::Display for StateUnreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the wallet's state does not read; rebuild it from the seed")
    }
}

/// Snapshots of the chain-derived state to step back to after a reorg, and
/// how many are kept.
const SNAPSHOTS: &str = "snapshots.json";
const SNAPSHOTS_KEPT: usize = 8;

/// What following the node's chain did before blocks were applied.
enum Followed {
    /// The node's block at the wallet's sync height is the wallet's.
    Same,
    /// The wallet stepped back to a kept snapshot, or rescanned.
    SteppedBack(String),
    /// The node is behind the wallet: nothing changed.
    Behind(String),
}

/// The file whose exclusive lock says which process owns the data folder.
const FOLDER_LOCK: &str = "provider.lock";

/// Offer signatures per hour: five offers republished every ten minutes
/// need 30; withdrawals and new terms fit in the rest.
const OFFER_SIGNS_PER_HOUR: usize = 60;

impl Wallets {
    pub fn new(root: Option<PathBuf>) -> Self {
        Self { root, jobs: Default::default(), offers_signed: Default::default(), folder_lock: Default::default() }
    }

    /// The network's folder, once this process owns the data folder: every
    /// read and write of it comes through here, so two providers on one
    /// folder can never write back each other's stale copies.
    fn dir(&self, network_id: &str) -> Result<PathBuf> {
        let root = self.root.as_ref().context("wallets are not configured (NEPTUNE_PROVIDER_DATA)")?;
        self.own_folder(root)?;
        Ok(root.join(network_id))
    }

    /// Takes the folder's exclusive lock at the first call (a provider that is
    /// asked nothing holds nothing) and keeps it; the system releases it when
    /// the process ends, killed or not. While another process holds it, every
    /// operation fails with an error and reads or writes nothing. On taking it,
    /// temporary files a killed writer left behind are removed.
    fn own_folder(&self, root: &Path) -> Result<()> {
        let mut held = self.folder_lock.lock().map_err(|_| anyhow::anyhow!("the folder lock is poisoned"))?;
        if held.is_some() {
            return Ok(());
        }
        fs::create_dir_all(root)?;
        let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(root.join(FOLDER_LOCK))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                bail!("another provider process is using this data folder; this one reads and writes nothing in it until that process ends")
            }
            Err(fs::TryLockError::Error(e)) => return Err(anyhow::Error::from(e).context("the data folder's lock")),
        }
        for network in fs::read_dir(root)?.flatten().filter(|e| e.path().is_dir()) {
            for entry in fs::read_dir(network.path())?.flatten() {
                if entry.file_name().to_string_lossy().ends_with(".tmp") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        *held = Some(file);
        Ok(())
    }

    fn load(&self, network_id: &str, network: Network) -> Result<Option<LightWallet>> {
        let dir = self.dir(network_id)?;
        let Ok(phrase) = fs::read_to_string(dir.join("phrase")) else {
            return Ok(None);
        };
        let (state, from_copy) = self.read_state(&dir)?;
        if state.network != network {
            bail!("the stored wallet is for another network");
        }
        let mut wallet = LightWallet::resume(phrase.trim(), state)?;
        if from_copy {
            // The copy may be a step behind: no change key or address it does
            // not know as used is handed out again.
            wallet.move_counters_past_coins();
        }
        for key_index in self.claim_to_keys(network_id) {
            wallet.claim_to_key_seen(key_index)?;
        }
        Ok(Some(wallet))
    }

    /// `state.json`, or its copy when it does not read (the flag says so).
    /// When neither reads, the error carries [`StateUnreadable`].
    fn read_state(&self, dir: &Path) -> Result<(WalletState, bool)> {
        let parse = |name: &str| -> Result<WalletState> {
            let bytes = fs::read(dir.join(name)).with_context(|| format!("{name} is missing"))?;
            serde_json::from_slice(&bytes).with_context(|| format!("{name} does not parse"))
        };
        match parse(STATE) {
            Ok(state) => Ok((state, false)),
            Err(first) => match parse(STATE_COPY) {
                Ok(state) => Ok((state, true)),
                Err(second) => Err(anyhow::anyhow!("{first:#}; {second:#}").context(StateUnreadable)),
            },
        }
    }

    /// The state, then the same bytes as its second copy, each whole and on
    /// disk before it takes its name.
    fn save_state(&self, network_id: &str, wallet: &LightWallet) -> Result<()> {
        let dir = self.dir(network_id)?;
        let bytes = serde_json::to_vec(wallet.state())?;
        for name in [STATE, STATE_COPY] {
            write_flushed(&dir, name, &bytes)?;
        }
        self.keep_snapshot(network_id, wallet)
    }

    /// The kept snapshots, oldest first (a file that does not read counts as none).
    fn snapshots(&self, network_id: &str) -> Result<Vec<light_core::ChainSnapshot>> {
        Ok(fs::read(self.dir(network_id)?.join(SNAPSHOTS)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default())
    }

    /// Keeps a snapshot of the chain-derived state when the sync point or the
    /// verified point moved (one per sync point, not per save): the last
    /// `SNAPSHOTS_KEPT`, never rotating out the one of the verified point.
    fn keep_snapshot(&self, network_id: &str, wallet: &LightWallet) -> Result<()> {
        let now = wallet.chain_snapshot();
        if now.sync.is_none() {
            return Ok(());
        }
        let mut kept = self.snapshots(network_id)?;
        match kept.last_mut() {
            Some(last) if last.sync == now.sync && last.verified == now.verified => return Ok(()),
            Some(last) if last.sync == now.sync => *last = now,
            _ => kept.push(now),
        }
        let verified = wallet.state().verified.as_ref().map(|v| (v.height, v.hash));
        while kept.len() > SNAPSHOTS_KEPT {
            let oldest = kept.iter().position(|s| s.sync.map(|p| (p.height, p.hash)) != verified).unwrap_or(0);
            kept.remove(oldest);
        }
        write_flushed(&self.dir(network_id)?, SNAPSHOTS, &serde_json::to_vec(&kept)?)
    }

    /// Before blocks are applied: is the node's block at the wallet's sync
    /// height the wallet's? When another block stands there, step back to the
    /// newest snapshot whose block the node still has, or, with none, rescan
    /// from the block before the lowest height the wallet was started at,
    /// keeping its counters and its verified-work floor. When the node's tip
    /// is below the sync height, step back only from an unverified sync point;
    /// below a verified one the node is behind, and nothing changes. A lower
    /// tip alone never starts a rescan.
    fn follow_node(&self, network_id: &str, wallet: &mut LightWallet, tip: u64, node: &dyn Node) -> Result<Followed> {
        let Some(sync) = wallet.state().sync else { return Ok(Followed::Same) };
        // Genesis is the network's own, and nodes serve no range from it.
        if sync.height == 0 {
            return Ok(Followed::Same);
        }
        if tip < sync.height {
            let verified_here = wallet.state().verified.as_ref().is_some_and(|v| v.height == sync.height && v.hash == sync.hash);
            if verified_here {
                return Ok(Followed::Behind(format!("the node's tip {tip} is below block {} that this wallet verified", sync.height)));
            }
            return Ok(match self.step_back_to_snapshot(network_id, wallet, tip, node)? {
                Some(note) => Followed::SteppedBack(note),
                None => Followed::Behind(format!("the node's tip {tip} is below the wallet's block {}", sync.height)),
            });
        }
        let served = blocks(node, sync.height, sync.height)?;
        let at = served.first().with_context(|| format!("the node did not serve its block {}", sync.height))?;
        if at.hash() == sync.hash {
            return Ok(Followed::Same);
        }
        if let Some(note) = self.step_back_to_snapshot(network_id, wallet, tip, node)? {
            return Ok(Followed::SteppedBack(note));
        }
        let first = wallet.state().first_height.unwrap_or(0);
        let phrase = fs::read_to_string(self.dir(network_id)?.join("phrase")).context("no wallet")?;
        let mut fresh = LightWallet::from_phrase(phrase.trim(), wallet.network())?;
        let from = scan_start(&mut fresh, wallet.network(), first, node)?;
        fresh.keep_counters(wallet.state());
        fresh.keep_chain_floor(wallet.state());
        *wallet = fresh;
        Ok(Followed::SteppedBack(format!("rescanned from block {from}")))
    }

    /// Restores the newest kept snapshot at or below `tip` whose block the
    /// node still has at its height.
    fn step_back_to_snapshot(&self, network_id: &str, wallet: &mut LightWallet, tip: u64, node: &dyn Node) -> Result<Option<String>> {
        let current = wallet.state().sync;
        for snapshot in self.snapshots(network_id)?.iter().rev() {
            let Some(point) = snapshot.sync else { continue };
            if point.height > tip || Some(point) == current {
                continue;
            }
            let still = point.height == 0 || blocks(node, point.height, point.height)?.first().is_some_and(|b| b.hash() == point.hash);
            if still {
                wallet.restore_chain(snapshot);
                return Ok(Some(format!("stepped back to block {}", point.height)));
            }
        }
        Ok(None)
    }

    /// Applies the blocks the wallet has not seen, up to the node's tip, after
    /// following the node's chain, and returns the tip. A coin spent in an
    /// unseen block would make the node refuse a transaction spending it again.
    fn catch_up(&self, network_id: &str, wallet: &mut LightWallet, node: &dyn Node) -> Result<u64> {
        anchor_at_genesis(wallet, wallet.state().network)?;
        let tip = rpc::parse_height(&node.call(rpc::height_request())?)?;
        if let Followed::Behind(note) = self.follow_node(network_id, wallet, tip, node)? {
            bail!("{note}; sync again when the node has caught up");
        }
        if tip.saturating_sub(wallet.state().sync.map_or(0, |s| s.height)) > SYNC_STEP {
            bail!("the wallet is far behind the node; sync it first");
        }
        let mut retried = false;
        let mut from = wallet.state().sync.map_or(0, |s| s.height + 1);
        while from <= tip {
            let to = tip.min(from + BATCH - 1);
            match wallet.apply_blocks(blocks(node, from, to)?) {
                Ok(_) => from = to + 1,
                Err(e) if e.downcast_ref::<light_core::NotOnChain>().is_some() && !retried => {
                    retried = true;
                    match self.follow_node(network_id, wallet, tip, node)? {
                        Followed::SteppedBack(_) => from = wallet.state().sync.map_or(0, |s| s.height + 1),
                        _ => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            }
        }
        // The wallet's own height, never the node's word: a node that states more than it
        // serves is refused.
        let height = wallet.state().sync.map_or(0, |s| s.height);
        ensure!(height >= tip, "the node does not serve the tip it states ({tip}): its blocks stop at {height}");
        Ok(height)
    }

    /// The wallet a claim or a refund is built with. Its keys come from the
    /// seed and the lock's place from the node, so when the state does not
    /// read, the seed is enough. A wallet built so is never saved: it knows no
    /// coins and no sync point, and saving it would hide the rebuild.
    fn spend_wallet(&self, network_id: &str, network: Network) -> Result<(LightWallet, bool)> {
        match self.load(network_id, network) {
            Ok(Some(wallet)) => Ok((wallet, true)),
            Ok(None) => bail!("no wallet"),
            Err(e) if e.downcast_ref::<StateUnreadable>().is_some() => {
                let phrase = fs::read_to_string(self.dir(network_id)?.join("phrase")).context("no wallet")?;
                Ok((LightWallet::from_phrase(phrase.trim(), network)?, false))
            }
            Err(e) => Err(e),
        }
    }

    /// Rebuilds the state of a wallet whose state does not read, from its
    /// seed; the seed, the swap file and the journal stay. The scan starts
    /// after block `from_height - 1`, or at block 1 (from the network's own
    /// genesis block) with no height; sync then scans to the tip, moving the
    /// change index and the addresses handed out past every key it sees. A
    /// state that still reads is never replaced by this.
    pub fn rebuild(&self, network_id: &str, network: Network, from_height: Option<u64>, node: &dyn Node) -> Result<Value> {
        let dir = self.dir(network_id)?;
        let phrase = fs::read_to_string(dir.join("phrase")).context("no wallet to rebuild: import its seed instead")?;
        if self.read_state(&dir).is_ok() {
            bail!("the wallet's state reads; there is nothing to rebuild");
        }
        let mut wallet = LightWallet::from_phrase(phrase.trim(), network)?;
        let start = scan_start(&mut wallet, network, from_height.unwrap_or(0), node)?;
        wallet.set_rescan_counters(true);
        self.save_state(network_id, &wallet)?;
        Ok(json!({ "rebuilt": true, "scan_from": start, "address": wallet.receiving_address()? }))
    }

    fn create_files(&self, network_id: &str, phrase: &str, wallet: &LightWallet) -> Result<()> {
        let dir = self.dir(network_id)?;
        if dir.join("phrase").exists() {
            bail!("a wallet already exists for {network_id}");
        }
        fs::create_dir_all(&dir)?;
        // The wallet's folder and the data root above it: owner only.
        use std::os::unix::fs::PermissionsExt;
        for folder in [dir.as_path(), dir.parent().unwrap_or(&dir)] {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
        }
        write_private(&dir.join("phrase"), phrase.as_bytes())?;
        self.save_state(network_id, wallet)
    }

    pub fn status(&self, network_id: &str, network: Network) -> Result<Value> {
        let loaded = match self.load(network_id, network) {
            // A seed whose state does not read is not "no wallet": the app
            // offers the rebuild, never a new wallet beside the seed.
            Err(e) if e.downcast_ref::<StateUnreadable>().is_some() => {
                return Ok(json!({ "wallet": false, "seed": true, "rebuild": true, "message": format!("{e:#}") }));
            }
            other => other?,
        };
        Ok(match loaded {
            None => json!({ "wallet": false }),
            Some(w) => json!({
                "wallet": true,
                "address": w.receiving_address()?,
                "synced_height": w.state().sync.map(|s| s.height),
                // No swap file: this wallet's swaps are to be restored from the chain.
                "swap_file": self.has_book(network_id),
            }),
        })
    }

    /// A new seed, synced from the node's current tip: it has no history.
    pub fn create(&self, network_id: &str, network: Network, node: &dyn Node) -> Result<Value> {
        let phrase = light_core::new_phrase().join(" ");
        let mut wallet = LightWallet::from_phrase(&phrase, network)?;
        let tip = tip_block(node)?;
        wallet.start_at(&tip)?;
        self.create_files(network_id, &phrase, &wallet)?;
        // A new seed has no swaps anywhere.
        self.new_book(network_id)?;
        Ok(json!({ "phrase": phrase, "address": wallet.receiving_address()? }))
    }

    /// An existing seed. It scans from `from_height` (the block before its
    /// first payment, or 0 or 1 to scan the whole chain from block 1).
    pub fn import(&self, network_id: &str, network: Network, phrase: &str, from_height: u64, node: &dyn Node) -> Result<Value> {
        let phrase = phrase.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut wallet = LightWallet::from_phrase(&phrase, network)?;
        scan_start(&mut wallet, network, from_height, node)?;
        self.create_files(network_id, &phrase, &wallet)?;
        Ok(json!({ "address": wallet.receiving_address()? }))
    }

    pub fn receive(&self, network_id: &str, network: Network) -> Result<Value> {
        let wallet = self.load(network_id, network)?.context("no wallet")?;
        Ok(json!({ "address": wallet.receiving_address()? }))
    }

    /// Applies up to `SYNC_STEP` blocks after the sync point.
    pub fn sync(&self, network_id: &str, network: Network, node: &dyn Node) -> Result<Value> {
        let mut wallet = self.load(network_id, network)?.context("no wallet")?;
        anchor_at_genesis(&mut wallet, network)?;
        let tip = rpc::parse_height(&node.call(rpc::height_request())?)?;
        // Follow the node's chain before anything else is read or applied.
        let mut followed = match self.follow_node(network_id, &mut wallet, tip, node)? {
            Followed::Behind(note) => {
                return Ok(json!({
                    "synced_height": wallet.state().sync.map(|s| s.height), "tip": tip, "received": 0, "spent": 0,
                    "done": false, "verified_height": wallet.state().verified.as_ref().map(|v| v.height),
                    "verifiable": network == Network::Main, "own_proofs": wallet.state().mutator_set.is_some(),
                    "proofs_dropped": null, "node_behind": note,
                }));
            }
            Followed::SteppedBack(note) => Some(note),
            Followed::Same => None,
        };
        // A wallet saved before it kept its own membership proofs: take the
        // mutator set at its sync point, so proofs are kept from here on.
        if let (None, Some(point)) = (wallet.state().mutator_set.as_ref(), wallet.state().sync) {
            if let Some(block) = blocks(node, point.height, point.height)?.into_iter().next() {
                wallet.adopt_mutator_set(&block)?;
            }
        }
        let (mut received, mut spent) = (0, 0);
        let mut proofs_dropped = None;
        let mut retried = false;
        let mut asked;
        loop {
            let start = wallet.state().sync.map_or(0, |s| s.height + 1);
            let end = tip.min(start.saturating_add(SYNC_STEP - 1));
            asked = end;
            let mut from = start;
            let mut mismatch = None;
            while from <= end {
                let to = end.min(from + BATCH - 1);
                match wallet.apply_blocks(blocks(node, from, to)?) {
                    Ok(report) => {
                        received += report.received;
                        spent += report.spent;
                        proofs_dropped = report.proofs_dropped.or(proofs_dropped);
                    }
                    // A parent mismatch while applying: the chain moved under us.
                    Err(e) if e.downcast_ref::<light_core::NotOnChain>().is_some() && !retried => {
                        mismatch = Some(e);
                        break;
                    }
                    Err(e) => return Err(e),
                }
                from = to + 1;
            }
            let Some(e) = mismatch else { break };
            retried = true;
            match self.follow_node(network_id, &mut wallet, tip, node)? {
                Followed::SteppedBack(note) => followed = Some(note),
                // The node still has the wallet's block: what it served is on no chain.
                _ => return Err(e),
            }
        }
        let height = wallet.state().sync.map(|s| s.height);
        // A node whose blocks stop below what it was asked for, within the tip it states:
        // nothing from it is kept.
        if height.unwrap_or(0) < asked {
            bail!("the node does not serve the tip it states ({tip}): its blocks stop at {}; nothing from it is kept", height.unwrap_or(0));
        }
        let done = height.is_some_and(|h| h >= tip);
        if done {
            // A rebuild's scan reached the tip: its counters stand from here on.
            wallet.set_rescan_counters(false);
        }
        // At the tip, check its proof ourselves (main net: the only network with an
        // activation checkpoint compiled in) before anything is kept: a tip that fails
        // leaves the saved state as it was.
        let verifiable = network == Network::Main;
        if done && verifiable {
            verify_at_tip(&mut wallet, node)?;
        }
        self.save_state(network_id, &wallet)?;
        let verified_height = wallet.state().verified.as_ref().map(|v| v.height);
        Ok(json!({
            "synced_height": height, "tip": tip, "received": received, "spent": spent,
            "done": done, "verified_height": verified_height, "verifiable": verifiable,
            "own_proofs": wallet.state().mutator_set.is_some(), "proofs_dropped": proofs_dropped,
            "followed": followed,
        }))
    }

    /// Pays `amount` NPT (plus `fee`) to `to`: the wallet's own membership
    /// proofs (the node's only for coins without one), the transaction built
    /// and proven here, then submitted. The wallet is synced to the tip first.
    pub fn send(&self, network_id: &str, network: Network, to: &str, amount: &str, fee: &str, now_ms: u64, node: &dyn Node) -> Result<Value> {
        let mut wallet = self.load(network_id, network)?.context("no wallet")?;
        self.catch_up(network_id, &mut wallet, node)?;
        let plan = plan_around(&wallet, node, self.unlanded_lock_inputs(network_id, &wallet), amount, fee, now_ms)?;
        let basis = match wallet.own_basis(&plan) {
            Some(own) => own,
            None => wallet.node_basis(
                &plan,
                rpc::parse_membership_snapshot(&node.call(rpc::restore_membership_proof_request(plan.index_sets.clone()))?)?,
            )?,
        };
        let proofs = if basis.own { "own" } else { "node" };
        let mut jobs = self.jobs.lock().map_err(|_| anyhow::anyhow!("jobs lock"))?;
        if Self::proving(&jobs, network_id) {
            bail!("a payment is still being proven; wait for it first");
        }
        let (details, built) = wallet.build_payment(to, &plan, basis, now_ms)?;
        // The change key index moved on: keep it, so no later payment reuses it. Its coins
        // are held from any other transaction while it is proven and until a block spends
        // them (or it is known never to have gone out).
        wallet.record_pending(&plan, now_ms);
        self.save_state(network_id, &wallet)?;

        let reply = json!({ "sent": amount.trim(), "fee": fee.trim(), "inputs": built.inputs, "change": built.change, "proofs": proofs });
        let id = Self::spawn_job(&mut jobs, network_id, details.primitive_witness(), network, node, Some(wallet.pending_for(&plan, now_ms)), reply, now_ms);
        Ok(json!({ "job": id, "state": "proving", "proofs": proofs }))
    }

    /// Proves and submits `witness` on a background thread; `job_status` follows it.
    #[allow(clippy::too_many_arguments)]
    fn spawn_job(
        jobs: &mut std::collections::HashMap<String, Job>,
        network_id: &str,
        witness: light_core::neptune_consensus::transaction::primitive_witness::PrimitiveWitness,
        network: Network,
        node: &dyn Node,
        pending: Option<light_core::history::PendingSend>,
        reply: Value,
        now_ms: u64,
    ) -> String {
        let id = format!("{now_ms:x}-{}", jobs.len());
        let state = std::sync::Arc::new(std::sync::Mutex::new(JobState::Proving));
        let (job_state, job_node) = (state.clone(), node.handle());
        std::thread::spawn(move || {
            // A thread that ends without an answer (a panic) leaves a failed job, never one
            // proving for good.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| submit_witness(witness, network, job_node.as_ref())));
            *job_state.lock().unwrap_or_else(|e| e.into_inner()) = match outcome {
                Ok(Ok(())) => JobState::Sent { recorded: false },
                Ok(Err(e)) => JobState::Failed { unsent: e.is::<Unsent>(), message: format!("{e:#}") },
                Err(_) => JobState::Failed { message: "the proving thread stopped".into(), unsent: false },
            };
        });
        jobs.insert(id.clone(), Job { network_id: network_id.to_string(), started_ms: now_ms, state, pending, reply });
        id
    }

    /// Whether a transaction of this network is still being proven: one at a time, so two
    /// never spend the same coins.
    fn proving(jobs: &std::collections::HashMap<String, Job>, network_id: &str) -> bool {
        Self::expire_jobs(jobs);
        jobs.values().any(|j| j.network_id == network_id && matches!(*j.state.lock().unwrap_or_else(|e| e.into_inner()), JobState::Proving))
    }

    /// A job still proving long past any proof's time is failed: nothing waits on it for good.
    fn expire_jobs(jobs: &std::collections::HashMap<String, Job>) {
        let now = now_ms();
        for job in jobs.values().filter(|j| now > j.started_ms + JOB_LIMIT_MS) {
            let mut state = job.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*state, JobState::Proving) {
                *state = JobState::Failed { message: "proving took far longer than it should; it may still be sent".into(), unsent: false };
            }
        }
    }

    /// Whether job `id` failed (then what it would have sent never went out).
    /// Whether this process knows the job `id` (one from before a restart, or expired, is not).
    pub(crate) fn job_known(&self, id: &str) -> bool {
        self.jobs.lock().is_ok_and(|jobs| jobs.contains_key(id))
    }

    pub(crate) fn job_failed(&self, id: &str) -> bool {
        let Ok(jobs) = self.jobs.lock() else { return false };
        Self::expire_jobs(&jobs);
        jobs.get(id).is_some_and(|j| matches!(*j.state.lock().unwrap_or_else(|e| e.into_inner()), JobState::Failed { .. }))
    }

    /// Where a payment job stands: "proving", "sent" (with what was sent) or
    /// "failed" (with why). A sent payment is recorded as pending the first
    /// time it is seen here.
    pub fn send_status(&self, network_id: &str, network: Network, job: &str) -> Result<Value> {
        let jobs = self.jobs.lock().map_err(|_| anyhow::anyhow!("jobs lock"))?;
        Self::expire_jobs(&jobs);
        let found = jobs.get(job).filter(|j| j.network_id == network_id).context("no such payment")?;
        let mut state = found.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(match &mut *state {
            JobState::Proving => json!({ "state": "proving" }),
            JobState::Failed { message, unsent } => {
                // Known never to have reached the node: its coins are free again.
                if *unsent {
                    if let Some(pending) = &found.pending {
                        self.forget_pending(network_id, network, pending)?;
                    }
                    self.lock_never_sent(network_id, job)?;
                }
                json!({ "state": "failed", "message": message })
            }
            JobState::Sent { recorded } => {
                if !*recorded {
                    if let Some(pending) = &found.pending {
                        let mut wallet = self.load(network_id, network)?.context("no wallet")?;
                        wallet.add_pending(pending.clone());
                        self.save_state(network_id, &wallet)?;
                    }
                    *recorded = true;
                }
                let mut reply = found.reply.clone();
                reply["state"] = json!("sent");
                reply
            }
        })
    }

    /// Forgets a pending payment known never to have reached the node: its coins are free.
    pub(crate) fn forget_pending(&self, network_id: &str, network: Network, pending: &light_core::history::PendingSend) -> Result<()> {
        let mut wallet = self.load(network_id, network)?.context("no wallet")?;
        wallet.drop_pending(pending);
        self.save_state(network_id, &wallet)
    }

    /// The address handed out for each kind.
    pub fn addresses(&self, network_id: &str, network: Network) -> Result<Value> {
        let wallet = self.load(network_id, network)?.context("no wallet")?;
        Ok(json!({
            "generation": wallet.current_address(AddressKind::Generation)?,
            "ec_hybrid": wallet.current_address(AddressKind::EcHybrid)?,
            // Every address handed out, newest first, with what each received.
            "issued": {
                "generation": wallet.issued_addresses(AddressKind::Generation)?,
                "ec_hybrid": wallet.issued_addresses(AddressKind::EcHybrid)?,
            },
        }))
    }

    /// A fresh address of `kind` ("generation" or "ec_hybrid"); earlier ones keep receiving.
    pub fn new_address(&self, network_id: &str, network: Network, kind: &str) -> Result<Value> {
        let kind = AddressKind::parse(kind)?;
        let mut wallet = self.load(network_id, network)?.context("no wallet")?;
        let issued = wallet.new_address(kind)?;
        self.save_state(network_id, &wallet)?;
        Ok(json!({ "kind": kind, "index": issued.index, "address": issued.address }))
    }

    /// This wallet's solver identity: a `did:key` from its seed, the same on
    /// every restore. The key stays here; only signatures leave.
    pub fn solver_identity(&self, network_id: &str, network: Network) -> Result<Value> {
        let wallet = self.load(network_id, network)?.context("no wallet")?;
        let key = ed25519_dalek::SigningKey::from_bytes(&wallet.solver_key_seed());
        Ok(json!({ "did": intents_protocol::DidKey::new(key.verifying_key()).to_string(), "topic": offers_topic(network) }))
    }

    /// Checks `offer` and signs it with the solver key, for publishing on the
    /// public offers topic: the envelope as base64url, as the carrier carries it.
    pub fn offer_sign(&self, network_id: &str, network: Network, offer: &intents_protocol::Offer, now_secs: u64) -> Result<Value> {
        use base64::Engine as _;
        use intents_protocol::Message as _;
        offer.validate(now_secs).map_err(|e| anyhow::anyhow!("not a valid offer: {e}"))?;
        {
            // Kept in the data folder too: a restarted provider keeps counting.
            let mut signed = self.offers_signed.lock().map_err(|_| anyhow::anyhow!("offers lock"))?;
            let dir = self.dir(network_id)?;
            if let Ok(bytes) = fs::read(dir.join("offers_signed.json")) {
                for at in serde_json::from_slice::<Vec<u64>>(&bytes).unwrap_or_default() {
                    if !signed.contains(&at) {
                        signed.push(at);
                    }
                }
            }
            signed.retain(|at| at + 3600 > now_secs);
            if signed.len() >= OFFER_SIGNS_PER_HOUR {
                bail!("too many offers signed in the last hour; wait a little");
            }
            signed.push(now_secs);
            fs::create_dir_all(&dir)?;
            write_flushed(&dir, "offers_signed.json", &serde_json::to_vec(&*signed)?)?;
        }
        let wallet = self.load(network_id, network)?.context("no wallet")?;
        let key = ed25519_dalek::SigningKey::from_bytes(&wallet.solver_key_seed());
        let net = if network == Network::Main { intents_protocol::Net::Main } else { intents_protocol::Net::Test };
        let bytes = intents_protocol::Signed::sign(offer, &key, net)
            .and_then(|s| s.encode())
            .map_err(|e| anyhow::anyhow!("signing failed: {e}"))?;
        Ok(json!({
            "did": intents_protocol::DidKey::new(key.verifying_key()).to_string(),
            "topic": offers_topic(network),
            "message": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes),
        }))
    }

    /// Every payment, newest first, pending ones included.
    pub fn history(&self, network_id: &str, network: Network) -> Result<Value> {
        let wallet = self.load(network_id, network)?.context("no wallet")?;
        Ok(json!({ "items": wallet.history() }))
    }

    pub fn balance(&self, network_id: &str, network: Network, now_ms: u64) -> Result<Value> {
        let wallet = self.load(network_id, network)?.context("no wallet")?;
        Ok(json!({
            "balance": wallet.balance(now_ms),
            "synced_height": wallet.state().sync.map(|s| s.height),
        }))
    }
}


/// Proves the transaction (checking every lock and type script first) and
/// hands it to the node.
fn prove_and_submit(details: &light_core::neptune_wallet::transaction_details::TransactionDetails, node: &dyn Node) -> Result<()> {
    submit_witness(details.primitive_witness(), details.network, node)
}

/// Proves an assembled primitive witness and hands the transaction to the node.
fn submit_witness(
    witness: light_core::neptune_consensus::transaction::primitive_witness::PrimitiveWitness,
    network: Network,
    node: &dyn Node,
) -> Result<()> {
    // The tip picks the consensus rule set the proofs are made for. Everything up to the
    // submit call is known never to have reached the node.
    let unsent = |e: anyhow::Error| e.context(Unsent);
    let height = rpc::parse_height(&node.call(rpc::height_request()).map_err(unsent)?).map_err(unsent)?;
    let transaction = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| unsent(e.into()))?
        .block_on(light_core::send::prove_witness(witness, network, height))
        .map_err(unsent)?;
    let rpc_transaction = light_core::neptune_rpc_api::model::wallet::transaction::RpcTransaction::try_from(transaction)
        .map_err(|e| unsent(anyhow::anyhow!(e)))?;
    // A transport error may come after the node took it; any answer the node gave that is not
    // "accepted" (a refusal comes back as an RPC error) means it is not there.
    let reply = node.call(rpc::submit_transaction_request(rpc_transaction))?;
    if !rpc::parse_submitted(&reply).map_err(unsent)? {
        return Err(anyhow::anyhow!("the node did not accept the transaction").context(Unsent));
    }
    Ok(())
}

/// Marks an error after which the transaction is known not to be at the node.
#[derive(Debug)]
pub(crate) struct Unsent;

impl std::fmt::Display for Unsent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("nothing was sent")
    }
}

/// Starts `wallet` after block `from_height - 1`, or with a height of 0 or 1
/// at the network's genesis block (checked against the node's block 1), and
/// returns the first height it will scan.
fn scan_start(wallet: &mut LightWallet, network: Network, from_height: u64, node: &dyn Node) -> Result<u64> {
    if from_height >= 2 {
        let before = blocks(node, from_height - 1, from_height - 1)?;
        let block = before.first().context("the node has no block before that height")?;
        wallet.start_at(block)?;
        return Ok(from_height);
    }
    let genesis = light_core::neptune_consensus::block::Block::genesis(network);
    if let Some(first) = blocks(node, 1, 1)?.first() {
        let kernel: light_core::neptune_consensus::block::block_kernel::BlockKernel = first.kernel.clone().into();
        anyhow::ensure!(kernel.header.prev_block_digest == genesis.hash(), "the node's block 1 does not follow this network's genesis block");
    }
    anchor_at_genesis(wallet, network)?;
    Ok(1)
}

/// A wallet with no sync point starts at the network's genesis block, taken
/// from the pinned constants: nodes serve no block range that starts at
/// genesis, so a scan "from the beginning" asks from block 1. Also repairs a
/// wallet saved by an import from height 0 before this rule.
fn anchor_at_genesis(wallet: &mut LightWallet, network: Network) -> Result<()> {
    if wallet.state().sync.is_none() {
        let genesis = light_core::neptune_consensus::block::Block::genesis(network);
        wallet.start_at(&light_core::neptune_rpc_api::model::wallet::block::RpcWalletBlock::from(&genesis))?;
    }
    Ok(())
}

/// Plans `amount` + `fee` around the coins in `avoid` (a sent lock's, not yet mined) and the
/// coins that must lustrate under the chain's barrier at the node's tip (this wallet builds no
/// lustration announcement), saying so when that leaves too little.
pub(crate) fn plan_around(wallet: &LightWallet, node: &dyn Node, mut avoid: Vec<light_core::neptune_wallet::twenty_first::prelude::Digest>, amount: &str, fee: &str, now_ms: u64) -> Result<light_core::send::SpendPlan> {
    let barrier = tip_block(node).ok().and_then(|tip| light_core::send::lustration_barrier(&tip, wallet.network()));
    let lustrating = wallet.must_lustrate(barrier);
    avoid.extend(lustrating.iter().copied());
    wallet.plan_spend_avoiding(amount, fee, now_ms, &avoid).map_err(|e| {
        if lustrating.is_empty() {
            e
        } else {
            e.context(format!("{} coin(s) from before the chain's lustration barrier cannot be spent by this wallet yet", lustrating.len()))
        }
    })
}

fn tip_block(node: &dyn Node) -> Result<light_core::neptune_rpc_api::model::wallet::block::RpcWalletBlock> {
    let tip = rpc::parse_height(&node.call(rpc::height_request())?)?;
    blocks(node, tip, tip)?.into_iter().next().context("the node did not return its tip")
}

/// Verifies the block the wallet is synced to (main net), unless that very block (height and
/// hash: a sibling at the verified height is checked, never taken) was verified before.
pub(crate) fn verify_at_tip(wallet: &mut LightWallet, node: &dyn Node) -> Result<()> {
    let synced = wallet.state().sync.context("the wallet has no sync point")?;
    if wallet.state().verified.as_ref().map(|v| (v.height, v.hash)) == Some((synced.height, synced.hash)) {
        return Ok(());
    }
    let tip_block = rpc::parse_block(&node.call(rpc::get_block_request(synced.height))?)?;
    let parent = blocks(node, synced.height - 1, synced.height - 1)?.into_iter().next().context("the node lacks the parent block")?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(wallet.verify_synced_tip(tip_block, parent, now_ms()))
        .context("the node's chain did not verify; nothing from it is trusted")?;
    Ok(())
}

/// Longer than any proof takes (real proving runs about half a minute per input).
const JOB_LIMIT_MS: u64 = 60 * 60 * 1000;

impl Wallets {
    /// The node's tip height now.
    pub(crate) fn tip_height(&self, node: &dyn Node) -> Result<u64> {
        Ok(view::tip_now(node)?.height)
    }
}

/// The block a node serves at `height` (an error if it serves none: behind, or lying).
pub(crate) fn block_at(node: &dyn Node, height: u64) -> Result<light_core::neptune_rpc_api::model::wallet::block::RpcWalletBlock> {
    let served = blocks(node, height, height)?;
    let [block] = served.as_slice() else { bail!("the node serves no block at {height}") };
    ensure!(view::height_of(block) == height, "the node served another block than asked");
    Ok(block.clone())
}

fn blocks(node: &dyn Node, from: u64, to: u64) -> Result<Vec<light_core::neptune_rpc_api::model::wallet::block::RpcWalletBlock>> {
    rpc::parse_blocks(&node.call(rpc::get_blocks_request(from, to))?)
}

/// Main net offers on their own topic; every other network shares the test one.
fn offers_topic(network: Network) -> &'static str {
    if network == Network::Main { intents_protocol::OFFERS_TOPIC_MAIN } else { intents_protocol::OFFERS_TOPIC_TEST }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Writes `name` in `dir` whole or not at all: the bytes go to a temporary
/// file of this write's own (owner-only), onto the disk, and only then take
/// the name.
pub(crate) fn write_flushed(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!("{name}.{}-{n}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, dir.join(name))?;
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A node whose tip is main-net block 62,980 (light-core's fixture).
    /// A main-net node whose tip is block 62,981 (light-core's fixtures: the
    /// tip with its proof, and its parent 62,980).
    #[derive(Clone)]
    struct FixtureNode {
        parent: String,
        tip_full: String,
        tip_wallet: String,
    }

    fn gunzip(gz: &[u8]) -> String {
        let mut text = String::new();
        flate2::read::GzDecoder::new(gz).read_to_string(&mut text).unwrap();
        text
    }

    impl FixtureNode {
        fn new() -> Self {
            let parent = gunzip(include_bytes!("../../light-core/fixtures/main-parent.json.gz"));
            // chain_tip's reply has archival_getBlock's shape: {"block": ...}.
            let tip_full = gunzip(include_bytes!("../../light-core/fixtures/main-tip.json.gz"));
            let block: light_core::neptune_consensus::block::Block = rpc::parse_tip(&tip_full).unwrap().into();
            let wallet_block = light_core::neptune_rpc_api::model::wallet::block::RpcWalletBlock::from(&block);
            let tip_wallet = json!({ "jsonrpc": "2.0", "id": 1, "result": { "blocks": [wallet_block] } }).to_string();
            Self { parent, tip_full, tip_wallet }
        }
    }

    impl Node for FixtureNode {
        fn handle(&self) -> Box<dyn Node + Send> {
            Box::new(self.clone())
        }

        fn call(&self, body: String) -> Result<String> {
            let v: Value = serde_json::from_str(&body)?;
            match v["method"].as_str() {
                Some("chain_height") => Ok(r#"{"jsonrpc":"2.0","id":1,"result":{"height":62981}}"#.into()),
                Some("wallet_getBlocks") if v["params"] == json!([62980, 62980]) => Ok(self.parent.clone()),
                Some("wallet_getBlocks") if v["params"] == json!([62981, 62981]) => Ok(self.tip_wallet.clone()),
                Some("wallet_getBlocks") => Ok(r#"{"jsonrpc":"2.0","id":1,"result":{"blocks":[]}}"#.into()),
                Some("archival_getBlock") if v["params"] == json!([62981]) => Ok(self.tip_full.clone()),
                other => bail!("unexpected call {other:?}"),
            }
        }
    }

    fn temp_root() -> PathBuf {
        // Tests run in parallel: a counter keeps two from sharing a folder.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("neptune-provider-test-{}-{n}-{}", std::process::id(), now_nanos()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn one_process_owns_the_data_folder() {
        let root = temp_root();
        fs::create_dir_all(root.join("neptune-regtest")).unwrap();
        fs::write(root.join("neptune-regtest").join("swaps.json.999-0.tmp"), b"left by a killed writer").unwrap();
        let first = Wallets::new(Some(root.clone()));
        first.swap_list("neptune-regtest").unwrap();
        assert!(!root.join("neptune-regtest").join("swaps.json.999-0.tmp").exists(), "leftovers removed under the lock");
        let second = Wallets::new(Some(root.clone()));
        let refused = second.swap_list("neptune-regtest").unwrap_err().to_string();
        assert!(refused.contains("another provider process"), "{refused}");
        assert!(second.swap_save("neptune-regtest", "00112233445566778899aabbccddeeff", json!({})).is_err(), "writes nothing");
        assert!(!root.join("neptune-regtest").join("journal.json").exists());
        drop(first);
        second.swap_save("neptune-regtest", "00112233445566778899aabbccddeeff", json!({})).unwrap();
        let names: Vec<String> = fs::read_dir(root.join("neptune-regtest")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        let mode = fs::metadata(root.join("neptune-regtest").join("journal.json")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_state_cut_short_falls_back_to_its_copy_then_to_the_seed() {
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        let node = FixtureNode::new();
        let created = wallets.create("neptune-main", Network::Main, &node).unwrap();
        let dir = root.join("neptune-main");
        assert_eq!(fs::read(dir.join(STATE)).unwrap(), fs::read(dir.join(STATE_COPY)).unwrap(), "a second copy is kept");
        // The state cut short: its copy is read.
        fs::write(dir.join(STATE), b"{\"netw").unwrap();
        assert_eq!(wallets.status("neptune-main", Network::Main).unwrap()["address"], created["address"]);
        // Both cut short: the seed still answers, the app is offered the rebuild, never a new wallet.
        fs::write(dir.join(STATE_COPY), b"").unwrap();
        let status = wallets.status("neptune-main", Network::Main).unwrap();
        assert_eq!((status["wallet"].as_bool(), status["rebuild"].as_bool()), (Some(false), Some(true)), "{status}");
        assert!(wallets.create("neptune-main", Network::Main, &node).is_err());
        assert!(wallets.import("neptune-main", Network::Main, created["phrase"].as_str().unwrap(), 0, &node).is_err());
        // Claims and refunds are built from the seed, and nothing is saved by that.
        let before = (fs::read(dir.join(STATE)).unwrap(), fs::read(dir.join(STATE_COPY)).unwrap());
        let (wallet, saveable) = wallets.spend_wallet("neptune-main", Network::Main).unwrap();
        assert!(!saveable);
        assert_eq!(wallet.receiving_address().unwrap(), created["address"].as_str().unwrap());
        assert_eq!(before, (fs::read(dir.join(STATE)).unwrap(), fs::read(dir.join(STATE_COPY)).unwrap()));
        // The rebuild from the seed: a state that reads again, scanning from block 1.
        let rebuilt = wallets.rebuild("neptune-main", Network::Main, None, &node).unwrap();
        assert_eq!(rebuilt["scan_from"], 1);
        let status = wallets.status("neptune-main", Network::Main).unwrap();
        assert_eq!(status["address"], created["address"]);
        assert_eq!(status["synced_height"], 0, "anchored at genesis");
        assert!(wallets.rebuild("neptune-main", Network::Main, None, &node).is_err(), "a state that reads is never replaced");
        // A network mismatch is no reason to fall back to the seed.
        assert!(wallets.spend_wallet("neptune-main", Network::Testnet(0)).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    fn balance_of(wallets: &Wallets) -> String {
        wallets.balance("neptune-regtest", test_chain::NETWORK, u64::MAX / 2).unwrap()["balance"]["total"].as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn a_node_that_states_more_than_it_serves_is_kept_nothing_of() {
        use test_chain::{ChainNode, NETWORK, PHRASE};
        /// States three blocks more than it has.
        struct Boasts(ChainNode);
        impl Node for Boasts {
            fn handle(&self) -> Box<dyn Node + Send> {
                unreachable!()
            }
            fn call(&self, body: String) -> Result<String> {
                if body.contains("chain_height") {
                    return Ok(json!({ "jsonrpc": "2.0", "id": 1, "result": { "height": self.0.tip() + 3 } }).to_string());
                }
                self.0.call(body)
            }
        }
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        let node = ChainNode::new();
        node.mine(2);
        wallets.import("neptune-regtest", NETWORK, PHRASE, 0, &node).unwrap();
        wallets.sync("neptune-regtest", NETWORK, &node).unwrap();
        let before = fs::read(root.join("neptune-regtest/state.json")).unwrap();
        node.mine(4);
        let err = wallets.sync("neptune-regtest", NETWORK, &Boasts(node.clone())).unwrap_err();
        assert!(err.to_string().contains("does not serve the tip it states"), "{err:#}");
        assert_eq!(fs::read(root.join("neptune-regtest/state.json")).unwrap(), before, "nothing from it is kept");
        let synced = wallets.sync("neptune-regtest", NETWORK, &node).unwrap();
        assert_eq!(synced["synced_height"].as_u64(), Some(6), "an honest node afterwards: {synced}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_replaced_block_is_followed_and_a_lower_tip_steps_back() {
        use test_chain::{first_key, ChainNode, NETWORK, PHRASE};
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        let node = ChainNode::new();
        node.mine(2);
        wallets.import("neptune-regtest", NETWORK, PHRASE, 0, &node).unwrap();
        let key = first_key();
        node.pay(&[(&key, 7)]);
        node.mine(1);
        let synced = wallets.sync("neptune-regtest", NETWORK, &node).unwrap();
        assert_eq!((synced["synced_height"].as_u64(), synced["done"].as_bool()), (Some(4), Some(true)), "{synced}");
        assert_eq!(balance_of(&wallets), "7");
        // Blocks 3 and 4 lose a block race: the payment of 7 is gone, one of 5 lands instead.
        node.cut_to(2);
        node.pay(&[(&key, 5)]);
        node.mine(2);
        let synced = wallets.sync("neptune-regtest", NETWORK, &node).unwrap();
        assert!(synced["followed"].as_str().is_some_and(|f| f.contains("stepped back") || f.contains("rescanned")), "{synced}");
        assert_eq!(synced["synced_height"].as_u64(), Some(5));
        assert_eq!(balance_of(&wallets), "5", "the lost payment is gone, the new one counted");
        // The next sync is an ordinary one.
        node.mine(1);
        let synced = wallets.sync("neptune-regtest", NETWORK, &node).unwrap();
        assert!(synced["followed"].is_null(), "{synced}");
        assert_eq!(balance_of(&wallets), "5");
        // A lower tip under an unverified sync point steps back to a block the node still has.
        node.cut_to(3);
        let synced = wallets.sync("neptune-regtest", NETWORK, &node).unwrap();
        assert!(synced.get("node_behind").is_none(), "{synced}");
        assert!(synced["synced_height"].as_u64().unwrap() <= 3, "{synced}");
        assert_eq!(balance_of(&wallets), "5", "the payment of 5 is in block 3");
        fs::remove_dir_all(root).unwrap();
    }

    fn now_nanos() -> u128 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    }

    #[test]
    fn create_starts_at_the_tip_and_keeps_the_phrase_private() {
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        let node = FixtureNode::new();
        assert_eq!(wallets.status("neptune-main", Network::Main).unwrap()["wallet"], false);

        let created = wallets.create("neptune-main", Network::Main, &node).unwrap();
        let phrase = created["phrase"].as_str().unwrap();
        assert_eq!(phrase.split(' ').count(), 18);
        let mode = fs::metadata(root.join("neptune-main/phrase")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        for folder in [root.clone(), root.join("neptune-main")] {
            assert_eq!(fs::metadata(folder).unwrap().permissions().mode() & 0o777, 0o700);
        }

        let status = wallets.status("neptune-main", Network::Main).unwrap();
        assert_eq!(status["synced_height"], 62981);
        assert_eq!(status["address"], created["address"]);
        // Synced to the tip already: nothing to apply, balance zero.
        let synced = wallets.sync("neptune-main", Network::Main, &node).unwrap();
        assert_eq!(synced["done"], true);
        // At the tip, the wallet checked block 62,981's proof itself.
        assert_eq!(synced["verified_height"], 62981);
        assert_eq!(wallets.balance("neptune-main", Network::Main, 0).unwrap()["balance"]["unspent_coins"], 0);

        assert!(wallets.create("neptune-main", Network::Main, &node).is_err(), "never overwrite a seed");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn import_restores_the_same_address_and_refuses_a_bad_phrase() {
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        let node = FixtureNode::new();
        let created = wallets.create("neptune-main", Network::Main, &node).unwrap();
        let other = Wallets::new(Some(root.join("other")));
        let imported = other
            .import("neptune-main", Network::Main, created["phrase"].as_str().unwrap(), 0, &node)
            .unwrap();
        assert_eq!(imported["address"], created["address"]);
        assert!(other.import("neptune-test", Network::Main, "not a phrase", 0, &node).is_err());
        assert!(Wallets::new(None).status("neptune-main", Network::Main).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn swap_keys_are_handed_out_in_turn_and_kept_private() {
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        let node = FixtureNode::new();
        wallets.create("neptune-main", Network::Main, &node).unwrap();
        let first = wallets.htlc_claim_lock("neptune-main", Network::Main, false, false).unwrap();
        let second = wallets.htlc_claim_lock("neptune-main", Network::Main, false, false).unwrap();
        assert_eq!((first["index"].as_u64(), second["index"].as_u64()), (Some(0), Some(1)));
        assert_ne!(first["claim_lock"], second["claim_lock"]);
        let mode = fs::metadata(root.join("neptune-main/swaps.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn swap_requests_are_checked_before_any_spend() {
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        let node = FixtureNode::new();
        wallets.create("neptune-main", Network::Main, &node).unwrap();
        let lock = wallets.htlc_claim_lock("neptune-main", Network::Main, false, false).unwrap();
        let claim_lock = lock["claim_lock"].as_str().unwrap();
        let past = wallets.htlc_lock("neptune-main", Network::Main, "1", "0.05", claim_lock, 1_000, None, None, None, 2_000, &node, Proving::Wait);
        assert!(past.unwrap_err().to_string().contains("future"));
        let bad = wallets.htlc_lock("neptune-main", Network::Main, "1", "0.05", "not a digest", 3_000, None, None, None, 2_000, &node, Proving::Wait);
        assert!(bad.unwrap_err().to_string().contains("claim lock"));
        assert!(wallets.htlc_secret("neptune-main", "nope").is_err());
        let prepared = wallets.htlc_prepare("neptune-main", Network::Main, 2_000).unwrap();
        assert_eq!(prepared["hash_lock"].as_str().unwrap().len(), 64);
        assert!(prepared["hash_lock"].as_str().unwrap().starts_with(prepared["swap_id"].as_str().unwrap()));
        // A prepared secret with no lock is dropped a day later, when the next one is made.
        let later = wallets.htlc_prepare("neptune-main", Network::Main, 2_000 + 24 * 3600 * 1000).unwrap();
        let book: serde_json::Value = serde_json::from_slice(&fs::read(root.join("neptune-main/swaps.json")).unwrap()).unwrap();
        let kept: Vec<&serde_json::Value> = book["prepared"].as_array().unwrap().iter().map(|p| &p["id"]).collect();
        assert_eq!(kept, [&later["swap_id"]]);
        let unknown = wallets.htlc_lock("neptune-main", Network::Main, "1", "0.05", claim_lock, 3_000, Some("nope"), None, None, 2_000, &node, Proving::Background);
        assert!(unknown.unwrap_err().to_string().contains("no such prepared swap"));
        assert!(wallets.htlc_status("neptune-main", None, None, 0, &node).is_err());
        let status = wallets.htlc_status("neptune-main", later["swap_id"].as_str(), None, 0, &node).unwrap();
        assert_eq!(status["locked"], false, "prepared, never locked");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_kept_swap_moves_on_and_never_back_past_its_commitments() {
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        let id = "00112233445566778899aabbccddeeff";
        let rec = serde_json::json!({ "step": "claiming", "swap_id": "aa", "evm_id": "0x01", "claim_sent": true, "claim_hash": "0x02" });
        wallets.swap_save("neptune-main", id, rec.clone()).unwrap();
        let mut on = rec.clone();
        on["step"] = "done".into();
        wallets.swap_save("neptune-main", id, on).unwrap();
        for (field, value) in [("swap_id", serde_json::json!("bb")), ("claim_sent", false.into()), ("claim_hash", serde_json::Value::Null), ("evm_id", "0x09".into())] {
            let mut back = rec.clone();
            back[field] = value;
            assert!(wallets.swap_save("neptune-main", id, back).is_err(), "{field}");
        }
        // The lock of a sent Base lock, or of an NPT lock asked for, may not change.
        let other = "00112233445566778899aabbccddeef0";
        let asked = serde_json::json!({ "step": "claiming", "claim_sent": true, "asked_refund_ms": 5, "note": {"a": 1}, "lock_broadcast": true, "evm_id": "0x01", "evm_refund_after": 9, "neptune_refund_ms": 7 });
        wallets.swap_save("neptune-main", other, asked.clone()).unwrap();
        let declined = asked.clone();
        for (field, value) in [("asked_refund_ms", serde_json::json!(6)), ("note", serde_json::json!({"a": 2})), ("evm_id", "0x02".into()), ("evm_refund_after", 10.into()), ("neptune_refund_ms", 8.into())] {
            let mut moved = declined.clone();
            moved[field] = value;
            assert!(wallets.swap_save("neptune-main", other, moved).is_err(), "{field}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn swap_records_are_kept_bounded_and_private() {
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        let id = "00112233445566778899aabbccddeeff";
        wallets.swap_save("neptune-main", id, serde_json::json!({"step": "quoted"})).unwrap();
        wallets.swap_save("neptune-main", id, serde_json::json!({"step": "locking_evm"})).unwrap();
        let list = wallets.swap_list("neptune-main").unwrap();
        assert_eq!(list["swaps"][id]["step"], "locking_evm");
        assert_eq!(list["swaps"].as_object().unwrap().len(), 1);
        let mode = fs::metadata(root.join("neptune-main/journal.json")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(wallets.swap_save("neptune-main", "../../etc", serde_json::json!({})).is_err(), "ids are hex");
        assert!(wallets.swap_save("neptune-main", "ABCDEF0123456789", serde_json::json!({})).is_err(), "lowercase only");
        assert!(wallets.swap_save("neptune-main", id, serde_json::json!("text")).is_err(), "an object");
        let big = serde_json::json!({ "x": "a".repeat(40 * 1024) });
        assert!(wallets.swap_save("neptune-main", id, big).is_err(), "bounded");
        // Full: finished records make room, but never one that ended on a lock it could not
        // find (it names that lock), nor an open one.
        let absent = "aa".repeat(8);
        wallets.swap_save("neptune-main", &absent, serde_json::json!({ "step": "failed", "lock_absent": true })).unwrap();
        for i in 0..198u32 {
            wallets.swap_save("neptune-main", &format!("{i:016x}"), serde_json::json!({ "step": "done" })).unwrap();
        }
        wallets.swap_save("neptune-main", &"bb".repeat(8), serde_json::json!({ "step": "asked" })).unwrap();
        let swaps = wallets.swap_list("neptune-main").unwrap()["swaps"].as_object().unwrap().clone();
        assert_eq!(swaps.len(), 3, "the finished ones made room");
        assert!(swaps.contains_key(&absent) && swaps.contains_key(id));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_solver_signs_offers_with_one_stable_did() {
        use base64::Engine as _;
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        wallets.create("neptune-main", Network::Main, &FixtureNode::new()).unwrap();
        let id = wallets.solver_identity("neptune-main", Network::Main).unwrap();
        assert!(id["did"].as_str().unwrap().starts_with("did:key:z6Mk"));
        assert_eq!(id["topic"], "neptune-swap/offers/main");
        let now = 1_800_000_000;
        let offer = intents_protocol::Offer {
            v: intents_protocol::PROTOCOL_VERSION,
            id: "0123456789abcdef0123456789abcdef".into(),
            give: intents_protocol::Asset::npt(),
            want: intents_protocol::Asset { chain: intents_protocol::Chain::Ethereum, symbol: "USDC".into() },
            rate_give: intents_protocol::Amount::new(4 * 10u128.pow(30)),
            rate_want: intents_protocol::Amount::new(150_000),
            min_give: intents_protocol::Amount::new(4 * 10u128.pow(31)),
            max_give: intents_protocol::Amount::new(4 * 10u128.pow(34)),
            expires_at: now + 1800,
            withdrawn: false,
        };
        let signed = wallets.offer_sign("neptune-main", Network::Main, &offer, now).unwrap();
        assert_eq!(signed["did"], id["did"]);
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(signed["message"].as_str().unwrap()).unwrap();
        let decoded = intents_protocol::decode::<intents_protocol::Offer>(&bytes, now, intents_protocol::Net::Main).unwrap();
        assert_eq!(decoded.signer.to_string(), id["did"].as_str().unwrap());
        assert_eq!(decoded.body, offer);
        // An invalid or expired offer is not signed.
        assert!(wallets.offer_sign("neptune-main", Network::Main, &offer, now + 3600).is_err());
        // Nor more than the hourly budget.
        for _ in 1..OFFER_SIGNS_PER_HOUR {
            wallets.offer_sign("neptune-main", Network::Main, &offer, now).unwrap();
        }
        assert!(wallets.offer_sign("neptune-main", Network::Main, &offer, now).is_err());
        assert!(wallets.offer_sign("neptune-main", Network::Main, &offer, now + 3601).is_err(), "expired offer");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn addresses_rotate_and_history_starts_empty() {
        let root = temp_root();
        let wallets = Wallets::new(Some(root.clone()));
        let node = FixtureNode::new();
        let created = wallets.create("neptune-main", Network::Main, &node).unwrap();

        let addresses = wallets.addresses("neptune-main", Network::Main).unwrap();
        assert_eq!(addresses["generation"]["address"], created["address"]);
        assert_eq!(addresses["generation"]["index"], 0);
        let short = addresses["ec_hybrid"]["address"].as_str().unwrap().to_string();
        assert!(short.len() < created["address"].as_str().unwrap().len());

        let fresh = wallets.new_address("neptune-main", Network::Main, "generation").unwrap();
        assert_eq!(fresh["index"], 1);
        assert_ne!(fresh["address"], created["address"]);
        // Kept across loads, and the status shows the new one.
        let addresses = wallets.addresses("neptune-main", Network::Main).unwrap();
        assert_eq!(addresses["generation"]["index"], 1);
        // Both stay listed, newest first; the short kind still has only its first.
        let issued = addresses["issued"]["generation"].as_array().unwrap();
        assert_eq!(issued.len(), 2);
        assert_eq!((issued[0]["index"].clone(), issued[0]["current"].clone()), (json!(1), json!(true)));
        assert_eq!((issued[1]["address"].clone(), issued[1]["payments"].clone()), (created["address"].clone(), json!(0)));
        assert_eq!(addresses["issued"]["ec_hybrid"].as_array().unwrap().len(), 1);
        assert_eq!(wallets.status("neptune-main", Network::Main).unwrap()["address"], fresh["address"]);
        assert!(wallets.new_address("neptune-main", Network::Main, "taproot").is_err());

        assert_eq!(wallets.history("neptune-main", Network::Main).unwrap()["items"], json!([]));
        fs::remove_dir_all(root).unwrap();
    }
}
