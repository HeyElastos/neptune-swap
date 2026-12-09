//! The app's own record of each swap it is in, kept per network in `<network>/journal.json`
//! (owner-only), so a page that was closed mid-swap can pick it up again: which step it
//! reached, the messages and locks so far, what to claim or refund and when. The provider
//! only stores and returns it; the app reads it as its own data and checks what it acts on
//! against the chains again.

use std::fs;

use anyhow::{ensure, Result};
use serde_json::{json, Map, Value};

use super::Wallets;

/// Bytes per record and records per network: room for every open swap, not for a flood.
const RECORD_MAX_BYTES: usize = 32 * 1024;
const RECORDS_MAX: usize = 200;

impl Wallets {
    fn journal(&self, network_id: &str) -> Result<Map<String, Value>> {
        match fs::read(self.dir(network_id)?.join("journal.json")) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Keeps `record` under `id` (16 to 64 lowercase hex), replacing an earlier one.
    pub fn swap_save(&self, network_id: &str, id: &str, record: Value) -> Result<Value> {
        ensure!((16..=64).contains(&id.len()) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "a swap id is 16 to 64 lowercase hex");
        ensure!(record.is_object(), "a swap record is an object");
        ensure!(serde_json::to_vec(&record)?.len() <= RECORD_MAX_BYTES, "the swap record is too large");
        let mut journal = self.journal(network_id)?;
        if let Some(old) = journal.get(id) {
            keeps_commitments(old, &record)?;
        }
        if !journal.contains_key(id) && journal.len() >= RECORDS_MAX {
            // Room for a new swap: drop finished ones (never an open one, which may hold funds,
            // nor one that ended on a lock it could not find: its record names that lock).
            journal.retain(|_, r| {
                let finished = matches!(r["step"].as_str(), Some("done" | "failed")) || r["recovered"]["done"] == true;
                !finished || r["lock_absent"] == true
            });
        }
        ensure!(journal.contains_key(id) || journal.len() < RECORDS_MAX, "too many open swap records");
        journal.insert(id.to_string(), record);
        let dir = self.dir(network_id)?;
        fs::create_dir_all(&dir)?;
        super::write_flushed(&dir, "journal.json", &serde_json::to_vec(&journal)?)?;
        Ok(json!({ "saved": id }))
    }

    /// The record kept under `id`, if any.
    pub(crate) fn swap_record(&self, network_id: &str, id: &str) -> Result<Option<Value>> {
        Ok(self.journal(network_id)?.get(id).cloned())
    }

    pub fn swap_list(&self, network_id: &str) -> Result<Value> {
        Ok(json!({ "swaps": self.journal(network_id)? }))
    }
}

/// A record may move on, never back past what its swap committed to: the terms and keys it was
/// made with, a lock asked for or sent, a secret revealed. A page holding the launch token
/// cannot make the app forget a swap that may hold funds.
/// The steps an app swap can be in, and those a solver deal can be in.
const APP_STEPS: [&str; 16] = [
    "asked", "quoted", "accepted", "locking_npt", "await_evm_lock", "check_evm_lock", "claiming", "await_npt_lock", "check_npt_lock",
    "locking_evm", "await_secret", "claiming_npt", "refunding_npt", "refunding_evm", "done", "failed",
];
const SOLVER_STEPS: [&str; 9] = ["quoted", "await_npt", "locking_evm", "await_claim", "await_evm", "claim_evm", "settling", "done", "failed"];

/// The JSON kind each field of an app swap record must have (the app's `Swap`): a record the app
/// could not read would be one it stops driving. `true`: the field must be there.
const APP_FIELDS: [(&str, Kind, bool); 34] = [
    ("id", Kind::Str, true), ("main_net", Kind::Bool, true), ("gives_npt", Kind::Bool, true), ("step", Kind::Str, true),
    ("line", Kind::Str, true), ("key", Kind::Str, true), ("solver", Kind::Str, true), ("intent", Kind::Obj, true),
    ("quote", Kind::OptObj, true), ("accept", Kind::OptObj, true), ("account", Kind::OptStr, true), ("swap_id", Kind::OptStr, true),
    ("claim_index", Kind::OptU64, true), ("note", Kind::Any, true), ("from_height", Kind::OptU64, true), ("neptune_refund_ms", Kind::OptU64, true),
    ("evm_id", Kind::OptStr, true), ("evm_refund_after", Kind::OptU64, true), ("evm_from_block", Kind::OptU64, true), ("job", Kind::OptStr, true),
    ("accepted_at", Kind::U64, true), ("claim_sent", Kind::Bool, false), ("claim_hash", Kind::OptStr, false), ("absent_since", Kind::OptU64, false),
    ("lock_absent", Kind::Bool, false), ("submitted_at", Kind::OptU64, false), ("last_sent", Kind::OptPair, false), ("lock_broadcast", Kind::Bool, false),
    ("asked_refund_ms", Kind::OptU64, false), ("height_at_accept", Kind::OptU64, false), ("secret", Kind::OptStr, false), ("premium_sent", Kind::OptU64, false),
    ("premium_back_sent", Kind::OptU64, false), ("watched", Kind::Bool, false),
];

#[derive(Clone, Copy)]
enum Kind {
    Str,
    Bool,
    U64,
    Obj,
    Any,
    OptStr,
    OptU64,
    OptObj,
    OptPair,
}

impl Kind {
    fn fits(self, v: &Value) -> bool {
        match self {
            Kind::Str => v.is_string(),
            Kind::Bool => v.is_boolean(),
            Kind::U64 => v.is_u64(),
            Kind::Obj => v.is_object(),
            Kind::Any => true,
            Kind::OptStr => v.is_null() || v.is_string(),
            Kind::OptU64 => v.is_null() || v.is_u64(),
            Kind::OptObj => v.is_null() || v.is_object(),
            Kind::OptPair => v.is_null() || v.as_array().is_some_and(|a| a.len() == 2 && a[0].is_string() && a[1].is_u64()),
        }
    }
}

fn keeps_commitments(old: &Value, new: &Value) -> Result<()> {
    const FIXED_ONCE_SET: [&str; 12] = ["key", "intent", "quote", "accept", "account", "swap_id", "claim_index", "gives_npt", "main_net", "id", "secret", "solver"];
    // An app swap stays one the app can read (its fields of the kinds the app reads, its step
    // an app step); a solver deal names a solver step; neither becomes a found lock, nor a found
    // lock a swap (either would stop the app driving it, with no ending checked).
    if old["gives_npt"].is_boolean() {
        for (field, kind, required) in APP_FIELDS {
            let v = new.get(field);
            ensure!(v.map_or(!required, |v| kind.fits(v)), "a kept swap's {field} must stay of its kind");
        }
        ensure!(new["step"].as_str().is_some_and(|s| APP_STEPS.contains(&s)), "a kept swap's step must be an app step");
        // A step of this swap's own side, and none from before what it committed to (its NPT
        // lock asked for, or its Base lock sent).
        let step = new["step"].as_str().unwrap_or_default();
        let (other_side, before_lock): (&[&str], &[&str]) = if old["gives_npt"] == true {
            (&["await_npt_lock", "check_npt_lock", "locking_evm", "await_secret", "claiming_npt", "refunding_evm"], &["asked", "quoted"])
        } else {
            (&["accepted", "locking_npt", "await_evm_lock", "check_evm_lock", "claiming", "refunding_npt"], &["asked", "quoted", "await_npt_lock", "check_npt_lock"])
        };
        ensure!(!other_side.contains(&step), "a kept swap's step must be one of its own side");
        let committed = !old["asked_refund_ms"].is_null() || old["lock_broadcast"] == true;
        ensure!(!committed || !before_lock.contains(&step), "a kept swap cannot go back past its lock");
    } else if !old["step"].is_null() {
        ensure!(new["step"].as_str().is_some_and(|s| SOLVER_STEPS.contains(&s)), "a kept deal's step must be a solver step");
    }
    ensure!(old["recovered"].is_null() == new["recovered"].is_null(), "a swap cannot become a found lock, nor a found lock a swap");
    ensure!(!old["recovered"].is_null() || old["step"].is_null() == new["step"].is_null() || old.as_object().is_some_and(|o| o.is_empty()), "a found lock takes no step");
    // "Its lock was not found" only as the swap ends, where the ending is checked.
    if old["lock_absent"] != true && new["lock_absent"] == true {
        ensure!(matches!(new["step"].as_str(), Some("done" | "failed")), "a swap's lock is marked absent only as it ends");
    }
    for field in FIXED_ONCE_SET {
        if !old[field].is_null() {
            ensure!(new[field] == old[field], "a kept swap's {field} cannot change");
        }
    }
    for flag in ["claim_sent", "lock_broadcast", "lock_absent"] {
        ensure!(old[flag] != true || new[flag] == true, "a kept swap's {flag} cannot be undone");
    }
    // The refund time of an NPT lock asked for, and the lock it gave.
    if !old["asked_refund_ms"].is_null() {
        for field in ["asked_refund_ms", "note"].into_iter().filter(|f| !old[*f].is_null()) {
            ensure!(new[field] == old[field], "a kept swap's {field} cannot change");
        }
    }
    // A Base lock sent: the lock and what it rests on stay.
    if old["lock_broadcast"] == true {
        for field in ["evm_id", "evm_refund_after", "note", "neptune_refund_ms"].into_iter().filter(|f| !old[*f].is_null()) {
            ensure!(new[field] == old[field], "a kept swap's {field} cannot change once its Base lock was sent");
        }
    }
    if !old["claim_hash"].is_null() {
        ensure!(!new["claim_hash"].is_null(), "a kept swap's claim cannot be forgotten");
    }
    // The lock the secret was revealed against stays the lock.
    if old["claim_sent"] == true && !old["evm_id"].is_null() {
        ensure!(new["evm_id"] == old["evm_id"], "a claimed swap's lock cannot change");
    }
    if !old["recovered"].is_null() {
        ensure!(new["recovered"]["lock"] == old["recovered"]["lock"], "a found lock cannot change");
        ensure!(old["recovered"]["done"] != true || new["recovered"]["done"] == true, "a found lock's ending cannot be undone");
    }
    Ok(())
}

impl Wallets {
    /// The Base lock an app swap's frozen terms give (never an id the record names, which a
    /// page could point elsewhere): giving NPT, the trader's lock for the user; getting NPT, the
    /// user's lock for the trader. Its refund time follows from the NPT lock's (giving) or the
    /// one fixed before the Base lock went out (getting).
    fn planned_base_lock(old: &Value) -> Option<evm_htlc::Word> {
        use intents_protocol::{asset_row, Accept, Decoded, Intent, Quote};
        let intent: Decoded<Intent> = serde_json::from_value(old["intent"].clone()).ok()?;
        let quote: Decoded<Quote> = serde_json::from_value(old["quote"].clone()).ok()?;
        let accept: Decoded<Accept> = serde_json::from_value(old["accept"].clone()).ok()?;
        let token = |asset: &intents_protocol::Asset| -> Option<[u8; 20]> {
            let (_, token) = asset_row(asset.chain, &asset.symbol)?;
            Some(match token {
                Some(t) => evm_htlc::parse_address(t)?,
                None => [0; 20],
            })
        };
        let (i, q, a) = (&intent.body, &quote.body, &accept.body);
        if old["gives_npt"] == true {
            let refund = (old["asked_refund_ms"].as_u64()? / 1000).checked_sub(i.other_chain().gap_secs())?;
            let hash = evm_htlc::parse_word(a.hash_lock.as_deref()?)?;
            Some(evm_htlc::lock_id(&evm_htlc::parse_address(&q.refund_key)?, &evm_htlc::parse_address(&a.claim_key)?, &token(&i.want)?, q.want_amount.units(), &hash, refund))
        } else {
            let hash = evm_htlc::parse_word(q.hash_lock.as_deref()?)?;
            let account = evm_htlc::parse_address(old["account"].as_str()?)?;
            Some(evm_htlc::lock_id(&account, &evm_htlc::parse_address(&q.claim_key)?, &token(&i.give)?, i.give_amount.units(), &hash, old["evm_refund_after"].as_u64()?))
        }
    }

