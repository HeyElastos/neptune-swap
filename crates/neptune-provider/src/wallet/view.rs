//! One view of the chain per swap decision: the node's tip, read when the decision is made,
//! and the blocks under it walked whole.
//!
//! A node may lag, fork or lie. What this binds is that every answer comes from one chain:
//! the blocks searched are consecutive, each names the one before it as its parent, and the
//! last is the tip the node stated. A gap, a short batch or a block that does not link is an
//! error, never "found" or "not found". (Whether that chain is the heaviest one is checked
//! only by a tip verification on main net, or by a second node; see PLAN.md.)

use anyhow::{bail, ensure, Result};
use light_core::neptune_rpc_api::model::wallet::block::RpcWalletBlock;
use light_core::rpc;
use light_core::neptune_wallet::tasm_lib::prelude::Digest;

use super::{blocks, Node, BATCH};

/// How long one walk may run: a slow or far-behind node must never hold a caller (the
/// solver drives other deals' claims) for longer.
const WALK_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

/// The tip a decision rests on.
#[derive(Clone, Debug)]
pub(crate) struct Tip {
    pub height: u64,
    pub hash: Digest,
    pub timestamp_ms: u64,
}

pub(crate) fn height_of(block: &RpcWalletBlock) -> u64 {
    block.kernel.header.height.into()
}

/// The node's tip, read now: the node must serve a block at the height it states.
pub(crate) fn tip_now(node: &dyn Node) -> Result<Tip> {
    let height = rpc::parse_height(&node.call(rpc::height_request())?)?;
    let served = blocks(node, height, height)?;
    let [block] = served.as_slice() else { bail!("the node does not serve the tip it states") };
    ensure!(height_of(block) == height, "the node does not serve the tip it states");
    Ok(Tip { height, hash: block.hash(), timestamp_ms: block.kernel.header.timestamp.to_millis() })
}

/// Walks the blocks from `from` (never below 1: genesis holds no lock, and nodes serve no
/// range that starts there) up to `tip`, a batch at a time, and hands each batch to `visit`.
/// The first answer `visit` gives is kept, and the walk still goes on to the tip, so what was
/// found is on the tip's chain.
pub(crate) fn walk<T>(node: &dyn Node, from: u64, tip: &Tip, mut visit: impl FnMut(&[RpcWalletBlock]) -> Option<T>) -> Result<Option<T>> {
    let mut found = None;
    let walked = walk_on(node, from.max(1), None, tip, WALK_LIMIT, |batch| {
        if found.is_none() {
            found = visit(batch);
        }
    })?;
    ensure!(walked.done, "the search reached block {} of {} in time; ask again", walked.next, tip.height);
    Ok(found)
}

/// How far a walk came.
pub(crate) struct Walked {
    /// The next height to walk from.
    pub next: u64,
    /// The hash of the last block walked, which the next one must link to.
    pub last: Option<Digest>,
    /// Whether it reached the tip (and ended at its hash).
    pub done: bool,
}

