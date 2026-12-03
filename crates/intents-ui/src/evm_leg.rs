//! The swap's leg on an EVM chain (Base), through elastOS Wallet's app bridge: the capsule
//! builds the calldata and checks what it reads from the chain; Wallet holds the key, shows
//! each transaction and asks the user to approve it (passkey, MetaMask, as set up there).
//!
//! Nothing here trusts a message: a counterparty's lock is read from the chain itself, only
//! in the one swap contract (`evm_htlc::HTLC_ADDRESS`, fixed by its creation code, never
//! taken from a message), and checked against the agreed terms and the Neptune lock's refund
//! time before anything is locked or revealed.

// The swap flow that drives these steps comes next (PLAN.md, "EVM leg"); until then only
// the Wallet connection uses this module.
#![allow(dead_code)]

use evm_htlc::{decode_lock, hex, log_pages, parse_address, parse_hex, parse_word, Address, LockView, Word, HTLC_ADDRESS};
use intents_protocol::{asset_row, may_reveal, Chain};
use serde_json::{json, Value};

use crate::runtime;

/// The Wallet bridge's name for Base, the EVM chain elastOS Wallet pays on.
pub const BASE: &str = "eip155:8453";

/// The same chain read from the host's second source: every read function takes it in place
/// of the namespace. Decisions that reveal, refund or end a swap check one source against the
/// other. Never a namespace to send a transaction on.
pub fn second(namespace: &str) -> String {
    format!("{namespace}#second")
}

/// The bridge's chain namespace for `chain`, if Wallet can pay there.
pub fn namespace(chain: Chain) -> Option<&'static str> {
    match chain {
        Chain::Base => Some(BASE),
        _ => None,
    }
}

/// The account elastOS Wallet disclosed for this page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub address: Address,
}

/// One transaction for Wallet to show and the user to approve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tx {
    pub to: Address,
    /// Native coin sent with the call, in wei.
    pub value: u128,
    pub data: Vec<u8>,
    /// A gas limit named with the transaction. Wallet then makes no estimate, so the data
    /// reaches no endpoint before it is approved: a claim's data is the secret.
    pub gas: Option<u64>,
    /// What the user is approving, in words.
    pub what: String,
}

/// Gas named for a claim: well above what the swap contract's claim uses with a token.
pub const CLAIM_GAS: u64 = 200_000;

/// The contract an `evm_locked` message names must be the swap contract itself. Any other
/// address is refused, even one holding the same code: its creation code could have
/// written fake locks into its storage.
pub fn check_named_contract(named_hex: &str) -> Result<(), String> {
    match parse_address(named_hex) {
        Some(a) if a == HTLC_ADDRESS => Ok(()),
        _ => Err("The trader named another contract than the swap contract.".into()),
    }
}

/// The token contract of `symbol` on `chain`: None for the chain's native coin.
pub fn token_of(chain: Chain, symbol: &str) -> Result<Option<Address>, String> {
    let (_, token) = asset_row(chain, symbol).ok_or(format!("{symbol} is not listed on this chain"))?;
    token.map(|t| parse_address(t).ok_or("bad token address".to_string())).transpose()
}

/// The transactions that lock `amount` for `receiver`: one call with the coin as value, or
/// an exact approval of the token followed by the lock.
pub fn lock_txs(token: Option<Address>, amount: u128, receiver: &Address, hash_lock: &Word, refund_after: u64, label: &str) -> Vec<Tx> {
    let contract = &HTLC_ADDRESS;
    match token {
        None => vec![Tx { to: *contract, value: amount, data: evm_htlc::lock(receiver, hash_lock, refund_after), gas: None, what: format!("Lock {label} for the swap") }],
        Some(token) => vec![
            Tx { to: token, value: 0, data: evm_htlc::approve(contract, amount), gas: None, what: format!("Allow the swap contract to take exactly {label}") },
            Tx { to: *contract, value: 0, data: evm_htlc::lock_token(&token, amount, receiver, hash_lock, refund_after), gas: None, what: format!("Lock {label} for the swap") },
        ],
    }
}

