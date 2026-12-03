//! Swap locks found on chain after a restore (the solver's data folder, or its swap file, was
//! lost): no deal records them. Each is finished from what the chains hold:
//!
//! - an NPT lock the solver gave is taken back at its refund time (unless the user claimed
//!   it, which means that swap completed);
//! - an NPT lock made for the solver is claimed with the secret the user's claim of the
//!   solver's EVM lock (same hash lock) published, and that EVM lock is taken back if no one
//!   claimed it before its refund time.

use anyhow::{Context, Result};
use evm_htlc::{hex, parse_word, Word, HTLC_ADDRESS};
use intents_protocol::NPT_SETTLED_DEPTH;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::deal::{lock_view, now_secs, Chains};
use crate::neptune::Provider;

/// Seconds before a claim or refund that has not landed is asked again.
const ASK_AGAIN_SECS: u64 = 20 * 60;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Recovered {
    pub id: String,
    pub lock: Lock,
    pub line: String,
    pub done: bool,
    #[serde(default)]
    pub asked_at: Option<u64>,
    /// The solver's EVM lock under the same hash lock (its id and refund time), once found.
    #[serde(default)]
    pub evm_lock: Option<(String, u64)>,
    #[serde(default)]
    pub evm_settled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Lock {
    Own { swap_id: String, refund_after_ms: u64 },
    Received { note: Value, claim_index: u64, from_height: u64 },
}

/// One step of the provider's restore when the wallet has no swap file: `None` while it has
/// not reached the tip (asked again on the next pass, so open deals are driven meanwhile),
/// else the locks it found (none when there was nothing to restore).
pub fn restore_step(neptune: &Provider) -> Result<Option<Vec<Recovered>>> {
    let status = neptune.call("wallet_status", json!({}))?;
    if status["wallet"] != true || status["swap_file"] != false {
        return Ok(Some(vec![]));
    }
    // The solver's locks for it are sealed to its one key: no per-swap note keys to try.
    let reply = neptune.call("htlc_restore", json!({ "search_keys": 0 }))?;
    if reply["done"] != true {
        println!("no swap file: restoring this wallet's swap locks, block {} of {}", reply["at"], reply["tip"]);
        return Ok(None);
    }
    let found = from_restore(&reply);
    println!("  {} swap lock(s) found", found.len());
    Ok(Some(found))
}

/// The swaps a finished `htlc_restore` reply names.
pub fn from_restore(reply: &Value) -> Vec<Recovered> {
    let new = |id: String, lock: Lock| Recovered { id, lock, line: "found on chain".into(), done: false, asked_at: None, evm_lock: None, evm_settled: false };
    let own = reply["own"].as_array().into_iter().flatten().filter_map(|o| {
        let swap_id = o["swap_id"].as_str()?.to_string();
        Some(new(format!("e1{swap_id}"), Lock::Own { swap_id, refund_after_ms: o["refund_after_ms"].as_u64()? }))
    });
    let received = reply["received"].as_array().into_iter().flatten().filter_map(|r| {
        let hash = r["note"]["hash_lock"].as_str()?.get(..16)?.to_string();
        let lock = Lock::Received { note: r["note"].clone(), claim_index: r["claim_index"].as_u64()?, from_height: r["from_height"].as_u64().unwrap_or(1) };
        Some(new(format!("e2{hash}"), lock))
    });
    own.chain(received).collect()
}

/// The recovered swaps kept in the journal.
pub fn load(neptune: &Provider) -> Vec<Recovered> {
    let Ok(list) = neptune.call("swap_list", json!({})) else { return vec![] };
    list["swaps"].as_object().into_iter().flatten().filter_map(|(_, r)| serde_json::from_value(r.get("recovered")?.clone()).ok()).collect()
}

impl Recovered {
    pub fn save(&self, c: &Chains) -> Result<()> {
        c.neptune.call("swap_save", json!({ "id": self.id, "record": { "recovered": self } }))?;
        Ok(())
    }

    fn hash_lock(note: &Value) -> Result<Word> {
        note["hash_lock"].as_str().and_then(parse_word).context("no hash lock")
    }

    /// One pass.
    pub fn poll(&mut self, c: &Chains) -> Result<()> {
        let now = now_secs();
        let due = self.asked_at.is_none_or(|at| now >= at + ASK_AGAIN_SECS);
        match self.lock.clone() {
            Lock::Own { swap_id, refund_after_ms } => {
                let spent = c.neptune.call("htlc_spent", json!({ "swap_id": swap_id }))?;
                if self.settled_npt(&spent) {
                    self.done = true;
                } else if spent["spent"] != true && now * 1000 >= refund_after_ms && due {
                    c.neptune.call("htlc_refund", json!({ "swap_id": swap_id, "fee": intents_protocol::npt_refund_fee(now * 1000, refund_after_ms) }))?;
                    self.asked_at = Some(now);
                    self.line = "NPT refund submitted".into();
                }
            }
            Lock::Received { note, claim_index, from_height } => {
                let hash_lock = Self::hash_lock(&note)?;
                let from = intents_protocol::base_search_from(c.evm.block_number()?, c.evm.now()?, note["refund_after_ms"].as_u64().unwrap_or(0) / 1000);
                // The solver's own EVM lock under this hash lock: the user's claim of it gives
                // the secret; unclaimed, it is taken back from its refund time.
                if self.evm_lock.is_none() {
                    let mut who = [0u8; 32];
                    who[12..].copy_from_slice(&c.wallet.address);
                    let topic = hex(&evm_htlc::keccak(b"Locked(bytes32,address,address,address,uint256,bytes32,uint64)"));
                    let logs = c.evm.logs_where(&HTLC_ADDRESS, json!([topic, Value::Null, hex(&who)]), from)?;
                    self.evm_lock = logs.iter().find_map(|l| {
                        let (hash, refund) = (l.data.get(64..96)?, l.data.get(120..128)?);
                        if l.address != HTLC_ADDRESS || hash != hash_lock {
                            return None;
                        }
                        Some((hex(l.topics.get(1)?), u64::from_be_bytes(refund.try_into().ok()?)))
                    });
                }
                let mut secret = None;
                if let Some((id, refund_after)) = self.evm_lock.clone() {
                    let id = parse_word(&id).context("lock id")?;
                    let claimed = c.evm.logs(&HTLC_ADDRESS, &evm_htlc::keccak(b"Claimed(bytes32,bytes32)"), &id, from)?;
                    secret = claimed.iter().find_map(|l| evm_htlc::claimed_secret(&l.as_log(), &HTLC_ADDRESS, &id, &hash_lock));
                    let view = lock_view(c.evm, &id)?;
                    if view.spent {
                        self.evm_settled = true;
                    } else if c.evm.now()? >= refund_after {
                        c.evm.send(c.wallet, &HTLC_ADDRESS, 0, evm_htlc::refund(&id))?;
                        self.line = "our EVM lock was not claimed; taken back".into();
                    }
                }
                let spent = c.neptune.call("htlc_spent", json!({ "note": note, "from_height": from_height }))?;
                if self.settled_npt(&spent) {
                    self.done = self.evm_lock.is_none() || self.evm_settled;
                } else if let (Some(secret), true, false) = (secret, due, spent["spent"] == true) {
                    // The claim stays open past the refund time (it races the user's refund
                    // then): still tried.
                    let body = json!({ "note": note, "preimage": &hex(&secret)[2..], "claim_index": claim_index, "fee": intents_protocol::npt_claim_fee(now * 1000, note["refund_after_ms"].as_u64().unwrap_or(0)), "from_height": from_height });
                    c.neptune.call("htlc_claim", body)?;
                    self.asked_at = Some(now);
                    self.line = "NPT claim submitted".into();
                }
            }
        }
        Ok(())
    }

    fn settled_npt(&mut self, spent: &Value) -> bool {
        if spent["spent"] != true {
            return false;
        }
        let depth = spent["depth"].as_u64().unwrap_or(0);
        if depth < NPT_SETTLED_DEPTH {
            self.line = "the NPT spend is in a block; waiting for it to settle".into();
            return false;
        }
        self.line = match (&self.lock, spent["by_claim"] == true) {
            (Lock::Own { .. }, true) => "the user claimed the NPT: that swap completed",
            (Lock::Own { .. }, false) => "NPT refunded (on chain)",
            (Lock::Received { .. }, true) => "NPT claimed (on chain)",
            (Lock::Received { .. }, false) => "the user took the NPT back",
        }
        .into();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_reply_becomes_locks_to_finish() {
        let reply = json!({
            "done": true,
            "own": [{ "swap_id": "aa11", "refund_after_ms": 5 }],
            "received": [{ "note": { "hash_lock": "22".repeat(32) }, "claim_index": 4, "from_height": 7 }],
        });
        let found = from_restore(&reply);
        assert_eq!(found.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["e1aa11", &format!("e2{}", "2".repeat(16))]);
        let back: Recovered = serde_json::from_value(json!(found[1])).unwrap();
        assert_eq!(back, found[1]);
    }
}
