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

    pub fn swap_list(&self, network_id: &str) -> Result<Value> {
        Ok(json!({ "swaps": self.journal(network_id)? }))
    }
}

/// A record may move on, never back past what its swap committed to: the terms and keys it was
/// made with, a lock asked for or sent, a secret revealed. A page holding the launch token
/// cannot make the app forget a swap that may hold funds.
fn keeps_commitments(old: &Value, new: &Value) -> Result<()> {
    const FIXED_ONCE_SET: [&str; 7] = ["key", "intent", "quote", "accept", "account", "swap_id", "claim_index"];
    for field in FIXED_ONCE_SET {
        if !old[field].is_null() {
            ensure!(new[field] == old[field], "a kept swap's {field} cannot change");
        }
    }
    for flag in ["lock_broadcast", "lock_absent"] {
        ensure!(old[flag] != true || new[flag] == true, "a kept swap's {flag} cannot be undone");
    }
    // A claim asked for may be undone only while it was never broadcast (declined in Wallet).
    ensure!(old["claim_sent"] != true || new["claim_sent"] == true || old["claim_hash"].is_null(), "a kept swap's claim_sent cannot be undone");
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
    }
    Ok(())
}
