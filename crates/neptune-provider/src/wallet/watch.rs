//! Claims a received swap lock for a page that is closed (the review's NS-a908f0-09).
//!
//! The NPT receiver can claim only once the other side's claim on Base makes the secret public,
//! and that may come at the last allowed moment. The page registers the lock here
//! (`htlc_watch`); while the Home runs, the provider reads the Base lock's `Claimed` log on
//! every tick and, once it shows the secret, claims the NPT itself, the same claim the page
//! would send (it only pays this wallet). Any Base source is safe to read for this: a secret
//! counts only when it opens the lock's hash lock, so a source can hide it, never forge it.

use evm_htlc::{claimed_secret, keccak, log_pages, parse_word, Log, Word, HTLC_ADDRESS};
use light_core::swap::HtlcNote;
use serde::{Deserialize, Serialize};

use super::swaps::{self, Proving};
use super::*;

/// The most locks watched at once.
const WATCHES_MAX: usize = 64;
/// How long a claim is given to land before it is asked again.
const CLAIM_AGAIN_MS: u64 = 20 * 60 * 1000;
/// Blocks searched again below the last searched height on every tick (about 10 minutes of
/// Base): a reorganisation can move a `Claimed` log, and a source's log index can lag its
/// block number.
const REORG_BLOCKS: u64 = 300;
/// A lock whose secret never showed is dropped this long after its refund time (the giver has
/// taken it back by then).
const GIVE_UP_MS: u64 = 48 * 3600 * 1000;
const BASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// The most log pages one lock is searched over in one tick, and the time a tick may take in
/// all: the watch runs in the provider's one request loop and must never stall it.
const PAGES_PER_TICK: usize = 25;
const TICK_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);
/// Base blocks back from the latest a watch searches from at most (about 2.3 days).
const WATCH_SPAN_BLOCKS: u64 = 100_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Watch {
    note: HtlcNote,
    claim_index: u64,
    from_height: u64,
    /// The Base lock whose claim shows the secret (hex), and the block to search from.
    lock_id: String,
    from_block: u64,
    #[serde(default)]
    searched_to: Option<u64>,
    #[serde(default)]
    claim_asked_ms: Option<u64>,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    line: String,
    /// When a tick last served it (ms).
    #[serde(default)]
    served_ms: u64,
}

/// What a JSON-RPC Base source answers, over HTTP.
pub(crate) trait Base {
    fn call(&self, method: &str, params: Value) -> Result<Value>;
}

/// A Base source at a URL: `http://` on this computer, or `https://`.
pub(crate) struct HttpBase(pub String);

impl Base for HttpBase {
    fn call(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let reply: Value = ureq::builder()
            .redirects(0)
            .build()
            .post(&self.0)
            .timeout(BASE_TIMEOUT)
            .set("content-type", "application/json")
            .send_string(&body.to_string())
            .map_err(|e| anyhow::anyhow!("the Base source did not answer: {e}"))?
            .into_string()
            .map_err(anyhow::Error::from)
            .and_then(|text| Ok(serde_json::from_str(&text)?))?;
        reply.get("result").cloned().with_context(|| format!("the Base source refused {method}: {}", reply["error"]))
    }
}

fn quantity(v: &Value) -> Option<u64> {
    u64::from_str_radix(v.as_str()?.strip_prefix("0x")?, 16).ok()
}

/// The secret a `Claimed` log of `id` shows on `base`, searched from `from` over at most
/// `pages` pages and until `deadline`; and the last block searched (`None`: none was).
fn secret_on(base: &dyn Base, id: &Word, hash_lock: &Word, from: u64, pages: usize, deadline: std::time::Instant) -> Result<(Option<Word>, Option<u64>)> {
    let latest = quantity(&base.call("eth_blockNumber", json!([]))?).context("no block number")?;
    let topic = evm_htlc::hex(&keccak(b"Claimed(bytes32,bytes32)"));
    let mut searched = None;
    for (start, end) in log_pages(from, latest).into_iter().take(pages) {
        if std::time::Instant::now() >= deadline {
            break;
        }
        let filter = json!({ "address": evm_htlc::hex(&HTLC_ADDRESS), "topics": [topic, evm_htlc::hex(id)], "fromBlock": format!("0x{start:x}"), "toBlock": format!("0x{end:x}") });
        let logs = base.call("eth_getLogs", json!([filter]))?;
        for log in logs.as_array().context("the Base source gave no list of logs")? {
            let Some(address) = log["address"].as_str().and_then(evm_htlc::parse_address) else { continue };
            let topics: Vec<Word> = log["topics"].as_array().into_iter().flatten().filter_map(|t| t.as_str().and_then(parse_word)).collect();
            let Some(data) = log["data"].as_str().and_then(evm_htlc::parse_hex) else { continue };
            if let Some(secret) = claimed_secret(&Log { address: &address, topics: &topics, data: &data }, &HTLC_ADDRESS, id, hash_lock) {
                return Ok((Some(secret), Some(end)));
            }
        }
        searched = Some(end);
    }
    Ok((None, searched))
}

