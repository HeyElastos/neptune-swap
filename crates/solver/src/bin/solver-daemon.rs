//! A solver that answers Neptune Swap apps over the carrier, for test networks: it publishes
//! its standing offers on the offers topic, opens the sealed messages addressed to it on the
//! deals topic, quotes the intents that take one of its offers, and runs each deal
//! (`solver::deal`) to the end, kept in its provider's journal: after a restart it picks up
//! every open deal. Its Neptune wallet is its own provider (stdio); its EVM key is a local
//! test key on a local chain.
//!
//!   solver-daemon <config.json>
//!
//! The config (all fields required):
//! ```json
//! {
//!   "coords": "<an elastOS node's home-runtime-coords.json>",
//!   "solver_key": "<32-byte hex seed of the solver's did:key>",
//!   "provider": { "binary": "target/release/neptune-provider", "data": "/tmp/npt-solver",
//!                 "network": "neptune-regtest",
//!                 "config": "{\"networks\":[{\"id\":\"neptune-regtest\",\"rpc\":\"http://127.0.0.1:9797\"}]}" },
//!   "evm": { "rpc": "http://127.0.0.1:8545", "key": "<anvil test key hex>" },
//!   "offers": [ { "give": {"chain":"neptune","symbol":"NPT"}, "want": {"chain":"base","symbol":"USDC"},
//!                 "rate_give": "4000000000000000000000000000000", "rate_want": "150000",
//!                 "min_give": "4000000000000000000000000000000", "max_give": "4000000000000000000000000000000000" } ]
//! }
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use ed25519_dalek::SigningKey;
use evm_signer::{Node, Wallet};
use intents_protocol::{decode, open, seal, Accept, Amount, Asset, DidKey, EvmLocked, Intent, Net, NptLocked, Offer, Signed, PROTOCOL_VERSION};
use serde::Deserialize;
use serde_json::json;
use solver::carrier::Carrier;
use solver::deal::{matches, now_secs, Chains, Deal};
use solver::neptune::Provider;

#[derive(Deserialize)]
struct Config {
    coords: PathBuf,
    solver_key: String,
    provider: ProviderConfig,
    evm: EvmConfig,
    offers: Vec<OfferTerms>,
    /// Carrier node ids to join the topics with (optional): e.g. the node of the Home whose
    /// apps should see this solver, when the two nodes do not discover each other.
    #[serde(default)]
    peers: Vec<String>,
}

#[derive(Deserialize)]
struct ProviderConfig {
    binary: PathBuf,
    data: PathBuf,
    network: String,
    config: String,
}

#[derive(Deserialize)]
struct EvmConfig {
    rpc: String,
    key: String,
    /// A second, independent endpoint of the same chain (on this machine too).
    #[serde(default)]
    second_rpc: Option<String>,
}

#[derive(Deserialize, Clone)]
struct OfferTerms {
    give: Asset,
    want: Asset,
    rate_give: Amount,
    rate_want: Amount,
    min_give: Amount,
    max_give: Amount,
    /// Wei the NPT giver posts as the premium for the EVM lock it claims (docs/premium.md).
    #[serde(default)]
    premium: Option<Amount>,
}

/// Offers last this long and are republished at half of it.
const OFFER_SECS: u64 = 20 * 60;
/// Limits against spam: quotes a minute, deals open at once, and NPT tied up at once in
/// locks this solver made for takers who have not finished (a taker who accepts and walks
/// away ties up the solver's NPT until the timeout; this caps what that can cost).
const QUOTES_PER_MINUTE: usize = 20;
const OPEN_DEALS_MAX: usize = 20;
/// How often to try the carrier again while it is down.
const CARRIER_RETRY_SECS: u64 = 30;
/// How often to join the configured peers again.
const PEERS_SECS: u64 = 45;
const NPT_EXPOSURE_MAX: u128 = 50 * 4 * 10u128.pow(30);