pub fn claim_tx(id: &Word, secret: &Word, label: &str) -> Tx {
    Tx { to: HTLC_ADDRESS, value: 0, data: evm_htlc::claim(id, secret), gas: Some(CLAIM_GAS), what: format!("Claim {label}") }
}

/// Posts `premium` (wei) for the lock `id`, which must be made by `lock_by` (docs/premium.md).
pub fn post_premium_tx(id: &Word, premium: u128, lock_by: u64) -> Tx {
    Tx { to: HTLC_ADDRESS, value: premium, data: evm_htlc::post_premium(id, lock_by), gas: None, what: "Post the swap premium".into() }
}

/// Takes `poster`'s unbound premium for the lock `id` back to it.
pub fn premium_back_tx(id: &Word, poster: &Address) -> Tx {
    Tx { to: HTLC_ADDRESS, value: 0, data: evm_htlc::premium_back(id, poster), gas: None, what: "Take back the swap premium".into() }
}

pub fn refund_tx(id: &Word, label: &str) -> Tx {
    Tx { to: HTLC_ADDRESS, value: 0, data: evm_htlc::refund(id), gas: None, what: format!("Take back {label}") }
}

/// What a counterparty's lock must be, from the agreed terms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected {
    pub sender: Address,
    pub receiver: Address,
    /// Zero for the native coin.
    pub token: Address,
    pub amount: u128,
    pub hash_lock: Word,
}

/// Checks a lock read from the chain: the terms, unspent, a refund that comes the chain's gap
/// before the Neptune refund (`neptune_refund_at`, read from the Neptune lock script), and
/// still time to claim it safely. Errors are sentences for the person.
pub fn check_lock(view: &LockView, want: &Expected, chain: Chain, neptune_refund_at: u64, now: u64) -> Result<(), String> {
    let checks = [
        (view.sender == want.sender, "The lock is not from the trader that quoted."),
        (view.receiver == want.receiver, "The lock is not for your Wallet account."),
        (view.token == want.token, "The lock holds another token."),
        (view.amount == want.amount, "The lock holds another amount than agreed."),
        (view.hash_lock == want.hash_lock, "The lock is under another secret."),
        (!view.spent, "The lock is already spent."),
        (view.refund_after.saturating_add(chain.gap_secs()) <= neptune_refund_at, "The lock refunds too late for the Neptune side."),
        (may_reveal(chain, view.refund_after, now), "Too little time is left to claim safely."),
    ];
    match checks.iter().find(|(ok, _)| !ok) {
        Some((_, why)) => Err(why.to_string()),
        None => Ok(()),
    }
}

/// A receipt's outcome: None while it is not mined, then whether it succeeded.
pub fn receipt_ok(receipt: &Value) -> Option<bool> {
    match receipt["status"].as_str()? {
        "0x1" => Some(true),
        _ => Some(false),
    }
}

/// The secret a `Claimed` log in `logs` (as `eth_getLogs` returns them) published for `id`,
/// only if it opens `hash_lock`.
pub fn secret_from_logs(logs: &Value, contract: &Address, id: &Word, hash_lock: &Word) -> Option<Word> {
    logs.as_array()?.iter().find_map(|log| {
        let address = parse_address(log["address"].as_str()?)?;
        let topics: Vec<Word> = log["topics"].as_array()?.iter().map(|t| parse_word(t.as_str()?)).collect::<Option<_>>()?;
        let data = parse_hex(log["data"].as_str()?)?;
        evm_htlc::claimed_secret(&evm_htlc::Log { address: &address, topics: &topics, data: &data }, contract, id, hash_lock)
    })
}

// --- through the Wallet bridge ------------------------------------------------

/// A mined transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    pub hash: String,
    pub block: u64,
}