impl Wallets {
    fn watches(&self, network_id: &str) -> Result<Vec<Watch>> {
        match fs::read(self.dir(network_id)?.join("watches.json")) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    fn save_watches(&self, network_id: &str, watches: &[Watch]) -> Result<()> {
        super::write_flushed(&self.dir(network_id)?, "watches.json", &serde_json::to_vec(watches)?)
    }

    /// Watches a received lock (`note`, claimable with this wallet's key at `claim_index`) for
    /// the secret its Base counterpart's claim shows (`lock_id`, searched from `from_block`),
    /// and claims it then. Asked again for the same lock, it keeps what it found so far.
    #[allow(clippy::too_many_arguments)]
    pub fn htlc_watch(&self, network_id: &str, note: HtlcNote, claim_index: u64, from_height: u64, lock_id: &str, from_block: u64, node: &dyn Node, bases: &[&dyn Base]) -> Result<Value> {
        ensure!(claim_index < swaps::SWAP_INDEX_MAX, "a swap key index is below 2^31");
        note.check()?;
        ensure!(parse_word(lock_id).is_some(), "a Base lock id is 32 bytes");
        let key = note.addition_record().canonical_commitment.to_hex();
        let mut watches = self.watches(network_id)?;
        let watching = !bases.is_empty();
        if !watches.iter().any(|w| w.note.addition_record().canonical_commitment.to_hex() == key) {
            // Only a real swap lock is watched: on chain, refunding within a swap's longest
            // lock, searched from no further back than the watch's span (a flood of made-up
            // locks can neither fill the watch nor make it search for ever).
            let tip = super::view::tip_now(node)?;
            ensure!(note.refund_after_ms <= tip.timestamp_ms.saturating_add((intents_protocol::MAX_LOCK_SECS + 86_400) * 1000), "the lock refunds further ahead than a swap's");
            ensure!(self.htlc_status(network_id, None, Some(note.clone()), from_height, node)?["found"] == true, "the lock is not on chain");
            let latest = bases.iter().filter_map(|b| quantity(&b.call("eth_blockNumber", json!([])).ok()?)).min();
            let from_block = latest.map_or(from_block, |l| from_block.max(l.saturating_sub(WATCH_SPAN_BLOCKS)));
            watches.retain(|w| !w.done);
            ensure!(watches.len() < WATCHES_MAX, "this wallet watches {WATCHES_MAX} locks already");
            let line = if watching { "watching Base for the secret" } else { "no Base source configured: the page must claim" };
            watches.push(Watch { note, claim_index, from_height, lock_id: lock_id.trim_start_matches("0x").to_string(), from_block, searched_to: None, claim_asked_ms: None, done: false, line: line.into(), served_ms: 0 });
            self.save_watches(network_id, &watches)?;
        }
        let w = watches.iter().find(|w| w.note.addition_record().canonical_commitment.to_hex() == key).context("watch")?;
        Ok(json!({ "watching": watching && !w.done, "claim_asked": w.claim_asked_ms.is_some(), "done": w.done, "line": w.line }))
    }

    /// One pass over the watched locks: claims those whose secret shows on any of `bases`,
    /// drops those settled. Errors of one lock never stop the others.
    pub(crate) fn watch_tick(&self, network_id: &str, network: Network, node: &dyn Node, bases: &[&dyn Base], now_ms: u64) -> Result<()> {
        let mut watches = self.watches(network_id)?;
        if watches.iter().all(|w| w.done) || bases.is_empty() {
            return Ok(());
        }
        let deadline = std::time::Instant::now() + TICK_BUDGET;
        // Each tick starts with the watch served longest ago: a long search ahead of it never
        // keeps a later one waiting tick after tick.
        let mut order: Vec<usize> = (0..watches.len()).filter(|i| !watches[*i].done).collect();
        order.sort_by_key(|i| watches[*i].served_ms);
        for i in order {
            if std::time::Instant::now() >= deadline {
                break;
            }
            let w = &mut watches[i];
            w.served_ms = now_ms;
            if let Err(e) = self.watch_one(network_id, network, w, node, bases, now_ms, deadline) {
                w.line = format!("{e:#}");
            }
        }
        self.save_watches(network_id, &watches)
    }

    #[allow(clippy::too_many_arguments)]
    fn watch_one(&self, network_id: &str, network: Network, w: &mut Watch, node: &dyn Node, bases: &[&dyn Base], now_ms: u64, deadline: std::time::Instant) -> Result<()> {
        // A claim asked for: settled once the lock is spent, by anyone; asked again after a while.
        if let Some(asked) = w.claim_asked_ms {
            let spent = self.htlc_spent(network_id, None, Some(w.note.clone()), w.from_height, node)?;
            if spent["spent"] == true && spent["depth"].as_u64().unwrap_or(0) >= intents_protocol::NPT_SETTLED_DEPTH {
                w.done = true;
                w.line = if spent["by_claim"] == true { "claimed".into() } else { "taken back by the giver".into() };
                return Ok(());
            }
            if now_ms < asked + CLAIM_AGAIN_MS || spent["spent"] == true {
                return Ok(());
            }
        }
        let id = parse_word(&w.lock_id).context("lock id")?;
        let hash_lock = parse_word(&w.note.hash_lock).context("hash lock")?;
        let from = w.searched_to.map_or(w.from_block, |to| to.saturating_sub(REORG_BLOCKS).max(w.from_block));
        let mut secret = None;
        let mut searched = None;
        let mut failed = false;
        for base in bases {
            match secret_on(*base, &id, &hash_lock, from, PAGES_PER_TICK, deadline) {
                // Only a source that was searched moves the mark (one the time ran out on before
                // its first page never sets the others back).
                Ok((found, Some(last))) => {
                    searched = Some(searched.map_or(last, |s: u64| s.min(last)));
                    secret = secret.or(found);
                }
                Ok((found, None)) => secret = secret.or(found),
                Err(e) => {
                    failed = true;
                    w.line = format!("{e:#}");
                }
            }
        }
        let Some(secret) = secret else {
            // Moved on only when every source was read: one that failed is searched again
            // from the same place.
            if let (Some(latest), false) = (searched, failed) {
                w.searched_to = Some(latest);
            }
            if now_ms > w.note.refund_after_ms + GIVE_UP_MS {
                w.done = true;
                w.line = "the secret never showed; the giver has taken the lock back".into();
            }
            return Ok(());
        };
        // The claim stays open past the refund time (it races the giver's refund then).
        let fee = intents_protocol::npt_claim_fee(now_ms, w.note.refund_after_ms);
        let preimage = evm_htlc::hex(&secret)[2..].to_string();
        self.htlc_claim(network_id, network, w.note.clone(), &preimage, w.claim_index, fee, w.from_height, now_ms, node, Proving::Background)?;
        w.claim_asked_ms = Some(now_ms);
        w.line = "the secret is public; NPT claim submitted".into();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::test_chain::{ChainNode, NETWORK, PHRASE};
    use light_core::neptune_consensus::transaction::utxo::Utxo;
    use light_core::neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount;
    use std::cell::RefCell;

    const NET: &str = "neptune-regtest";

    /// A Base source that answers from a fixed height and a list of logs.
    struct FakeBase {
        latest: u64,
        logs: Vec<Value>,
        asked_from: RefCell<Vec<u64>>,
    }

    impl Base for FakeBase {
        fn call(&self, method: &str, params: Value) -> Result<Value> {
            match method {
                "eth_blockNumber" => Ok(json!(format!("0x{:x}", self.latest))),
                "eth_getLogs" => {
                    let from = u64::from_str_radix(params[0]["fromBlock"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                    self.asked_from.borrow_mut().push(from);
                    Ok(json!(self.logs))
                }
                _ => anyhow::bail!("not asked"),
            }
        }
    }

    fn far() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(60)
    }

    fn claimed(contract: &[u8; 20], id: &Word, secret: &Word) -> Value {
        json!({ "address": evm_htlc::hex(contract), "topics": [evm_htlc::hex(&keccak(b"Claimed(bytes32,bytes32)")), evm_htlc::hex(id)], "data": evm_htlc::hex(secret) })
    }

    fn lock_note(wallet: &LightWallet, hash_lock: &Word, refund_after_ms: u64) -> HtlcNote {
        let mut note = HtlcNote {
            hash_lock: evm_htlc::hex(hash_lock)[2..].to_string(),
            refund_after_ms,
            claim_lock: wallet.swap_lock(3).to_hex(),
            refund_lock: wallet.swap_lock(0).to_hex(),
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
    fn only_the_secret_that_opens_the_lock_counts_from_the_swap_contract() {
        let (id, secret, other) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        let hash_lock = evm_htlc::hash_lock(&secret);
        let base = |logs| FakeBase { latest: 100, logs, asked_from: RefCell::new(vec![]) };
        assert_eq!(secret_on(&base(vec![claimed(&HTLC_ADDRESS, &id, &secret)]), &id, &hash_lock, 50, 25, far()).unwrap(), (Some(secret), Some(100)));
        assert_eq!(secret_on(&base(vec![claimed(&HTLC_ADDRESS, &id, &other)]), &id, &hash_lock, 50, 25, far()).unwrap().0, None, "a preimage that does not open the lock");
        assert_eq!(secret_on(&base(vec![claimed(&[9; 20], &id, &secret)]), &id, &hash_lock, 50, 25, far()).unwrap().0, None, "another contract");
        assert_eq!(secret_on(&base(vec![claimed(&HTLC_ADDRESS, &other, &secret)]), &id, &hash_lock, 50, 25, far()).unwrap().0, None, "another lock");
    }

    #[test]
    fn a_watch_searches_on_and_gives_up_long_after_the_refund_time() {
        let node = ChainNode::new();
        node.mine(2);
        let dir = std::env::temp_dir().join(format!("watch-{}-{}", std::process::id(), rand::random::<u32>()));
        let wallets = Wallets::new(Some(dir.clone()));
        wallets.import(NET, NETWORK, PHRASE, 0, &node).unwrap();
        let wallet = LightWallet::from_phrase(PHRASE, NETWORK).unwrap();
        let note = lock_note(&wallet, &evm_htlc::hash_lock(&[2u8; 32]), 1_000_000);
        let id = evm_htlc::hex(&[1u8; 32]);
        let quiet = FakeBase { latest: 500, logs: vec![], asked_from: RefCell::new(vec![]) };
        let made_up = lock_note(&wallet, &evm_htlc::hash_lock(&[4u8; 32]), 1_000_000);
        assert!(wallets.htlc_watch(NET, made_up, 3, 1, &id, 50, &node, &[&quiet]).is_err(), "a lock that is not on chain");
        node.block_with(vec![note.addition_record()], vec![]);
        node.mine(1);
        let far_ahead = lock_note(&wallet, &evm_htlc::hash_lock(&[5u8; 32]), u64::MAX / 2);
        node.block_with(vec![far_ahead.addition_record()], vec![]);
        assert!(wallets.htlc_watch(NET, far_ahead, 3, 1, &id, 50, &node, &[&quiet]).is_err(), "refunds further ahead than a swap's");
        let watching = wallets.htlc_watch(NET, note.clone(), 3, 1, &id, 50, &node, &[&quiet]).unwrap();
        assert_eq!(watching["watching"], true);
        assert!(wallets.htlc_watch(NET, note.clone(), 1 << 31, 1, &id, 50, &node, &[&quiet]).is_err(), "a swap key index is below 2^31");
        quiet.asked_from.borrow_mut().clear();
        wallets.watch_tick(NET, NETWORK, &node, &[&quiet], 2_000_000).unwrap();
        wallets.watch_tick(NET, NETWORK, &node, &[&quiet], 2_000_000).unwrap();
        assert_eq!(*quiet.asked_from.borrow().first().unwrap(), 50, "from the lock's block");
        assert_eq!(*quiet.asked_from.borrow().last().unwrap(), 500 - REORG_BLOCKS, "then from what was searched, less a reorg");
        let w = &wallets.watches(NET).unwrap()[0];
        assert!(!w.done && w.claim_asked_ms.is_none());
        wallets.watch_tick(NET, NETWORK, &node, &[&quiet], 1_000_000 + GIVE_UP_MS + 1).unwrap();
        assert!(wallets.watches(NET).unwrap()[0].done, "given up once the giver has long taken the lock back");

        // A long way to search: from no further back than the span, a bounded stretch a tick.
        let far = FakeBase { latest: 300_000, logs: vec![], asked_from: RefCell::new(vec![]) };
        let long = lock_note(&wallet, &evm_htlc::hash_lock(&[6u8; 32]), 1_000_000);
        node.block_with(vec![long.addition_record()], vec![]);
        wallets.htlc_watch(NET, long, 3, 1, &id, 1, &node, &[&far]).unwrap();
        wallets.watch_tick(NET, NETWORK, &node, &[&far], 2_000_000).unwrap();
        let asked = far.asked_from.borrow().clone();
        assert_eq!(asked.first(), Some(&(300_000 - WATCH_SPAN_BLOCKS)), "no further back than the span");
        assert_eq!(asked.len(), PAGES_PER_TICK, "a bounded stretch a tick");
        let w = wallets.watches(NET).unwrap().into_iter().find(|w| !w.done).unwrap();
        assert_eq!(w.searched_to, Some(300_000 - WATCH_SPAN_BLOCKS + PAGES_PER_TICK as u64 * evm_htlc::LOG_PAGE - 1), "goes on from where it came");
        fs::remove_dir_all(dir).unwrap();
    }
}
