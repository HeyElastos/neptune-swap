//! Swaps found on chain after a restore: the seed was imported anew, or its swap file was
//! lost, so this app has no record of them. Each is finished from what the chains hold:
//!
//! - an NPT lock of this wallet's own is taken back at its refund time (unless the trader
//!   claimed it, which means that swap completed);
//! - an NPT lock made for this wallet is claimed with the secret its counterparty published
//!   on Base, and this wallet's own Base lock under the same hash lock is taken back if no
//!   one claimed it before its refund time.

use evm_htlc::{parse_word, Word};
use intents_protocol::NPT_SETTLED_DEPTH;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::evm_leg::{self, Account};
use crate::runtime;

/// A swap known only from the chain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Recovered {
    pub id: String,
    pub lock: Lock,
    pub line: String,
    pub done: bool,
    /// The provider job proving its claim or refund, and when that was asked.
    #[serde(default)]
    pub job: Option<String>,
    #[serde(default)]
    pub asked_at: Option<u64>,
    /// This wallet's Base lock under the same hash lock (its id and refund time), once found.
    #[serde(default)]
    pub evm_lock: Option<(String, u64)>,
    /// Whether that Base lock is settled: claimed by the trader or taken back.
    #[serde(default)]
    pub evm_settled: bool,
    /// Whether that Base lock was searched for, from before the NPT lock's time, with a
    /// Wallet account connected.
    #[serde(default)]
    pub evm_searched: bool,
    /// The Wallet account it was searched in.
    #[serde(default)]
    pub evm_searched_in: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Lock {
    /// This wallet gave the NPT.
    Own { swap_id: String, amount: String, refund_after_ms: u64, hash_lock: String },
    /// This wallet receives the NPT.
    Received { note: Value, claim_index: u64, from_height: u64 },
}

/// The swaps a finished `htlc_restore` reply names.
pub fn from_restore(reply: &Value) -> Vec<Recovered> {
    let new = |id: String, lock: Lock| Recovered { id, lock, line: "Found on the chain; finishing it.".into(), done: false, job: None, asked_at: None, evm_lock: None, evm_settled: false, evm_searched: false, evm_searched_in: None };
    let own = reply["own"].as_array().into_iter().flatten().filter_map(|o| {
        let swap_id = o["swap_id"].as_str()?.to_string();
        let lock = Lock::Own {
            swap_id: swap_id.clone(),
            amount: o["amount"].as_str().unwrap_or_default().to_string(),
            refund_after_ms: o["refund_after_ms"].as_u64()?,
            hash_lock: o["hash_lock"].as_str()?.to_string(),
        };
        Some(new(format!("e1{swap_id}"), lock))
    });
    let received = reply["received"].as_array().into_iter().flatten().filter_map(|r| {
        let hash = r["note"]["hash_lock"].as_str()?.get(..16)?.to_string();
        let lock = Lock::Received { note: r["note"].clone(), claim_index: r["claim_index"].as_u64()?, from_height: r["from_height"].as_u64().unwrap_or(1) };
        Some(new(format!("e2{hash}"), lock))
    });
    own.chain(received).collect()
}

/// What to do about an NPT lock, from `htlc_spent` and the clock.
#[derive(Debug, PartialEq)]
pub enum Next {
    Done(String),
    Wait(String),
    Ask,
}

/// Seconds before a claim or refund that has not landed is asked again.
const ASK_AGAIN_SECS: u64 = 20 * 60;

impl Recovered {
    fn hash_lock(&self) -> Option<Word> {
        let hex = match &self.lock {
            Lock::Own { hash_lock, .. } => hash_lock.as_str(),
            Lock::Received { note, .. } => note["hash_lock"].as_str()?,
        };
        parse_word(hex)
    }

    fn refund_after_ms(&self) -> u64 {
        match &self.lock {
            Lock::Own { refund_after_ms, .. } => *refund_after_ms,
            Lock::Received { note, .. } => note["refund_after_ms"].as_u64().unwrap_or(0),
        }
    }