/// A JSON-RPC quantity ("0x1a").
pub fn quantity(v: &Value) -> Option<u64> {
    u64::from_str_radix(v.as_str()?.strip_prefix("0x")?, 16).ok()
}

/// The chain's latest block number.
pub async fn latest_block(namespace: &str, token: &str) -> Result<u64, String> {
    let n = quantity(&read(namespace, "eth_blockNumber", json!([]), token).await?).ok_or("Chain read: no height")?;
    plausible(namespace, Some(n), None, runtime::now_secs())?;
    Ok(n)
}

/// Blocks and seconds a source's answer may move ahead of the last one it gave, on top of one
/// a second (Base makes one every 2 s).
const AHEAD_SLACK: u64 = 3_600;

thread_local! {
    /// Per source: the highest block number and chain time seen, and when (this computer's
    /// clock, seconds).
    static SEEN: std::cell::RefCell<std::collections::HashMap<String, (u64, u64, u64)>> = Default::default();
}

/// Refuses a block number or chain time past the type's range, or further ahead of what the
/// same source said before than the time since allows (an error, or a lie that would stretch a
/// search or move a deadline); keeps the highest seen.
fn plausible(namespace: &str, block: Option<u64>, time: Option<u64>, now: u64) -> Result<(), String> {
    if block.is_some_and(|b| b >= 1 << 40) || time.is_some_and(|t| t >= 1 << 40) {
        return Err("Chain read: an implausible number from the source.".into());
    }
    SEEN.with(|seen| {
        let mut seen = seen.borrow_mut();
        let (last_block, last_time, at) = seen.get(namespace).copied().unwrap_or((0, 0, now));
        let room = now.saturating_sub(at).saturating_add(AHEAD_SLACK);
        if block.is_some_and(|b| last_block != 0 && b > last_block.saturating_add(room)) || time.is_some_and(|t| last_time != 0 && t > last_time.saturating_add(room)) {
            return Err("Chain read: the source jumped implausibly far ahead; reading again.".to_string());
        }
        let (b, t) = (block.unwrap_or(0).max(last_block), time.unwrap_or(0).max(last_time));
        if b > last_block || t > last_time {
            seen.insert(namespace.to_string(), (b, t, now));
        }
        Ok(())
    })
}

const BRIDGE: &str = "/api/apps/browser/wallet";