    /// Whether a found lock's NPT (`recovered.lock`) is settled: its spend three blocks deep.
    pub(crate) fn found_lock_settled(&self, network_id: &str, recovered: &Value, node: &dyn super::Node) -> Result<bool> {
        let lock = &recovered["lock"];
        let spent = match lock["kind"].as_str() {
            Some("own") => self.htlc_spent(network_id, Some(lock["swap_id"].as_str().unwrap_or_default()), None, 0, node)?,
            Some("received") => {
                let note: light_core::swap::HtlcNote = serde_json::from_value(lock["note"].clone())?;
                self.htlc_spent(network_id, None, Some(note), lock["from_height"].as_u64().unwrap_or(0), node)?
            }
            _ => return Ok(false),
        };
        Ok(spent["spent"] == true && spent["depth"].as_u64().unwrap_or(0) >= intents_protocol::NPT_SETTLED_DEPTH)
    }

    /// Whether the money of an app's open swap `old` (a record with `gives_npt`) is settled on
    /// chain, so the swap may be marked finished: what a page holding the launch token cannot
    /// fake (the review's NS-a908f0-18). `None`: not settled. `Some(false)`: nothing of the
    /// user's is at stake. `Some(true)`: settled on a chain verdict (which a second Neptune
    /// node, when one is configured, must also agree with).
    ///
    /// Giving NPT: its own lock never went out; or it is spent three blocks deep; or one of
    /// its inputs is spent back that deep; or the user's claim of the trader's Base lock shows
    /// on a Base source (the swap completed on the user's side). Getting NPT: no Base lock of
    /// the user's went out (or none was found); or its NPT claim is three deep; or its Base lock
    /// is spent, or absent past its refund time, on a Base source.
    pub(crate) fn ending_settled(&self, network_id: &str, network: super::Network, old: &Value, node: &dyn super::Node, bases: &[&dyn super::Base]) -> Result<Option<bool>> {
        let settled = |spent: &Value| spent["spent"] == true && spent["depth"].as_u64().unwrap_or(0) >= intents_protocol::NPT_SETTLED_DEPTH;
        let read = |base: &dyn super::Base, data: Vec<u8>| -> Option<Vec<u8>> {
            let call = json!([{ "to": evm_htlc::hex(&evm_htlc::HTLC_ADDRESS), "data": evm_htlc::hex(&data) }, "latest"]);
            base.call("eth_call", call).ok()?.as_str().and_then(evm_htlc::parse_hex)
        };
        let evm_id = Self::planned_base_lock(old);
        if old["gives_npt"] == true {
            let Some(swap_id) = old["swap_id"].as_str() else { return Ok(Some(false)) };
            let Some((never_sent, inputs)) = self.lock_record(network_id, swap_id)? else { return Ok(Some(false)) };
            if never_sent {
                return Ok(Some(false));
            }
            let own = self.htlc_spent(network_id, Some(swap_id), None, 0, node)?;
            if settled(&own) {
                return Ok(Some(true));
            }
            // The user claimed the trader's Base lock: its `Claimed` log shows on a source.
            if let Some(id) = evm_id {
                let topic = evm_htlc::hex(&evm_htlc::keccak(b"Claimed(bytes32,bytes32)"));
                let from = old["evm_from_block"].as_u64().unwrap_or(0);
                let claimed = bases.iter().any(|base| {
                    let latest = base.call("eth_blockNumber", json!([])).ok().and_then(|v| u64::from_str_radix(v.as_str()?.trim_start_matches("0x"), 16).ok());
                    latest.is_some_and(|latest| {
                        evm_htlc::log_pages(from, latest).into_iter().any(|(start, end)| {
                            let filter = json!([{ "address": evm_htlc::hex(&evm_htlc::HTLC_ADDRESS), "topics": [topic, evm_htlc::hex(&id)], "fromBlock": format!("0x{start:x}"), "toBlock": format!("0x{end:x}") }]);
                            base.call("eth_getLogs", filter).ok().and_then(|logs| logs.as_array().map(|l| !l.is_empty())).unwrap_or(false)
                        })
                    })
                });
                if claimed {
                    return Ok(Some(true));
                }
            }
            // An input spent back counts only for a lock that is not on chain (a landed lock
            // spends its inputs itself).
            if own["found"] != false {
                return Ok(None);
            }
            let tip = super::view::tip_now(node)?;
            let wallet = self.load(network_id, network)?;
            let spent_back = wallet.iter().flat_map(|w| w.state().coins.iter()).any(|c| {
                inputs.contains(&c.index_set_hash.to_hex())
                    && c.spent_height.is_some_and(|h| tip.height.saturating_sub(h) + 1 >= intents_protocol::NPT_SETTLED_DEPTH)
            });
            return Ok(spent_back.then_some(true));
        }
        if old["lock_broadcast"] != true || old["lock_absent"] == true {
            return Ok(Some(false));
        }
        let note: light_core::swap::HtlcNote = serde_json::from_value(old["note"].clone())?;
        let claim = self.htlc_spent(network_id, None, Some(note), old["from_height"].as_u64().unwrap_or(0), node)?;
        if settled(&claim) && claim["by_claim"] == true {
            return Ok(Some(true));
        }
        let Some(id) = evm_id else { return Ok(None) };
        let refund_after = old["evm_refund_after"].as_u64().unwrap_or(u64::MAX);
        // Spent (refunded, or claimed by the trader); or never made and now never can be (absent
        // with Base's clock past its refund time: the contract takes no lock after it).
        let base_settled = bases.iter().any(|base| {
            let lock = read(*base, evm_htlc::locks(&id)).and_then(|r| evm_htlc::decode_lock(&r));
            let now = read(*base, evm_htlc::chain_time()).and_then(|r| evm_htlc::decode_chain_time(&r));
            match (lock, now) {
                (Some(lock), _) if lock.spent => true,
                (Some(lock), Some(now)) => lock.sender == [0; 20] && now >= refund_after,
                _ => false,
            }
        });
        Ok(base_settled.then_some(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::test_chain::{ChainNode, NETWORK, PHRASE};

    const NET: &str = "neptune-regtest";

    /// A Base source answering `locks(id)` with one lock state and `chainTime()` with a time.
    struct Base1 {
        sender: u8,
        spent: bool,
        now: u64,
    }

    impl super::super::Base for Base1 {
        fn call(&self, _method: &str, params: Value) -> Result<Value> {
            let data = params[0]["data"].as_str().unwrap();
            if data.starts_with(&evm_htlc::hex(&evm_htlc::chain_time())) {
                return Ok(json!(format!("0x{:064x}", self.now)));
            }
            let mut ret = vec![0u8; 7 * 32];
            ret[31] = self.sender;
            ret[32 + 31] = 1;
            ret[4 * 32 + 31] = u8::from(self.spent);
            ret[5 * 32 + 31] = 1;
            Ok(json!(evm_htlc::hex(&ret)))
        }
    }

    #[test]
    fn a_kept_swap_cannot_be_made_unreadable_or_moved_around_its_ending_check() {
        let old = json!({
            "id": "aa", "main_net": false, "gives_npt": true, "step": "refunding_npt", "line": "", "key": "k", "solver": "s",
            "intent": {}, "quote": {}, "accept": {}, "account": "ab", "swap_id": "aa", "claim_index": null, "note": {}, "from_height": 1,
            "neptune_refund_ms": 5, "evm_id": null, "evm_refund_after": null, "evm_from_block": null, "job": null, "accepted_at": 1,
        });
        let with = |field: &str, value: Value| {
            let mut new = old.clone();
            new[field] = value;
            keeps_commitments(&old, &new)
        };
        assert!(with("step", json!("claiming")).is_ok());
        assert!(with("step", json!("bogus")).is_err(), "a step the app could not read");
        assert!(with("step", Value::Null).is_err(), "a step dropped");
        assert!(with("gives_npt", json!(false)).is_err(), "the side flipped");
        assert!(with("main_net", json!(true)).is_err());
        assert!(with("step", json!("settling")).is_err(), "a solver step the app could not read");
        assert!(with("line", json!(0)).is_err(), "a field of another kind");
        assert!(with("accepted_at", Value::Null).is_err(), "a field the app needs");
        assert!(with("watched", json!(1)).is_err(), "a defaulted field of another kind");
        assert!(with("recovered", json!({ "lock": {}, "done": true })).is_err(), "a swap grafted into a found lock");
        assert!(with("step", json!("await_secret")).is_err(), "a step of the other side");
        assert!(with("id", json!("bb")).is_err(), "its key moved");
        let mut asked = old.clone();
        asked["asked_refund_ms"] = json!(5);
        let mut back = asked.clone();
        back["step"] = json!("quoted");
        assert!(keeps_commitments(&asked, &back).is_err(), "back past its lock");
        back["step"] = json!("accepted");
        assert!(keeps_commitments(&asked, &back).is_ok(), "the lock asked again from accepted");
        assert!(with("lock_absent", json!(true)).is_err(), "absent only as the swap ends");
        let mut ending = old.clone();
        (ending["step"], ending["lock_absent"]) = (json!("failed"), json!(true));
        assert!(keeps_commitments(&old, &ending).is_ok(), "as it ends (where the ending is checked)");
        let found = json!({ "recovered": { "lock": { "kind": "own", "swap_id": "aa" }, "done": true } });
        let mut undone = found.clone();
        undone["recovered"]["done"] = json!(false);
        assert!(keeps_commitments(&found, &undone).is_err());
    }

    #[test]
    fn an_open_swap_is_marked_finished_only_once_its_money_is_settled() {
        let node = ChainNode::new();
        node.mine(2);
        let root = std::env::temp_dir().join(format!("ending-{}-{}", std::process::id(), rand::random::<u32>()));
        let wallets = Wallets::new(Some(root.clone()));
        wallets.import(NET, NETWORK, PHRASE, 0, &node).unwrap();
        wallets.new_book(NET).unwrap();
        let none: &[&dyn super::super::Base] = &[];
        // Giving NPT: no lock made for the swap (or none asked): nothing at stake.
        assert!(wallets.ending_settled(NET, NETWORK, &json!({ "gives_npt": true, "swap_id": "aa11" }), &node, none).unwrap().is_some());
        assert!(wallets.ending_settled(NET, NETWORK, &json!({ "gives_npt": true }), &node, none).unwrap().is_some());
        // Getting NPT with no Base lock of the user's sent, or one that was not found: settled.
        assert!(wallets.ending_settled(NET, NETWORK, &json!({ "gives_npt": false, "lock_broadcast": false }), &node, none).unwrap().is_some());
        assert!(wallets.ending_settled(NET, NETWORK, &json!({ "gives_npt": false, "lock_broadcast": true, "lock_absent": true }), &node, none).unwrap().is_some());
        // A Base lock sent: settled only once a Base source shows it spent, or absent past its
        // refund time; an NPT note that is not on chain is no claim.
        let wallet = light_core::LightWallet::from_phrase(PHRASE, NETWORK).unwrap();
        let (_, hash_lock) = light_core::swap::new_secret();
        let mut note = light_core::swap::HtlcNote {
            hash_lock: light_core::swap::hex(&hash_lock),
            refund_after_ms: 1_900_000_000_000,
            claim_lock: wallet.swap_lock(1).to_hex(),
            refund_lock: wallet.swap_lock(0).to_hex(),
            amount: "5".into(),
            utxo: light_core::neptune_consensus::transaction::utxo::Utxo::new_native_currency(
                Default::default(),
                light_core::neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount::coins(5),
            ),
            sender_randomness: rand::random(),
            receiver_preimage: rand::random(),

            claim_to: None,
        };
        note.utxo = light_core::neptune_consensus::transaction::utxo::Utxo::new_native_currency(
            note.htlc().unwrap().program().hash(),
            light_core::neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount::coins(5),
        );
        // The user's Base lock as the swap's frozen terms give it (a made-up evm_id is ignored).
        use intents_protocol::{Accept, Amount, Asset, Chain, Decoded, DidKey, Intent, Quote};
        let signer = DidKey::new(ed25519_dalek::SigningKey::from_bytes(&[3; 32]).verifying_key());
        let eth = Asset { chain: Chain::Base, symbol: "ETH".into() };
        let intent = Intent { v: 4, id: "11".repeat(16), give: eth, give_amount: Amount::new(5), want: Asset::npt(), min_want_amount: Amount::new(1), expires_at: 9 };
        let quote = Quote {
            v: 4, intent: "22".repeat(32), want_amount: Amount::new(1), other_lock_secs: 7_200, neptune_lock_secs: 30_000,
            hash_lock: Some("33".repeat(32)), claim_key: "44".repeat(20), refund_key: "55".repeat(40), expires_at: 9, note_key: None, note_index: None, premium: Amount::new(0),
        };
        let accept = Accept { v: 4, quote: "66".repeat(32), hash_lock: None, claim_key: "77".repeat(40), refund_key: "88".repeat(20), note_key: Some("99".repeat(32)), claim_to: None };
        let decoded = |body: Value| json!({ "body": body, "signer": signer.to_string(), "digest": "aa".repeat(32) });
        let sent = json!({
            "gives_npt": false, "lock_broadcast": true, "note": note, "from_height": 1, "evm_id": evm_htlc::hex(&[7; 32]), "evm_refund_after": 1_000,
            "account": "88".repeat(20), "intent": decoded(json!(intent)), "quote": decoded(json!(quote)), "accept": decoded(json!(accept)),
        });
        let _ = Decoded::<Intent> { body: intent, signer, digest: String::new() };
        let planned = evm_htlc::lock_id(&[0x88; 20], &[0x44; 20], &[0; 20], 5, &[0x33; 32], 1_000);
        assert_eq!(Wallets::planned_base_lock(&sent), Some(planned), "from the frozen terms, not the record's evm_id");
        let open = Base1 { sender: 5, spent: false, now: 2_000 };
        let spent = Base1 { sender: 5, spent: true, now: 500 };
        let absent_early = Base1 { sender: 0, spent: false, now: 999 };
        let absent_late = Base1 { sender: 0, spent: false, now: 1_000 };
        assert!(wallets.ending_settled(NET, NETWORK, &sent, &node, &[&open]).unwrap().is_none(), "a Base lock still out");
        assert!(wallets.ending_settled(NET, NETWORK, &sent, &node, &[&spent]).unwrap().is_some());
        assert!(wallets.ending_settled(NET, NETWORK, &sent, &node, &[&absent_early]).unwrap().is_none(), "absent, but it may still land");
        assert!(wallets.ending_settled(NET, NETWORK, &sent, &node, &[&absent_late]).unwrap().is_some());
        assert!(wallets.ending_settled(NET, NETWORK, &sent, &node, none).unwrap().is_none(), "no Base source: not shown settled");
        fs::remove_dir_all(root).unwrap();
    }
}
