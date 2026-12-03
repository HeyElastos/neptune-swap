//! A native EVM key: the solver's own, or a test user's on a local chain (where
//! it stands in for elastOS Wallet). Builds, signs and sends legacy EIP-155
//! transactions over JSON-RPC, the same transaction type chain-provider
//! prepares for Wallet.
//!
//! The node URL must be on this machine unless the caller says otherwise: the
//! solver talks to its own node.

#![forbid(unsafe_code)]

use anyhow::{bail, ensure, Context, Result};
use evm_htlc::{hex, keccak, parse_hex, Address, Word};
use k256::ecdsa::SigningKey;
use serde_json::{json, Value};

pub struct Wallet {
    key: SigningKey,
    pub address: Address,
}

impl Wallet {
    pub fn from_hex(secret: &str) -> Result<Self> {
        let bytes = parse_hex(secret).context("not a hex key")?;
        let key = SigningKey::from_slice(&bytes).context("not a secp256k1 key")?;
        let point = key.verifying_key().to_encoded_point(false);
        let hash = keccak(&point.as_bytes()[1..]);
        let address: Address = hash[12..].try_into().unwrap();
        Ok(Self { key, address })
    }

    /// A legacy EIP-155 transaction, signed (the raw bytes for eth_sendRawTransaction).
    pub fn sign_legacy(&self, tx: &Legacy) -> Result<Vec<u8>> {
        let unsigned = rlp_list(&[
            rlp_uint(tx.nonce.into()),
            rlp_uint(tx.gas_price),
            rlp_uint(tx.gas.into()),
            rlp_bytes(&tx.to),
            rlp_uint(tx.value),
            rlp_bytes(&tx.data),
            rlp_uint(tx.chain_id.into()),
            rlp_uint(0),
            rlp_uint(0),
        ]);
        let digest = keccak(&unsigned);
        let (signature, recovery) = self.key.sign_prehash_recoverable(&digest)?;
        let (r, s) = (signature.r().to_bytes(), signature.s().to_bytes());
        let v = u128::from(tx.chain_id) * 2 + 35 + u128::from(recovery.to_byte());
        Ok(rlp_list(&[
            rlp_uint(tx.nonce.into()),
            rlp_uint(tx.gas_price),
            rlp_uint(tx.gas.into()),
            rlp_bytes(&tx.to),
            rlp_uint(tx.value),
            rlp_bytes(&tx.data),
            rlp_uint(v),
            rlp_bytes(trim(&r)),
            rlp_bytes(trim(&s)),
        ]))
    }
}

pub struct Legacy {
    pub nonce: u64,
    pub gas_price: u128,
    pub gas: u64,
    pub to: Address,
    pub value: u128,
    pub data: Vec<u8>,
    pub chain_id: u64,
}

/// A JSON-RPC connection to an EVM node.
pub struct Node {
    url: String,
    /// The highest block number and block time seen, and when: a later answer may move ahead
    /// of them only as far as the time since allows.
    seen: std::sync::Mutex<Option<(u64, u64, std::time::Instant)>>,
}

/// Blocks and seconds an answer may move ahead of the last one seen, on top of one a second
/// (Base makes one every 2 s).
const AHEAD_SLACK: u64 = 3_600;

impl Node {
    /// A node on this machine (http://127.0.0.1 or localhost).
    pub fn local(url: &str) -> Result<Self> {
        ensure!(
            url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:"),
            "the EVM node must be on this machine"
        );
        Ok(Self { url: url.to_string(), seen: Default::default() })
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        // No redirects: a redirect would lead past the rule that admits a local node only.
        let text = ureq::builder()
            .redirects(0)
            .build()
            .post(&self.url)
            .timeout(std::time::Duration::from_secs(30))
            .set("content-type", "application/json")
            .send_string(&body.to_string())
            .with_context(|| format!("{method}: the EVM node did not answer"))?
            .into_string()?;
        let reply: Value = serde_json::from_str(&text)?;
        if let Some(err) = reply.get("error") {
            bail!("{method}: {err}");
        }
        Ok(reply["result"].clone())
    }

    pub fn chain_id(&self) -> Result<u64> {
        u64::try_from(quantity(&self.call("eth_chainId", json!([]))?)?).context("a chain id out of range")
    }

    pub fn balance(&self, who: &Address) -> Result<u128> {
        quantity(&self.call("eth_getBalance", json!([hex(who), "latest"]))?)
    }

    pub fn block_number(&self) -> Result<u64> {
        let n = quantity(&self.call("eth_blockNumber", json!([]))?)?;
        // Far above any chain's height: a number past it is the endpoint's error, refused.
        anyhow::ensure!(n < 1 << 40, "the endpoint gave an implausible block number");
        self.plausible(Some(n as u64), None)?;
        Ok(n as u64)
    }