fn main() -> Result<()> {
    let path = std::env::args().nth(1).context("usage: solver-daemon <config.json>")?;
    let config: Config = serde_json::from_slice(&std::fs::read(&path)?)?;
    let seed: [u8; 32] = evm_htlc::parse_word(&config.solver_key).context("solver_key: 32 bytes hex")?;
    let key = SigningKey::from_bytes(&seed);
    let me = DidKey::new(key.verifying_key()).to_string();
    ensure!(config.evm.rpc.starts_with("http://127.0.0.1:") || config.evm.rpc.starts_with("http://localhost:"), "test networks only: a local EVM chain");
    let net = if config.provider.network == "neptune-main" { Net::Main } else { Net::Test };
    ensure!(net == Net::Test, "test networks only");
    let (offers_topic, deals_topic) = (intents_protocol::OFFERS_TOPIC_TEST, intents_protocol::DEALS_TOPIC_TEST);

    let neptune = Provider {
        binary: config.provider.binary.clone(),
        data: config.provider.data.clone(),
        network: config.provider.network.clone(),
        config: config.provider.config.clone(),
    };
    let evm = Node::local(&config.evm.rpc)?;
    let evm2 = config.evm.second_rpc.as_deref().map(Node::local).transpose()?;
    let wallet = Wallet::from_hex(&config.evm.key)?;
    // A loopback RPC is not proof of a test chain (a local full node, a fork of Base): the
    // chain must also be young and carry a test chain's id. Checked in the loop, after the open
    // deals load: an endpoint that does not answer must not keep their NPT refunds from going
    // out. Until it is checked, deals run only steps that touch Neptune alone.
    let check_chain = || -> anyhow::Result<()> {
        let (height, chain_id) = (evm.block_number()?, evm.chain_id()?);
        // A second endpoint must be on the same chain. One that does not answer holds nothing
        // back here: the claim that reads it waits for it instead.
        if let Some(second) = evm2.as_ref().and_then(|e| e.chain_id().ok()) {
            if second != chain_id {
                eprintln!("the second EVM endpoint is on chain {second}, the first on {chain_id}");
                std::process::exit(1);
            }
        }
        if height < 1_000_000 && matches!(chain_id, 8453 | 31337) {
            Ok(())
        } else {
            eprintln!("test networks only: chain {chain_id} at height {height} looks public");
            std::process::exit(1);
        }
    };
    let mut chain_checked = false;
    let chains = Chains { neptune: &neptune, evm: &evm, wallet: &wallet, evm2: evm2.as_ref() };

    // The carrier is reached inside the loop, after the open deals load: a carrier that is
    // down must not keep their claims and refunds from being driven.
    let sender = format!("solver-{}", &me[me.len() - 8..]);
    let connect = |wait: Duration| -> anyhow::Result<Carrier> {
        let carrier = Carrier::connect(&config.coords, "neptune-swap", &sender, "Neptune Swap solver (test networks)", wait)?;
        carrier.join(offers_topic)?;
        carrier.join(deals_topic)?;
        Ok(carrier)
    };
    let mut carrier: Option<Carrier> = None;
    let mut tried: Option<Instant> = None;
    // Messages made while the carrier was down: sent once it is back.
    let mut outbox: Vec<(String, Vec<u8>)> = vec![];

    let ids: Vec<String> = config.offers.iter().map(|_| hex16()).collect();
    let mut published = Instant::now() - Duration::from_secs(OFFER_SECS);
    let mut met = Instant::now() - Duration::from_secs(PEERS_SECS);
    let mut deals: HashMap<String, Deal> = HashMap::new();
    // Finished deals' intent digests, until the intent expires: a replay opens no new deal.
    let mut finished: HashMap<String, u64> = load_finished(&neptune);
    for deal in Deal::load(&neptune)? {
        if deal.finished() {
            finished.insert(deal.intent_digest().to_string(), deal.intent_expires_at());
        } else {
            println!("resuming deal {}…: {}", &deal.intent_digest()[..12], deal.line);
            deals.insert(deal.intent_digest().to_string(), deal);
        }
    }
    // No swap file (a lost data folder, a seed set up again): this wallet's locks are found
    // on the chain and finished beside the deals.
    // The restore runs a step a pass, beside the deals.
    let mut recovered = solver::recovered::load(&neptune);
    recovered.retain(|r| !r.done);
    let mut restoring = true;
    // Informative only, and after the open deals are loaded: a wallet that
    // cannot sync must not keep the deals from being driven.
    match neptune.balance() {
        Ok(npt) => println!("solver {me}\n  NPT {npt} · EVM {}", evm_htlc::hex(&wallet.address)),
        Err(e) => eprintln!("solver {me}: the NPT balance is unknown ({e:#}); open deals are driven anyway"),
    }
    let mut finished_kept = finished.clone();
    // What the journal holds for each deal: a deal that changed is kept again.
    let mut saved: HashMap<String, serde_json::Value> = HashMap::new();
    let mut first_pass = true;
    loop {
        if !chain_checked {
            match check_chain() {
                Ok(()) => chain_checked = true,
                Err(e) => eprintln!("the EVM endpoint did not answer ({e:#}); driving only Neptune-side steps"),
            }
        }
        // The first pass drives the open deals before the carrier is tried (its first try may
        // wait minutes for the user's approval in Home).
        if carrier.is_none() && !first_pass && tried.is_none_or(|t| t.elapsed() >= Duration::from_secs(CARRIER_RETRY_SECS)) {
            // The first try waits for the user's approval in Home; later ones only briefly.
            let wait = if tried.is_none() { Duration::from_secs(280) } else { Duration::from_secs(5) };
            tried = Some(Instant::now());
            match connect(wait) {
                Ok(c) => {
                    carrier = Some(c);
                    met = Instant::now() - Duration::from_secs(PEERS_SECS);
                    published = Instant::now() - Duration::from_secs(OFFER_SECS);
                }
                Err(e) => eprintln!("the carrier is not reachable ({e:#}); driving the open deals without it"),
            }
        }
        if let Some(carrier) = &carrier {
            for (user, bytes) in outbox.drain(..) {
                send_to(carrier, deals_topic, &user, &bytes);
            }
        }
        // A peer that joins a topic after us never hears our first join: ask again, often.
        if let Some(carrier) = carrier.as_ref().filter(|_| !config.peers.is_empty() && met.elapsed() >= Duration::from_secs(PEERS_SECS)) {
            for topic in [offers_topic, deals_topic] {
                if let Err(e) = carrier.join_with(topic, &config.peers) {
                    eprintln!("joining the peers on {topic}: {e:#}");
                }
            }
            met = Instant::now();
        }
        if let Some(carrier) = carrier.as_ref().filter(|_| published.elapsed() >= Duration::from_secs(OFFER_SECS / 2)) {
            for (terms, id) in config.offers.iter().zip(&ids) {
                let offer = offer_of(terms, id);
                match Signed::sign(&offer, &key, net).and_then(|s| s.encode()) {
                    Ok(bytes) => {
                        // The carrier sends the bytes as base64url, as the app's offer board reads them.
                        if let Err(e) = carrier.send(offers_topic, &bytes) {
                            eprintln!("publishing an offer: {e:#}");
                        }
                    }
                    Err(e) => eprintln!("signing an offer: {e}"),
                }
            }
            published = Instant::now();
            println!("offers published ({})", config.offers.len());
        }

        if let Some(carrier) = carrier.as_ref().filter(|_| chain_checked) {
            for sealed in carrier.recv(deals_topic).unwrap_or_default() {
                let Ok(plain) = open(&key, &sealed) else { continue };
                if let Err(e) = handle(&plain, &key, net, &chains, &config.offers, &ids, &mut deals, &finished, carrier, deals_topic) {
                    eprintln!("a message: {e:#}");
                }
            }
        }
        // Claims and refunds first: their deadlines are the ones that cost money.
        let mut order: Vec<&mut Deal> = deals.values_mut().collect();
        order.sort_by_key(|d| !d.settles_funds());
        for deal in order {
            deal.evm_unchecked = !chain_checked;
            match deal.poll(&key, net, &chains) {
                Ok(Some(bytes)) => {
                    deal.last_sent = Some(evm_htlc::hex(&bytes));
                    match &carrier {
                        Some(carrier) => send_to(carrier, deals_topic, &deal.user, &bytes),
                        None => outbox.push((deal.user.clone(), bytes)),
                    }
                }
                Ok(None) => {}
                Err(e) => deal.line = format!("{e:#}"),
            }
        }
        if restoring {
            match solver::recovered::restore_step(&neptune) {
                Ok(Some(found)) => {
                    restoring = false;
                    for r in found {
                        if !recovered.iter().any(|k| k.id == r.id) {
                            r.save(&chains).unwrap_or_else(|e| eprintln!("keeping a found lock: {e:#}"));
                            recovered.push(r);
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => eprintln!("restoring this wallet's swap locks: {e:#}"),
            }
        }
        // Found locks read the EVM chain: only once it is checked.
        for r in recovered.iter_mut().filter(|_| chain_checked) {
            let before = r.clone();
            if let Err(e) = r.poll(&chains) {
                r.line = format!("{e:#}");
            }
            if *r != before {
                r.save(&chains).unwrap_or_else(|e| eprintln!("keeping a found lock: {e:#}"));
                if r.done {
                    println!("found lock {}: {}", r.id, r.line);
                }
            }
        }
        recovered.retain(|r| !r.done);
        for (digest, deal) in &deals {
            let record = serde_json::to_value(deal)?;
            if saved.get(digest) != Some(&record) {
                match deal.save(&chains) {
                    Ok(()) => {
                        saved.insert(digest.clone(), record);
                    }
                    Err(e) => eprintln!("keeping deal {}…: {e:#}", &digest[..12]),
                }
            }
        }
        deals.retain(|digest, deal| {
            // Forgotten only once its finished record is kept: else saved again next pass.
            let kept = serde_json::to_value(&*deal).ok().is_some_and(|r| saved.get(digest) == Some(&r));
            let done = deal.finished() && kept;
            if done {
                saved.remove(digest);
                finished.insert(digest.clone(), deal.intent_expires_at());
                println!("deal {}…: {}", &digest[..12], deal.line);
            }
            !done
        });
        finished.retain(|_, expires_at| *expires_at > now_secs());
        if finished != finished_kept {
            match save_finished(&chains, &finished) {
                Ok(()) => finished_kept = finished.clone(),
                Err(e) => eprintln!("keeping the finished intents: {e:#}"),
            }
        }
        first_pass = false;
        std::thread::sleep(Duration::from_secs(3));
    }
}

fn load_finished(neptune: &Provider) -> HashMap<String, u64> {
    let Ok(list) = neptune.call("swap_list", json!({})) else { return HashMap::new() };
    solver::deal::finished_from(&list["swaps"][solver::deal::FINISHED_RECORD], now_secs())
}

fn save_finished(chains: &Chains, finished: &HashMap<String, u64>) -> anyhow::Result<()> {
    let record = solver::deal::finished_record(finished, QUOTES_PER_MINUTE * 60);
    chains.neptune.call("swap_save", json!({ "id": solver::deal::FINISHED_RECORD, "record": record }))?;
    Ok(())
}

thread_local! {
    /// When the last quotes went out (Unix seconds).
    static QUOTED: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn hex16() -> String {
    rand::random::<[u8; 16]>().iter().map(|b| format!("{b:02x}")).collect()
}

fn offer_of(terms: &OfferTerms, id: &str) -> Offer {
    Offer {
        v: PROTOCOL_VERSION,
        id: id.to_string(),
        give: terms.give.clone(),
        want: terms.want.clone(),
        rate_give: terms.rate_give,
        rate_want: terms.rate_want,
        min_give: terms.min_give,
        max_give: terms.max_give,
        expires_at: now_secs() + OFFER_SECS,
        withdrawn: false,
    }
}

fn send_to(carrier: &Carrier, topic: &str, to: &str, bytes: &[u8]) {
    let sealed = DidKey::parse(to).map_err(anyhow::Error::from).and_then(|did| Ok(seal(&did, bytes)?));
    match sealed.and_then(|s| carrier.send(topic, &s)) {
        Ok(()) => {}
        Err(e) => eprintln!("sending to {to}: {e:#}"),
    }
}

/// One opened message: a new intent, or the next message of a deal.
#[allow(clippy::too_many_arguments)]
/// Sends a deal's answer and keeps it as its last message. A message the deal cannot take
/// (mostly the user's repeat of one it took: ours was lost) gets the last message again.
fn answered(carrier: &Carrier, topic: &str, deal: &mut Deal, answer: anyhow::Result<Option<Vec<u8>>>) -> anyhow::Result<()> {
    match answer {
        Ok(Some(bytes)) => {
            deal.last_sent = Some(evm_htlc::hex(&bytes));
            send_to(carrier, topic, &deal.user.clone(), &bytes);
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(e) => {
            if let Some(bytes) = deal.last_sent.as_deref().and_then(evm_htlc::parse_hex) {
                send_to(carrier, topic, &deal.user.clone(), &bytes);
            }
            Err(e)
        }
    }
}

fn handle(
    plain: &[u8],
    key: &SigningKey,
    net: Net,
    chains: &Chains,
    offers: &[OfferTerms],
    ids: &[String],
    deals: &mut HashMap<String, Deal>,
    finished: &HashMap<String, u64>,
    carrier: &Carrier,
    topic: &str,
) -> anyhow::Result<()> {
    let now = now_secs();
    if let Ok(intent) = decode::<Intent>(plain, now, net) {
        // An intent seen before (resent, or replayed) never replaces its deal, which would drop
        // the deal's locks and keys mid-swap, nor opens a second one once it is finished.
        let prefix = intent.digest.get(..solver::deal::FINISHED_PREFIX).unwrap_or(&intent.digest);
        if deals.contains_key(&intent.digest) || finished.contains_key(&intent.digest) || finished.contains_key(prefix) || deals.values().any(|d| d.user == intent.signer.to_string()) {
            return Ok(());
        }
        anyhow::ensure!(deals.len() < OPEN_DEALS_MAX, "too many open deals; not quoting");
        // Matched first: an intent for none of our offers spends none of the quote budget.
        let (deliver, premium) = offers
            .iter()
            .zip(ids)
            .find_map(|(t, id)| Some((matches(&offer_of(t, id), &intent.body)?, t.premium.unwrap_or(Amount::new(0)))))
            .context("the intent takes none of our offers")?;
        QUOTED.with(|q| {
            let mut q = q.borrow_mut();
            q.retain(|at| now.saturating_sub(*at) < 60);
            anyhow::ensure!(q.len() < QUOTES_PER_MINUTE, "too many quotes this minute");
            q.push(now);
            Ok(())
        })?;
        // Checked before quoting: a quote already takes a swap key and a secret.
        let adds = if intent.body.want.is_npt() { deliver.units() } else { 0 };
        let exposed: u128 = deals.values().map(Deal::npt_exposure).sum::<u128>() + adds;
        anyhow::ensure!(exposed <= NPT_EXPOSURE_MAX, "NPT tied up in open deals is at its cap; not quoting");
        let (deal, quote) = Deal::quote(intent, deliver, premium, key, net, chains)?;
        send_to(carrier, topic, &deal.user, &quote);
        println!("quoted {}…", &deal.intent_digest()[..12]);
        deals.insert(deal.intent_digest().to_string(), deal);
        return Ok(());
    }
    if let Ok(accept) = decode::<Accept>(plain, now, net) {
        let user = accept.signer.to_string();
        // The cap counts accepted deals: an accept that would pass it is refused before
        // anything is locked.
        let others: u128 = deals.values().filter(|d| d.user != user).map(Deal::npt_exposure).sum();
        let deal = deals.values_mut().find(|d| d.user == user).context("an accept for no deal")?;
        anyhow::ensure!(others + deal.npt_at_stake() <= NPT_EXPOSURE_MAX, "NPT tied up in open deals is at its cap; not taking this accept");
        let answer = deal.on_accept(accept, key, net, chains);
        return answered(carrier, topic, deal, answer);
    }
    if let Ok(locked) = decode::<NptLocked>(plain, now, net) {
        let deal = deals.values_mut().find(|d| d.user == locked.signer.to_string()).context("an NPT lock for no deal")?;
        let answer = deal.on_npt_locked(locked, key, net, chains);
        return answered(carrier, topic, deal, answer);
    }
    if let Ok(locked) = decode::<EvmLocked>(plain, now, net) {
        let deal = deals.values_mut().find(|d| d.user == locked.signer.to_string()).context("an EVM lock for no deal")?;
        let answer = deal.on_evm_locked(locked).map(|()| None);
        return answered(carrier, topic, deal, answer);
    }
    anyhow::bail!("not a message this solver takes")
}