    /// The NPT side, from `spent` (`htlc_spent`), the computer's clock (`now`, seconds) and
    /// whether the secret is known (a lock for this wallet).
    pub fn npt_next(&self, spent: &Value, now: u64, secret_known: bool) -> Next {
        let due = self.asked_at.is_none_or(|at| now >= at + ASK_AGAIN_SECS);
        let open_after = self.refund_after_ms();
        if spent["spent"] == true {
            let depth = spent["depth"].as_u64().unwrap_or(0);
            if depth < NPT_SETTLED_DEPTH {
                return Next::Wait(format!("A spend of this lock is in a block; waiting for confirmations ({depth}/{NPT_SETTLED_DEPTH})."));
            }
            let by_claim = spent["by_claim"] == true;
            return Next::Done(match (&self.lock, by_claim) {
                (Lock::Own { .. }, true) => "The trader claimed this NPT: that swap completed.".into(),
                (Lock::Own { .. }, false) => "This NPT is back in your wallet.".into(),
                (Lock::Received { .. }, true) => "This NPT is claimed into your wallet.".into(),
                (Lock::Received { .. }, false) => "The trader took this NPT back.".into(),
            });
        }
        match &self.lock {
            Lock::Own { .. } if now.saturating_mul(1000) < open_after => {
                Next::Wait(format!("Comes back to you after {}.", runtime::format_time(open_after)))
            }
            Lock::Own { .. } if due => Next::Ask,
            Lock::Own { .. } => Next::Wait("Taking this NPT back; waiting for the chain.".into()),
            Lock::Received { .. } if !secret_known => Next::Wait("Waiting for the trader's claim on Base, which gives the secret.".into()),
            // The claim stays open past the refund time (it races the trader's refund then):
            // still tried.
            Lock::Received { .. } if due => Next::Ask,
            Lock::Received { .. } => Next::Wait("Claiming this NPT; waiting for the chain.".into()),
        }
    }

    /// Whether this is the lock of a swap with `swap_id` (own) or hash lock `hash_hex`.
    pub fn is_for(&self, swap_id: Option<&str>, hash_hex: Option<String>) -> bool {
        match &self.lock {
            Lock::Own { swap_id: id, .. } => swap_id == Some(id.as_str()),
            Lock::Received { .. } => hash_hex.and_then(|h| parse_word(&h)).is_some_and(|h| Some(h) == self.hash_lock()),
        }
    }

    /// Whether everything of this swap is settled: for a lock this wallet received, also its
    /// own Base lock, settled or searched for with a Wallet account and not found.
    fn settled(&self, npt_done: bool) -> bool {
        npt_done && (matches!(self.lock, Lock::Own { .. }) || self.evm_settled || (self.evm_lock.is_none() && self.evm_searched))
    }
}

