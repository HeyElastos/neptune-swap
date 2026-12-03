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
/// The steps an app swap or a solver deal can be in: a record names one of them, or none.
const STEPS: [&str; 22] = [
    "asked", "quoted", "accepted", "locking_npt", "await_evm_lock", "check_evm_lock", "claiming", "await_npt_lock", "check_npt_lock",
    "locking_evm", "await_secret", "claiming_npt", "refunding_npt", "refunding_evm", "await_npt", "await_claim", "await_evm", "claim_evm",
    "settling", "done", "failed", "",
];

fn keeps_commitments(old: &Value, new: &Value) -> Result<()> {
    const FIXED_ONCE_SET: [&str; 9] = ["key", "intent", "quote", "accept", "account", "swap_id", "claim_index", "gives_npt", "main_net"];
    // A step is one the app or the solver knows, and a record that had one keeps one: a record
    // the app cannot read would be one it stops driving.
    if !old["step"].is_null() || !new["step"].is_null() {
        let step = new["step"].as_str().unwrap_or("");
        ensure!(!step.is_empty() && STEPS.contains(&step), "a kept swap's step must be a known one");
    }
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
    /// Whether the money of an app's open swap `old` (a record with `gives_npt`) is settled on
    /// chain, so the swap may be marked finished: what a page holding the launch token cannot
    /// fake (the review's NS-a908f0-18). Giving NPT: its own lock never went out, or is spent
    /// three blocks deep, or one of its inputs is spent back that deep. Getting NPT: no Base lock
    /// of the user's went out (or none was found), or its NPT claim is three deep, or its Base
    /// lock is spent (refunded, or claimed by the trader) on a Base source.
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

    pub(crate) fn ending_settled(&self, network_id: &str, network: super::Network, old: &Value, node: &dyn super::Node, bases: &[&dyn super::Base]) -> Result<bool> {
        let settled = |spent: &Value| spent["spent"] == true && spent["depth"].as_u64().unwrap_or(0) >= intents_protocol::NPT_SETTLED_DEPTH;
        if old["gives_npt"] == true {
            let Some(swap_id) = old["swap_id"].as_str() else { return Ok(true) };
            let Some((never_sent, inputs)) = self.lock_record(network_id, swap_id)? else { return Ok(true) };
            if never_sent || settled(&self.htlc_spent(network_id, Some(swap_id), None, 0, node)?) {
                return Ok(true);
            }
            let tip = super::view::tip_now(node)?;
            let wallet = self.load(network_id, network)?;
            let spent_back = wallet.iter().flat_map(|w| w.state().coins.iter()).any(|c| {
                inputs.contains(&c.index_set_hash.to_hex())
                    && c.spent_height.is_some_and(|h| tip.height.saturating_sub(h) + 1 >= intents_protocol::NPT_SETTLED_DEPTH)
            });
            return Ok(spent_back);
        }
        if old["lock_broadcast"] != true || old["lock_absent"] == true {
            return Ok(true);
        }
        let note: light_core::swap::HtlcNote = serde_json::from_value(old["note"].clone())?;
        let claim = self.htlc_spent(network_id, None, Some(note), old["from_height"].as_u64().unwrap_or(0), node)?;
        if settled(&claim) && claim["by_claim"] == true {
            return Ok(true);
        }
        let Some(id) = old["evm_id"].as_str().and_then(evm_htlc::parse_word) else { return Ok(false) };
        let refund_after = old["evm_refund_after"].as_u64().unwrap_or(u64::MAX);
        let read = |base: &dyn super::Base, data: Vec<u8>| -> Option<Vec<u8>> {
            let call = json!([{ "to": evm_htlc::hex(&evm_htlc::HTLC_ADDRESS), "data": evm_htlc::hex(&data) }, "latest"]);
            base.call("eth_call", call).ok()?.as_str().and_then(evm_htlc::parse_hex)
        };
        // Spent (refunded, or claimed by the trader); or never made and now never can be (absent
        // with Base's clock past its refund time: the contract takes no lock after it).
        Ok(bases.iter().any(|base| {
            let lock = read(*base, evm_htlc::locks(&id)).and_then(|r| evm_htlc::decode_lock(&r));
            let now = read(*base, evm_htlc::chain_time()).and_then(|r| evm_htlc::decode_chain_time(&r));
            match (lock, now) {
                (Some(lock), _) if lock.spent => true,
                (Some(lock), Some(now)) => lock.sender == [0; 20] && now >= refund_after,
                _ => false,
            }
        }))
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
        let old = json!({ "step": "refunding_npt", "gives_npt": true, "swap_id": "aa", "main_net": false });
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
        assert!(wallets.ending_settled(NET, NETWORK, &json!({ "gives_npt": true, "swap_id": "aa11" }), &node, none).unwrap());
        assert!(wallets.ending_settled(NET, NETWORK, &json!({ "gives_npt": true }), &node, none).unwrap());
        // Getting NPT with no Base lock of the user's sent, or one that was not found: settled.
        assert!(wallets.ending_settled(NET, NETWORK, &json!({ "gives_npt": false, "lock_broadcast": false }), &node, none).unwrap());
        assert!(wallets.ending_settled(NET, NETWORK, &json!({ "gives_npt": false, "lock_broadcast": true, "lock_absent": true }), &node, none).unwrap());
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
        };
        note.utxo = light_core::neptune_consensus::transaction::utxo::Utxo::new_native_currency(
            note.htlc().unwrap().program().hash(),
            light_core::neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount::coins(5),
        );
        let sent = json!({ "gives_npt": false, "lock_broadcast": true, "note": note, "from_height": 1, "evm_id": evm_htlc::hex(&[7; 32]), "evm_refund_after": 1_000 });
        let open = Base1 { sender: 5, spent: false, now: 2_000 };
        let spent = Base1 { sender: 5, spent: true, now: 500 };
        let absent_early = Base1 { sender: 0, spent: false, now: 999 };
        let absent_late = Base1 { sender: 0, spent: false, now: 1_000 };
        assert!(!wallets.ending_settled(NET, NETWORK, &sent, &node, &[&open]).unwrap(), "a Base lock still out");
        assert!(wallets.ending_settled(NET, NETWORK, &sent, &node, &[&spent]).unwrap());
        assert!(!wallets.ending_settled(NET, NETWORK, &sent, &node, &[&absent_early]).unwrap(), "absent, but it may still land");
        assert!(wallets.ending_settled(NET, NETWORK, &sent, &node, &[&absent_late]).unwrap());
        assert!(!wallets.ending_settled(NET, NETWORK, &sent, &node, none).unwrap(), "no Base source: not shown settled");
        fs::remove_dir_all(root).unwrap();
    }
}