/// Percent-encodes a query value.
fn escape(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Waits for the user's answer to a Wallet approval (up to ten minutes) and returns the
/// completed status.
pub async fn wait_approval(request_id: &str, token: &str) -> Result<Value, String> {
    let (page_url, origin) = runtime::page_and_origin();
    let path = format!("{BRIDGE}/approvals/{request_id}?page_url={}&origin={}", escape(&page_url), escape(&origin));
    for _ in 0..300 {
        runtime::sleep_ms(2_000).await;
        match runtime::gateway("GET", &path, None, token).await {
            Ok(status) if status["status"] == "completed" => return Ok(status),
            Ok(status) if matches!(status["status"].as_str(), Some("pending" | "approved")) => continue,
            Ok(status) => return Err(format!("elastOS Wallet: the request was {}.", status["status"].as_str().unwrap_or("not approved"))),
            Err(e) => return Err(format!("elastOS Wallet: {}", e.message)),
        }
    }
    Err("elastOS Wallet: no answer within ten minutes.".into())
}

/// A typed chain read through the bridge (the Runtime's chain provider answers it).
pub async fn read(namespace: &str, method: &str, params: Value, token: &str) -> Result<Value, String> {
    let (page_url, origin) = runtime::page_and_origin();
    let (namespace, second) = match namespace.split_once('#') {
        Some((ns, "second")) => (ns, true),
        _ => (namespace, false),
    };
    let mut body = json!({ "method": method, "params": params, "chain_namespace": namespace, "page_url": page_url, "origin": origin });
    if second {
        body["source"] = json!("second");
    }
    let reply = runtime::gateway("POST", &format!("{BRIDGE}/read"), Some(&body), token).await.map_err(|e| format!("Chain read: {}", e.message))?;
    Ok(reply["result"].clone())
}

/// Swaps run only against a local test chain until an independent audit: a public Base (main
/// net or its test net) has tens of millions of blocks, a local chain a few thousand.
pub const TEST_CHAIN_MAX_HEIGHT: u64 = 1_000_000;

/// Refuses a public chain: with test NPT on one side and real coins on the other, a swap
/// could cost real money.
pub async fn require_test_chain(namespace: &str, token: &str) -> Result<(), String> {
    if latest_block(namespace, token).await? < TEST_CHAIN_MAX_HEIGHT {
        Ok(())
    } else {
        Err("Swaps run on local test chains only until an independent audit. This chain is a public one: nothing was sent.".into())
    }
}

/// Checks that the swap contract is deployed on this chain (anyone may deploy it, and the
/// address fixes what it is).
pub async fn check_contract(namespace: &str, token: &str) -> Result<(), String> {
    let code = read(namespace, "eth_getCode", json!([hex(&HTLC_ADDRESS), "latest"]), token).await?;
    let code = code.as_str().and_then(parse_hex).ok_or("Chain read: no code")?;
    if evm_htlc::is_htlc_code(&code) {
        Ok(())
    } else {
        Err("The swap contract is not deployed on this chain yet.".into())
    }
}

/// Base's own clock, as the swap contract reads it (`chainTime()`): every Base deadline is
/// checked against this, never against the computer's clock.
pub async fn chain_time(namespace: &str, token: &str) -> Result<u64, String> {
    let ret = read(namespace, "eth_call", json!([{ "to": hex(&HTLC_ADDRESS), "data": hex(&evm_htlc::chain_time()) }, "latest"]), token).await?;
    let t = ret.as_str().and_then(parse_hex).as_deref().and_then(evm_htlc::decode_chain_time).ok_or("Chain read: no chain time")?;
    plausible(namespace, None, Some(t), runtime::now_secs())?;
    Ok(t)
}

/// `poster`'s premium for the lock `id` as the swap contract holds it (all zero: none).
pub async fn premium_view(namespace: &str, id: &Word, poster: &Address, token: &str) -> Result<evm_htlc::PremiumView, String> {
    let data = evm_htlc::premiums(&evm_htlc::premium_key(id, poster));
    let ret = read(namespace, "eth_call", json!([{ "to": hex(&HTLC_ADDRESS), "data": hex(&data) }, "latest"]), token).await?;
    ret.as_str().and_then(parse_hex).as_deref().and_then(evm_htlc::decode_premium).ok_or("The contract gave no premium.".into())
}

/// A lock as the swap contract holds it.
pub async fn lock_view(namespace: &str, id: &Word, token: &str) -> Result<LockView, String> {
    let ret = read(namespace, "eth_call", json!([{ "to": hex(&HTLC_ADDRESS), "data": hex(&evm_htlc::locks(id)) }, "latest"]), token).await?;
    ret.as_str().and_then(parse_hex).as_deref().and_then(decode_lock).ok_or("The contract gave no lock.".into())
}

/// What `pick` finds in the swap contract's `event` logs for `id`, searched from `from_block`
/// (the block of the lock, or before it) page by page.
async fn find_log<T>(namespace: &str, event: &[u8], id: &Word, from_block: u64, token: &str, pick: impl Fn(&Value) -> Option<T>) -> Result<Option<T>, String> {
    let latest = latest_block(namespace, token).await?;
    let topic = hex(&evm_htlc::keccak(event));
    for (start, end) in log_pages(from_block, latest) {
        let filter = json!({ "address": hex(&HTLC_ADDRESS), "topics": [topic, hex(id)], "fromBlock": format!("0x{start:x}"), "toBlock": format!("0x{end:x}") });
        if let Some(found) = pick(&read(namespace, "eth_getLogs", json!([filter]), token).await?) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// The block of the first log in `logs`.
fn first_block(logs: &Value) -> Option<u64> {
    quantity(&logs.as_array()?.first()?["blockNumber"])
}

/// The block the lock `id` was made in (its `Locked` log).
pub async fn locked_block(namespace: &str, id: &Word, from_block: u64, token: &str) -> Result<Option<u64>, String> {
    find_log(namespace, b"Locked(bytes32,address,address,address,uint256,bytes32,uint64)", id, from_block, token, first_block).await
}

/// The block the `Claimed` log of `id` is in, if claimed.
pub async fn claimed_block(namespace: &str, id: &Word, from_block: u64, token: &str) -> Result<Option<u64>, String> {
    find_log(namespace, b"Claimed(bytes32,bytes32)", id, from_block, token, first_block).await
}

/// The secret a claim of `id` published, if it has been claimed. The caller keeps asking
/// until its Neptune claim deadline.
pub async fn claimed_secret(namespace: &str, id: &Word, hash_lock: &Word, from_block: u64, token: &str) -> Result<Option<Word>, String> {
    find_log(namespace, b"Claimed(bytes32,bytes32)", id, from_block, token, |logs| secret_from_logs(logs, &HTLC_ADDRESS, id, hash_lock)).await
}

/// The block the `Refunded` log of `id` is in, if refunded.
pub async fn refunded_block(namespace: &str, id: &Word, from_block: u64, token: &str) -> Result<Option<u64>, String> {
    find_log(namespace, b"Refunded(bytes32)", id, from_block, token, first_block).await
}

/// Whether a `Refunded` log for `id` exists.
pub async fn refunded(namespace: &str, id: &Word, from_block: u64, token: &str) -> Result<bool, String> {
    Ok(find_log(namespace, b"Refunded(bytes32)", id, from_block, token, |logs| logs.as_array().filter(|l| !l.is_empty()).map(|_| ())).await?.is_some())
}

/// A transaction that did not go out, or that may have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendError {
    /// Refused or stopped before the broadcast was asked for: nothing reached the chain.
    NotSent(String),
    /// The broadcast was asked for and gave no clear answer: it may be on its way.
    Unknown(String),
}

impl SendError {
    pub fn message(self) -> String {
        match self {
            SendError::NotSent(m) | SendError::Unknown(m) => m,
        }
    }
}

/// Every log of the swap contract matching `topics` from `from_block` on, a page at a time.
async fn logs(namespace: &str, topics: Value, from_block: u64, token: &str) -> Result<Vec<Value>, String> {
    let latest = latest_block(namespace, token).await?;
    let mut all = vec![];
    for (start, end) in log_pages(from_block, latest) {
        let filter = json!({ "address": hex(&HTLC_ADDRESS), "topics": topics, "fromBlock": format!("0x{start:x}"), "toBlock": format!("0x{end:x}") });
        all.extend(read(namespace, "eth_getLogs", json!([filter]), token).await?.as_array().cloned().unwrap_or_default());
    }
    Ok(all)
}

/// The secret any claim under `hash_lock` published, whatever lock it claimed: how a wallet
/// restored from its seed, with no record of the swap, finds the secret of a lock for it.
pub async fn secret_by_hash(namespace: &str, hash_lock: &Word, from_block: u64, token: &str) -> Result<Option<Word>, String> {
    let claimed = hex(&evm_htlc::keccak(b"Claimed(bytes32,bytes32)"));
    let found = logs(namespace, json!([claimed]), from_block, token).await?;
    Ok(found.iter().find_map(|log| {
        let secret = parse_word(log["data"].as_str()?)?;
        (evm_htlc::hash_lock(&secret) == *hash_lock).then_some(secret)
    }))
}

/// A lock `sender` made under `hash_lock`: its id and refund time.
pub async fn lock_by_hash(namespace: &str, sender: &Address, hash_lock: &Word, from_block: u64, token: &str) -> Result<Option<(Word, u64)>, String> {
    let locked = hex(&evm_htlc::keccak(b"Locked(bytes32,address,address,address,uint256,bytes32,uint64)"));
    let mut who = [0u8; 32];
    who[12..].copy_from_slice(sender);
    let found = logs(namespace, json!([locked, Value::Null, hex(&who)]), from_block, token).await?;
    Ok(found.iter().find_map(|log| {
        let id = parse_word(log["topics"].get(1)?.as_str()?)?;
        let data = parse_hex(log["data"].as_str()?)?;
        let (hash, refund) = (data.get(64..96)?, data.get(96..128)?);
        (hash == hash_lock).then(|| (id, u64::from_be_bytes(refund[24..].try_into().unwrap_or_default())))
    }))
}

/// Asks Wallet for `tx` from `account`, waits for the user's approval, then broadcasts it and
/// returns its hash. `waiting` gets a line for the screen at each stage.
///
/// `still_safe`, when given, is asked with Base's clock read again after the approval, right
/// before the broadcast: a claim approved late must not go out (its calldata is the secret).
/// No clock, or a no, and nothing is broadcast.
pub async fn broadcast(namespace: &str, account: &Account, tx: &Tx, token: &str, waiting: &dyn Fn(String), still_safe: Option<&dyn Fn(u64) -> bool>) -> Result<String, SendError> {
    let request_id = approve(namespace, account, tx, token, waiting, still_safe).await.map_err(SendError::NotSent)?;
    send_approved(&request_id, &tx.what, token, waiting).await.map_err(SendError::Unknown)
}

/// Asks Wallet to approve `tx` and waits for the answer; nothing is sent yet (Wallet signs,
/// the page sends with [`send_approved`]). With `still_safe`, Base's clock is read again after
/// the approval. Returns the approval's request id.
pub async fn approve(namespace: &str, account: &Account, tx: &Tx, token: &str, waiting: &dyn Fn(String), still_safe: Option<&dyn Fn(u64) -> bool>) -> Result<String, String> {
    let (page_url, origin) = runtime::page_and_origin();
    let from = hex(&account.address);
    let mut call = json!({ "from": from, "to": hex(&tx.to), "value": format!("0x{:x}", tx.value), "data": hex(&tx.data) });
    if let Some(gas) = tx.gas {
        call["gas"] = json!(format!("0x{gas:x}"));
    }
    let body = json!({
        "method": "eth_sendTransaction",
        "params": [call],
        "account_id": account.id,
        "chain_namespace": namespace,
        "address": from,
        "page_url": page_url,
        "origin": origin,
    });
    waiting(format!("{}: approve it in the Wallet app…", tx.what));
    let asked = runtime::gateway("POST", &format!("{BRIDGE}/request-transaction"), Some(&body), token)
        .await
        .map_err(|e| format!("elastOS Wallet: {}", e.message))?;
    let request_id = asked["approval_request"]["request_id"].as_str().unwrap_or_default().to_string();
    if request_id.is_empty() {
        return Err("elastOS Wallet did not open an approval.".into());
    }
    wait_approval(&request_id, token).await?;
    if let Some(still_safe) = still_safe {
        let chain_now = chain_time(namespace, token).await?;
        if !still_safe(chain_now) {
            return Err(format!("{}: approved too late to send safely; not sent.", tx.what));
        }
    }
    Ok(request_id)
}

/// Sends a transaction Wallet approved. From the moment this is asked the transaction may be
/// out, whatever the answer; returns its hash.
pub async fn send_approved(request_id: &str, what: &str, token: &str, waiting: &dyn Fn(String)) -> Result<String, String> {
    waiting(format!("{what}: sending…"));
    let sent = runtime::gateway("POST", &format!("{BRIDGE}/broadcast-transaction"), Some(&json!({ "request_id": request_id })), token)
        .await
        .map_err(|e| format!("elastOS Wallet: {}", e.message))?;
    sent["transaction_hash"].as_str().filter(|h| parse_word(h).is_some()).map(str::to_string).ok_or("elastOS Wallet sent no transaction hash.".into())
}

/// A transaction's outcome on chain: None while it is not mined (or cannot be read), then
/// whether it succeeded.
pub async fn receipt(namespace: &str, hash: &str, token: &str) -> Option<bool> {
    receipt_ok(&read(namespace, "eth_getTransactionReceipt", json!([hash]), token).await.ok()?)
}

/// Waits (up to nine minutes) for `hash` to be mined.
pub async fn wait_mined(namespace: &str, hash: &str, what: &str, token: &str, waiting: &dyn Fn(String)) -> Result<Sent, String> {
    waiting(format!("{what}: waiting for the chain…"));
    for _ in 0..180 {
        let receipt = read(namespace, "eth_getTransactionReceipt", json!([hash]), token).await.unwrap_or(Value::Null);
        match receipt_ok(&receipt) {
            Some(true) => return Ok(Sent { block: quantity(&receipt["blockNumber"]).unwrap_or(0), hash: hash.to_string() }),
            Some(false) => return Err(format!("{what}: the chain refused it (reverted).")),
            None => runtime::sleep_ms(3_000).await,
        }
    }
    Err(format!("{what}: not mined within nine minutes; it may still land."))
}

/// Sends `tx` (a lock or a refund, never a claim): approval, broadcast, then its receipt.
pub async fn send(namespace: &str, account: &Account, tx: &Tx, token: &str, waiting: &dyn Fn(String)) -> Result<Sent, String> {
    let hash = broadcast(namespace, account, tx, token, waiting, None).await.map_err(SendError::message)?;
    wait_mined(namespace, &hash, &tx.what, token, waiting).await
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_source_cannot_jump_far_ahead_of_what_it_said() {
        let ns = "test#ahead";
        plausible(ns, Some(1_000), Some(1_800_000_000), 100).unwrap();
        plausible(ns, Some(1_000 + AHEAD_SLACK), Some(1_800_000_000 + AHEAD_SLACK), 100).unwrap();
        assert!(plausible(ns, Some(1_000 + 3 * AHEAD_SLACK), None, 100).is_err());
        assert!(plausible(ns, None, Some(1_800_000_000 + 3 * AHEAD_SLACK), 100).is_err());
        plausible(ns, Some(1_000 + 3 * AHEAD_SLACK), None, 100 + 2 * AHEAD_SLACK).unwrap();
        assert!(plausible(ns, Some(1 << 40), None, 100).is_err(), "past the type's range");
    }

    use super::*;

    const CONTRACT: Address = HTLC_ADDRESS;
    const SOLVER: Address = [0x50; 20];
    const USER: Address = [0x05; 20];

    fn view() -> LockView {
        LockView { sender: SOLVER, receiver: USER, token: [0; 20], amount: 10u128.pow(18), hash_lock: [7; 32], refund_after: 100_000, spent: false }
    }

    fn expected() -> Expected {
        Expected { sender: SOLVER, receiver: USER, token: [0; 20], amount: 10u128.pow(18), hash_lock: [7; 32] }
    }

    #[test]
    fn a_good_lock_passes_and_every_wrong_term_is_named() {
        let neptune_refund = 100_000 + Chain::Base.gap_secs();
        let now = 100_000 - Chain::Base.claim_margin_secs();
        assert_eq!(check_lock(&view(), &expected(), Chain::Base, neptune_refund, now), Ok(()));
        let wrong = [
            (LockView { sender: USER, ..view() }, "not from the trader"),
            (LockView { receiver: SOLVER, ..view() }, "not for your Wallet"),
            (LockView { token: [1; 20], ..view() }, "another token"),
            (LockView { amount: 1, ..view() }, "another amount"),
            (LockView { hash_lock: [8; 32], ..view() }, "another secret"),
            (LockView { spent: true, ..view() }, "already spent"),
            (LockView { refund_after: 100_001, ..view() }, "refunds too late"),
        ];
        for (v, why) in wrong {
            let err = check_lock(&v, &expected(), Chain::Base, neptune_refund, now).unwrap_err();
            assert!(err.contains(why), "{err}");
        }
        assert!(check_lock(&view(), &expected(), Chain::Base, neptune_refund, now + 1).unwrap_err().contains("Too little time"));
    }

    #[test]
    fn eth_locks_in_one_call_and_usdc_approves_exactly_first() {
        assert_eq!(token_of(Chain::Base, "ETH"), Ok(None));
        let usdc = token_of(Chain::Base, "USDC").unwrap().unwrap();
        assert_eq!(hex(&usdc), "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913");
        assert!(token_of(Chain::Base, "ELA").is_err());
        let eth = lock_txs(None, 5, &SOLVER, &[7; 32], 9, "0.5 ETH");
        assert_eq!(eth.len(), 1);
        assert_eq!((eth[0].to, eth[0].value), (CONTRACT, 5));
        let usdc_txs = lock_txs(Some(usdc), 250_000_000, &SOLVER, &[7; 32], 9, "250 USDC");
        assert_eq!(usdc_txs.len(), 2);
        assert_eq!((usdc_txs[0].to, usdc_txs[0].value), (usdc, 0));
        assert_eq!(usdc_txs[0].data, evm_htlc::approve(&CONTRACT, 250_000_000));
        assert_eq!(usdc_txs[1].to, CONTRACT);
        assert!(usdc_txs[1].what.contains("250 USDC"));
    }

    #[test]
    fn the_secret_comes_only_from_the_right_claimed_log() {
        let secret = [3u8; 32];
        let lock = evm_htlc::hash_lock(&secret);
        let id = [9u8; 32];
        let log = |address: &Address, id: &Word, data: &Word| {
            json!({ "address": hex(address), "topics": [hex(&evm_htlc::keccak(b"Claimed(bytes32,bytes32)")), hex(id)], "data": hex(data) })
        };
        let logs = json!([log(&[0xdd; 20], &id, &secret), log(&CONTRACT, &[8; 32], &secret), log(&CONTRACT, &id, &secret)]);
        assert_eq!(secret_from_logs(&logs, &CONTRACT, &id, &lock), Some(secret));
        assert_eq!(secret_from_logs(&json!([log(&CONTRACT, &id, &[4; 32])]), &CONTRACT, &id, &lock), None, "does not open the lock");
        assert_eq!(secret_from_logs(&json!({}), &CONTRACT, &id, &lock), None);
    }

    #[test]
    fn only_the_swap_contract_is_accepted() {
        assert_eq!(check_named_contract("60edc3f6bb1cd81ab96e4cf9c5d61ecd65122edb"), Ok(()));
        assert!(check_named_contract("0xcccccccccccccccccccccccccccccccccccccccc").is_err());
        assert!(check_named_contract("nonsense").is_err());
        assert_eq!(claim_tx(&[1; 32], &[2; 32], "x").to, HTLC_ADDRESS);
        assert_eq!(claim_tx(&[1; 32], &[2; 32], "x").gas, Some(CLAIM_GAS), "a claim names its gas: no estimate sees the secret");
        assert_eq!(refund_tx(&[1; 32], "x").to, HTLC_ADDRESS);
    }

    #[test]
    fn quantities_read_as_numbers() {
        assert_eq!(quantity(&json!("0x1a")), Some(26));
        assert_eq!(quantity(&json!("26")), None);
        assert_eq!(quantity(&Value::Null), None);
    }

    #[test]
    fn receipts_read_as_pending_success_or_revert() {
        assert_eq!(receipt_ok(&Value::Null), None);
        assert_eq!(receipt_ok(&json!({"status": "0x1"})), Some(true));
        assert_eq!(receipt_ok(&json!({"status": "0x0"})), Some(false));
    }
}