/// One pass over a recovered swap. `account` is the Wallet account (for this wallet's own
/// Base lock); `chain_now` is Base's clock.
pub async fn step(r: &mut Recovered, network: &str, token: &str, account: Option<&Account>, chain_now: Option<u64>, waiting: &dyn Fn(String)) -> Result<(), String> {
    let call = |op: &'static str, mut body: Value| async move {
        body["network"] = json!(network);
        runtime::provider(op, &body, token).await.map_err(|e| e.message)
    };
    if let Some(job) = r.job.clone() {
        match call("job_status", json!({ "job": job })).await {
            Ok(v) if v["state"] == "proving" => return Ok(()),
            Ok(v) if v["state"] == "failed" => {
                r.asked_at = None;
                r.line = format!("That did not go through ({}); trying again.", v["message"].as_str().unwrap_or("failed"));
            }
            _ => {}
        }
        r.job = None;
    }
    let hash_lock = r.hash_lock().ok_or("no hash lock")?;
    let base = evm_leg::BASE;
    // From before the swap began: the NPT lock refunds at most the longest lock after it was
    // made, and Base makes a block about every two seconds (a day more, to be sure).
    let now_secs = chain_now.unwrap_or(runtime::now_secs());
    let from_block = evm_leg::latest_block(base, token).await.map(|h| intents_protocol::base_search_from(h, now_secs, r.refund_after_ms() / 1000)).unwrap_or(1);

    // This wallet's own Base lock under the same hash lock (it received NPT): claimed by the
    // trader, or taken back from its refund time.
    if let (Lock::Received { .. }, Some(account)) = (&r.lock, account) {
        if r.evm_lock.is_none() {
            r.evm_lock = evm_leg::lock_by_hash(base, &account.address, &hash_lock, from_block, token).await?.map(|(id, at)| (evm_htlc::hex(&id), at));
            r.evm_searched = true;
            r.evm_searched_in = Some(evm_htlc::hex(&account.address));
        }
        if let (Some((id, refund_after)), false) = (r.evm_lock.clone(), r.evm_settled) {
            let id = parse_word(&id).ok_or("bad lock id")?;
            let view = evm_leg::lock_view(base, &id, token).await?;
            if view.spent {
                r.evm_settled = true;
            } else if chain_now.is_some_and(|now| now >= refund_after) {
                let tx = evm_leg::refund_tx(&id, "your Base lock");
                evm_leg::send(base, account, &tx, token, waiting).await?;
            }
        }
    }

    let spent = match &r.lock {
        Lock::Own { swap_id, .. } => call("htlc_spent", json!({ "swap_id": swap_id })).await?,
        Lock::Received { note, from_height, .. } => call("htlc_spent", json!({ "note": note, "from_height": from_height })).await?,
    };
    let secret = match &r.lock {
        Lock::Received { .. } if spent["spent"] != true => evm_leg::secret_by_hash(base, &hash_lock, from_block, token).await?,
        _ => None,
    };
    let now = runtime::now_secs();
    match r.npt_next(&spent, now, secret.is_some()) {
        Next::Done(line) => {
            r.done = r.settled(true);
            // Only the account connected was searched: one in another account is named as not
            // looked at.
            r.line = match (&r.evm_lock, &r.evm_searched_in) {
                (None, Some(account)) if r.done && matches!(r.lock, Lock::Received { .. }) => {
                    format!("{line} No Base lock of this swap in Wallet account {account}; if you locked from another account, connect it and open this app again.")
                }
                _ => line,
            };
        }
        Next::Wait(line) => r.line = line,
        Next::Ask => {
            let reply = match (&r.lock, secret) {
                (Lock::Own { swap_id, refund_after_ms, .. }, _) => {
                    call("htlc_refund", json!({ "swap_id": swap_id, "fee": intents_protocol::npt_refund_fee(now * 1000, *refund_after_ms), "background": true })).await?
                }
                (Lock::Received { note, claim_index, from_height }, Some(secret)) => {
                    let body = json!({ "note": note, "preimage": &evm_htlc::hex(&secret)[2..], "claim_index": claim_index, "fee": intents_protocol::npt_claim_fee(now * 1000, note["refund_after_ms"].as_u64().unwrap_or(0)), "from_height": from_height, "background": true });
                    call("htlc_claim", body).await?
                }
                (Lock::Received { .. }, None) => return Ok(()),
            };
            r.job = reply["job"].as_str().map(str::to_string);
            r.asked_at = Some(now);
            r.line = "Sent; waiting for the chain.".into();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply() -> Value {
        json!({
            "done": true,
            "own": [{ "swap_id": "aa11", "amount": "2", "refund_after_ms": 5_000_000, "hash_lock": "11".repeat(32) }],
            "received": [{ "note": { "hash_lock": "22".repeat(32), "refund_after_ms": 9_000_000 }, "claim_index": 4, "from_height": 7 }],
        })
    }

    #[test]
    fn a_restore_reply_becomes_swaps_to_finish() {
        let found = from_restore(&reply());
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id, "e1aa11");
        assert!(matches!(&found[1].lock, Lock::Received { claim_index: 4, from_height: 7, .. }));
        assert_eq!(found[1].id, format!("e2{}", "2".repeat(16)));
    }

    #[test]
    fn an_own_lock_comes_back_at_its_time_and_a_lock_for_us_is_claimed_with_the_secret() {
        let found = from_restore(&reply());
        let (own, received) = (&found[0], &found[1]);
        let unspent = json!({ "found": true, "spent": false });
        assert!(matches!(own.npt_next(&unspent, 4_999, false), Next::Wait(_)), "not before its refund time");
        assert_eq!(own.npt_next(&unspent, 5_000, false), Next::Ask);
        let asked = Recovered { asked_at: Some(5_000), ..own.clone() };
        assert!(matches!(asked.npt_next(&unspent, 5_000 + ASK_AGAIN_SECS - 1, false), Next::Wait(_)), "asked once a while");
        assert_eq!(asked.npt_next(&unspent, 5_000 + ASK_AGAIN_SECS, false), Next::Ask);
        let shallow = json!({ "spent": true, "by_claim": true, "depth": 1 });
        assert!(matches!(own.npt_next(&shallow, 6_000, false), Next::Wait(_)));
        let claimed = json!({ "spent": true, "by_claim": true, "depth": NPT_SETTLED_DEPTH });
        assert!(matches!(own.npt_next(&claimed, 6_000, false), Next::Done(line) if line.contains("completed")));

        assert!(matches!(received.npt_next(&unspent, 100, false), Next::Wait(line) if line.contains("secret")));
        assert_eq!(received.npt_next(&unspent, 100, true), Next::Ask);
        assert_eq!(received.npt_next(&unspent, 9_000, true), Next::Ask, "past the refund time the claim is still tried");
        // Done only once its own Base lock is settled too, or was searched for and not found.
        assert!(!received.settled(true), "never searched (no Wallet account yet)");
        assert!(Recovered { evm_searched: true, ..received.clone() }.settled(true));
        let with_lock = Recovered { evm_lock: Some(("0x01".into(), 1)), evm_searched: true, ..received.clone() };
        assert!(!with_lock.settled(true));
        assert!(Recovered { evm_settled: true, ..with_lock }.settled(true));
    }
}