    /// The latest block's timestamp (seconds): the clock HTLC refunds use.
    pub fn now(&self) -> Result<u64> {
        let block = self.call("eth_getBlockByNumber", json!(["latest", false]))?;
        let t = quantity(&block["timestamp"])?;
        anyhow::ensure!(t < 1 << 40, "the endpoint gave an implausible block time");
        self.plausible(None, Some(t as u64))?;
        Ok(t as u64)
    }

    /// Refuses a block number or time further ahead of the last seen than the time since
    /// allows (an endpoint's error, or a lie that would stretch a search or move a deadline),
    /// and keeps the highest seen.
    fn plausible(&self, block: Option<u64>, time: Option<u64>) -> Result<()> {
        let mut seen = self.seen.lock().map_err(|_| anyhow::anyhow!("the endpoint's record is poisoned"))?;
        if let Some((last_block, last_time, at)) = *seen {
            let room = at.elapsed().as_secs().saturating_add(AHEAD_SLACK);
            // Each against its own last value, once one was seen.
            anyhow::ensure!(block.is_none_or(|b| last_block == 0 || b <= last_block.saturating_add(room)), "the endpoint's block number jumped implausibly far ahead");
            anyhow::ensure!(time.is_none_or(|t| last_time == 0 || t <= last_time.saturating_add(room)), "the endpoint's block time jumped implausibly far ahead");
        }
        let (last_block, last_time) = seen.map_or((0, 0), |(b, t, _)| (b, t));
        let (block, time) = (block.unwrap_or(0).max(last_block), time.unwrap_or(0).max(last_time));
        if seen.is_none_or(|(b, t, _)| block > b || time > t) {
            *seen = Some((block, time, std::time::Instant::now()));
        }
        Ok(())
    }

    /// Signs and sends a call; returns the transaction hash after the receipt
    /// shows success.
    pub fn send(&self, wallet: &Wallet, to: &Address, value: u128, data: Vec<u8>) -> Result<Receipt> {
        let hash = self.broadcast(wallet, to, value, data)?;
        let receipt = self.wait_receipt(&hash)?;
        ensure!(receipt.ok, "transaction {hash} reverted");
        Ok(receipt)
    }

    /// Signs and hands a call to the node; returns its hash as soon as the node has it, without
    /// waiting for a block (whoever needs it to land watches the chain).
    pub fn broadcast(&self, wallet: &Wallet, to: &Address, value: u128, data: Vec<u8>) -> Result<String> {
        let (raw, _) = self.sign(wallet, to, value, data)?;
        self.send_raw(&raw)
    }

    /// Signs a call for this node's chain: the raw transaction and its hash, known before it
    /// is sent (so a caller can keep it first).
    pub fn sign(&self, wallet: &Wallet, to: &Address, value: u128, data: Vec<u8>) -> Result<(Vec<u8>, String)> {
        let signed = self.sign_replacing(wallet, to, value, data, None)?;
        Ok((signed.raw, signed.hash))
    }

    /// As [`Self::sign`]; with `earlier` (the nonce and gas price of a transaction sent before
    /// and not mined) it replaces that one: the same nonce at a gas price a quarter higher, so
    /// a transaction stuck at too low a price never holds this one (or any later) back. Once a
    /// block has used that nonce, it is signed anew with a fresh one.
    pub fn sign_replacing(&self, wallet: &Wallet, to: &Address, value: u128, data: Vec<u8>, earlier: Option<(u64, u128)>) -> Result<Signed> {
        let from = hex(&wallet.address);
        let count = |block: &str| -> Result<u64> { u64::try_from(quantity(&self.call("eth_getTransactionCount", json!([from, block]))?)?).context("a nonce out of range") };
        // The earlier transaction's nonce only while no block has used it: once one has (by
        // another of this wallet's transactions, or a version of this one), a fresh nonce.
        let earlier = match earlier {
            Some((nonce, price)) if count("latest")? <= nonce => Some((nonce, price)),
            _ => None,
        };
        let nonce = match earlier {
            Some((nonce, _)) => nonce,
            None => count("pending")?,
        };
        let asked = quantity(&self.call("eth_gasPrice", json!([]))?)?;
        let cap = max_gas_price();
        let gas_price = match earlier {
            Some((_, before)) => asked.max(before + before / 4 + 1).min(cap),
            None => asked,
        };
        ensure!(gas_price <= cap, "the endpoint asks {gas_price} wei of gas price, above this signer's cap of {cap}");
        if let Some((_, before)) = earlier {
            ensure!(gas_price > before, "the replacement would pay no more than the cap of {cap} wei");
        }
        let estimate = json!([{ "from": from, "to": hex(to), "value": format!("0x{value:x}"), "data": hex(&data) }]);
        let gas = u64::try_from(quantity(&self.call("eth_estimateGas", estimate)?)?).context("a gas estimate out of range")?;
        anyhow::ensure!(gas <= 30_000_000, "the endpoint gave an implausible gas estimate");
        let raw = wallet.sign_legacy(&Legacy { nonce, gas_price, gas: gas + gas / 5, to: *to, value, data, chain_id: self.chain_id()? })?;
        let hash = hex(&evm_htlc::keccak(&raw));
        Ok(Signed { raw, hash, nonce, gas_price })
    }