/// Walks from `from` to `tip` as [`walk`] does, the first block linked to `parent` when
/// given, for at most `limit`; a walk that runs out of time says how far it came, to go on
/// from there.
pub(crate) fn walk_on(node: &dyn Node, from: u64, mut parent: Option<Digest>, tip: &Tip, limit: std::time::Duration, mut visit: impl FnMut(&[RpcWalletBlock])) -> Result<Walked> {
    let mut start = from;
    let deadline = std::time::Instant::now() + limit;
    while start <= tip.height {
        if std::time::Instant::now() >= deadline {
            return Ok(Walked { next: start, last: parent, done: false });
        }
        let end = tip.height.min(start + BATCH - 1);
        let batch = blocks(node, start, end)?;
        ensure!(batch.len() as u64 == end - start + 1, "the node left blocks out of {start}..={end}");
        for (i, block) in batch.iter().enumerate() {
            ensure!(height_of(block) == start + i as u64, "the node answered {start}..={end} out of order");
            if let Some(parent) = parent {
                ensure!(block.kernel.header.prev_block_digest == parent, "block {} does not link to the one before it", start + i as u64);
            }
            parent = Some(block.hash());
        }
        visit(&batch);
        start = end + 1;
    }
    if from <= tip.height {
        ensure!(parent == Some(tip.hash), "the blocks searched do not end at the node's tip");
    }
    Ok(Walked { next: start, last: parent, done: true })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::test_chain::{first_key, ChainNode};
    use serde_json::{json, Value};

    /// A node that answers block requests from `low` up to height `at` and from `high` above
    /// it, and states `high`'s tip (or `tip`, when given).
    struct Spliced {
        low: ChainNode,
        high: ChainNode,
        at: u64,
        tip: Option<u64>,
        drop: Option<u64>,
    }

    impl Node for Spliced {
        fn handle(&self) -> Box<dyn Node + Send> {
            unreachable!()
        }

        fn call(&self, body: String) -> Result<String> {
            let v: Value = serde_json::from_str(&body)?;
            if v["method"] == "chain_height" {
                let tip = self.tip.unwrap_or(self.high.tip());
                return Ok(json!({ "jsonrpc": "2.0", "id": 1, "result": { "height": tip } }).to_string());
            }
            let (from, to) = (v["params"][0].as_u64().unwrap(), v["params"][1].as_u64().unwrap());
            let mut blocks = Vec::new();
            for h in from..=to {
                let source = if h <= self.at { &self.low } else { &self.high };
                let reply: Value = serde_json::from_str(&source.call(rpc::get_blocks_request(h, h))?)?;
                if self.drop != Some(h) {
                    blocks.extend(reply["result"]["blocks"].as_array().unwrap().iter().cloned());
                }
            }
            Ok(json!({ "jsonrpc": "2.0", "id": 1, "result": { "blocks": blocks } }).to_string())
        }
    }

    fn count(node: &dyn Node, from: u64, tip: &Tip) -> Result<Option<usize>> {
        let mut seen = 0;
        walk(node, from, tip, |batch| {
            seen += batch.len();
            None::<()>
        })?;
        Ok(Some(seen))
    }

    #[test]
    fn a_search_is_whole_and_linked_up_to_the_tip_it_rests_on() {
        let honest = ChainNode::new();
        honest.mine(12);
        let tip = tip_now(&honest).unwrap();
        assert_eq!(tip.height, 12);
        assert_eq!(count(&honest, 0, &tip).unwrap(), Some(12), "from block 1, never genesis");
        assert_eq!(count(&honest, 13, &tip).unwrap(), Some(0), "nothing above the tip");

        let other = ChainNode::new();
        other.mine(5);
        other.pay(&[(&first_key(), 1)]);
        other.mine(6);
        let lie = |at, tip, drop| Spliced { low: honest.clone(), high: other.clone(), at, tip, drop };

        // A tip the node does not serve.
        let err = tip_now(&lie(99, Some(20), None)).unwrap_err().to_string();
        assert!(err.contains("does not serve"), "{err}");
        // A block left out of an answer.
        let gap = lie(99, None, Some(7));
        let err = count(&gap, 1, &tip_now(&honest).unwrap()).unwrap_err().to_string();
        assert!(err.contains("left blocks out"), "{err}");
        // Blocks of two chains: the one above 6 does not link to the one below.
        let mixed = lie(6, None, None);
        let mixed_tip = tip_now(&mixed).unwrap();
        let err = count(&mixed, 1, &mixed_tip).unwrap_err().to_string();
        assert!(err.contains("does not link"), "{err}");
        // A walk that ends at another tip than the one the decision rests on.
        let err = count(&other, 1, &tip).unwrap_err().to_string();
        assert!(err.contains("do not end at the node's tip"), "{err}");
    }
}