    /// Hands a signed transaction to the node; returns the hash the node gives.
    pub fn send_raw(&self, raw: &[u8]) -> Result<String> {
        let hash = self.call("eth_sendRawTransaction", json!([hex(raw)]))?;
        Ok(hash.as_str().context("no transaction hash")?.to_string())
    }

    /// A transaction's receipt, None while it is not mined.
    pub fn receipt(&self, hash: &str) -> Result<Option<Receipt>> {
        let r = self.call("eth_getTransactionReceipt", json!([hash]))?;
        if r.is_null() {
            Ok(None)
        } else {
            Receipt::from_json(hash, &r).map(Some)
        }
    }

    pub fn wait_receipt(&self, hash: &str) -> Result<Receipt> {
        for _ in 0..120 {
            if let Some(receipt) = self.receipt(hash)? {
                return Ok(receipt);
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        bail!("no receipt for {hash}")
    }

    /// Logs of `contract` with first topic `topic0` and second topic `topic1`, from block
    /// `from` on, a page of blocks at a time: public RPCs cap the range.
    pub fn logs(&self, contract: &Address, topic0: &Word, topic1: &Word, from: u64) -> Result<Vec<LogEntry>> {
        self.logs_where(contract, json!([hex(topic0), hex(topic1)]), from)
    }

    /// Logs of `contract` matching `topics` (as `eth_getLogs` takes them, null for any), from
    /// block `from` on.
    pub fn logs_where(&self, contract: &Address, topics: Value, from: u64) -> Result<Vec<LogEntry>> {
        let mut found = Vec::new();
        for (start, end) in evm_htlc::log_pages(from, self.block_number()?) {
            let filter = json!([{ "address": hex(contract), "fromBlock": format!("0x{start:x}"), "toBlock": format!("0x{end:x}"),
                                  "topics": topics }]);
            for log in self.call("eth_getLogs", filter)?.as_array().context("logs")? {
                found.push(LogEntry::from_json(log)?);
            }
        }
        Ok(found)
    }
}

pub struct Receipt {
    pub hash: String,
    pub ok: bool,
    pub block: u64,
    pub logs: Vec<LogEntry>,
}

impl Receipt {
    fn from_json(hash: &str, r: &Value) -> Result<Self> {
        Ok(Self {
            hash: hash.to_string(),
            ok: r["status"].as_str() == Some("0x1"),
            block: u64::try_from(quantity(&r["blockNumber"])?).context("a block number out of range")?,
            logs: r["logs"].as_array().context("logs")?.iter().map(LogEntry::from_json).collect::<Result<_>>()?,
        })
    }
}

pub struct LogEntry {
    pub address: Address,
    pub topics: Vec<Word>,
    pub data: Vec<u8>,
    /// The block the log is in (absent from a log still pending).
    pub block: Option<u64>,
}

impl LogEntry {
    fn from_json(l: &Value) -> Result<Self> {
        Ok(Self {
            address: evm_htlc::parse_address(l["address"].as_str().context("address")?).context("address")?,
            topics: l["topics"]
                .as_array()
                .context("topics")?
                .iter()
                .map(|t| t.as_str().and_then(evm_htlc::parse_word).context("topic"))
                .collect::<Result<_>>()?,
            data: parse_hex(l["data"].as_str().context("data")?).context("data")?,
            block: quantity(&l["blockNumber"]).ok().and_then(|b| u64::try_from(b).ok()),
        })
    }

    pub fn as_log(&self) -> evm_htlc::Log<'_> {
        evm_htlc::Log { address: &self.address, topics: &self.topics, data: &self.data }
    }
}

pub fn quantity(v: &Value) -> Result<u128> {
    let s = v.as_str().context("not a quantity")?;
    u128::from_str_radix(s.trim_start_matches("0x"), 16).context("not a quantity")
}

fn trim(bytes: &[u8]) -> &[u8] {
    let first = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
    &bytes[first..]
}

fn rlp_uint(n: u128) -> Vec<u8> {
    rlp_bytes(trim(&n.to_be_bytes()))
}

fn rlp_bytes(b: &[u8]) -> Vec<u8> {
    if b.len() == 1 && b[0] < 0x80 {
        return b.to_vec();
    }
    [rlp_length(b.len(), 0x80), b.to_vec()].concat()
}

fn rlp_list(items: &[Vec<u8>]) -> Vec<u8> {
    let body = items.concat();
    [rlp_length(body.len(), 0xc0), body].concat()
}

fn rlp_length(len: usize, offset: u8) -> Vec<u8> {
    if len < 56 {
        vec![offset + len as u8]
    } else {
        let bytes = trim(&(len as u64).to_be_bytes()).to_vec();
        [vec![offset + 55 + bytes.len() as u8], bytes].concat()
    }
}

/// A signed transaction, with what a replacement of it needs.
pub struct Signed {
    pub raw: Vec<u8>,
    pub hash: String,
    pub nonce: u64,
    pub gas_price: u128,
}

/// The highest gas price this signer pays (wei; `EVM_MAX_GAS_PRICE_WEI`, default 100 gwei):
/// an endpoint asking more is refused, never paid.
fn max_gas_price() -> u128 {
    std::env::var("EVM_MAX_GAS_PRICE_WEI").ok().and_then(|s| s.parse().ok()).unwrap_or(100_000_000_000)
}

#[cfg(test)]
mod tests {

    #[test]
    fn an_endpoint_cannot_jump_far_ahead_of_what_it_said() {
        let node = super::Node::local("http://127.0.0.1:1").unwrap();
        node.plausible(Some(1_000), None).unwrap();
        node.plausible(None, Some(1_800_000_000)).unwrap();
        node.plausible(Some(1_000 + super::AHEAD_SLACK), Some(1_800_000_000 + super::AHEAD_SLACK)).unwrap();
        assert!(node.plausible(Some(1_000 + 3 * super::AHEAD_SLACK), None).is_err(), "a block number far ahead");
        assert!(node.plausible(None, Some(1_800_000_000 + 3 * super::AHEAD_SLACK)).is_err(), "a block time far ahead");
        node.plausible(Some(5), Some(5)).unwrap();
    }

    use super::*;

    // anvil's documented account 0 and its address.
    const KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

    #[test]
    fn the_address_comes_from_the_key() {
        let w = Wallet::from_hex(KEY).unwrap();
        assert_eq!(hex(&w.address), "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266");
    }

    #[test]
    fn rlp_matches_known_encodings() {
        assert_eq!(rlp_uint(0), vec![0x80]);
        assert_eq!(rlp_uint(0x7f), vec![0x7f]);
        assert_eq!(rlp_uint(0x400), vec![0x82, 0x04, 0x00]);
        assert_eq!(rlp_bytes(b"dog"), vec![0x83, b'd', b'o', b'g']);
        assert_eq!(rlp_list(&[rlp_bytes(b"cat"), rlp_bytes(b"dog")]), vec![0xc8, 0x83, b'c', b'a', b't', 0x83, b'd', b'o', b'g']);
        assert_eq!(rlp_bytes(&[0u8; 60])[..2], [0xb8, 60]);
    }

    #[test]
    fn only_local_nodes() {
        assert!(Node::local("https://mainnet.base.org").is_err());
        assert!(Node::local("http://127.0.0.1:8545").is_ok());
    }

    /// Against a running `anvil --chain-id 8453`: a signed transfer goes through.
    #[test]
    #[ignore = "needs anvil on 127.0.0.1:8545"]
    fn a_signed_transfer_lands_on_anvil() {
        let node = Node::local("http://127.0.0.1:8545").unwrap();
        let alice = Wallet::from_hex(KEY).unwrap();
        let to = [0x42; 20];
        let before = node.balance(&to).unwrap();
        let receipt = node.send(&alice, &to, 12345, vec![]).unwrap();
        assert!(receipt.ok);
        assert_eq!(node.balance(&to).unwrap() - before, 12345);
    }
}

#[cfg(test)]
mod log_block_tests {
    use super::*;

    #[test]
    fn a_log_knows_its_block() {
        let log = json!({"address": "0x00000000000000000000000000000000000000aa", "topics": [], "data": "0x", "blockNumber": "0x2a"});
        assert_eq!(LogEntry::from_json(&log).unwrap().block, Some(42));
        let pending = json!({"address": "0x00000000000000000000000000000000000000aa", "topics": [], "data": "0x", "blockNumber": null});
        assert_eq!(LogEntry::from_json(&pending).unwrap().block, None, "a pending log counts no depth");
    }
}
