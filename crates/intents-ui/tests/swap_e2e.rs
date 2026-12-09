//! Whole swaps on local chains: the app's own swap engine (`intents_ui::swap`) as the user,
//! against the solver (`solver::deal`), each with its own `neptune-provider` wallet on the
//! regtest node, and the swap contract at its fixed address on anvil. A local test key
//! stands in for elastOS Wallet on the user's side; messages are sealed and opened exactly
//! as on the carrier, and handed over directly. Both directions, with ETH and a premium
//! posted by the NPT giver (docs/premium.md).
//!
//! Needs `scripts/regtest-node.sh` and `anvil --chain-id 8453 --port 8545 --host 127.0.0.1`
//! running, `scripts/deploy-htlc-local.sh`, and two funded regtest wallets:
//!   NEPTUNE_SWAP_E2E=<user provider data>,<solver provider data> \
//!     cargo test --release -p intents-ui --test swap_e2e -- --ignored --nocapture

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use ed25519_dalek::SigningKey;
use evm_htlc::{hex, Address, HTLC_ADDRESS};
use evm_signer::{Node, Wallet};
use intents_protocol::{decode, open, seal, Accept, Amount, Asset, Chain, DidKey, EvmLocked, Intent, Net, NptLocked, Offer, PROTOCOL_VERSION};
use intents_ui::swap::{Step, Swap};
use serde_json::json;
use solver::deal::{matches, Chains, Deal, Stage};
use solver::neptune::Provider;

// anvil's published test accounts: 1 for the solver, 2 for the user (local chain only).
const SOLVER_EVM_KEY: &str = "59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const USER_EVM_KEY: &str = "5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a";
const NAU: u128 = 4 * 10u128.pow(30);
/// The premium the solver quotes: 0.001 ETH.
const PREMIUM: u128 = 10u128.pow(15);

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// A provider kept running, as the Runtime keeps it: its lock watch ticks while it runs.
struct Running {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

impl Running {
    fn start(data: &str) -> Result<Self> {
        let config = r#"{"networks":[{"id":"neptune-regtest","rpc":"http://127.0.0.1:9797"}],"base_rpc":["http://127.0.0.1:8545"]}"#;
        let mut child = std::process::Command::new("../../target/release/neptune-provider")
            .env("NEPTUNE_PROVIDER_DATA", data)
            .env("NEPTUNE_PROVIDER_CONFIG", config)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()?;
        let (stdin, stdout) = (child.stdin.take().context("stdin")?, child.stdout.take().context("stdout")?);
        Ok(Self { child, stdin, stdout: std::io::BufReader::new(stdout) })
    }

    fn call(&mut self, op: &str, mut body: serde_json::Value) -> Result<serde_json::Value> {
        use std::io::{BufRead, Write};
        body["op"] = json!(op);
        body["network"] = json!("neptune-regtest");
        writeln!(self.stdin, "{body}")?;
        let mut line = String::new();
        self.stdout.read_line(&mut line)?;
        let reply: serde_json::Value = serde_json::from_str(&line)?;
        anyhow::ensure!(reply["status"] == "ok", "{op}: {reply}");
        Ok(reply["data"].clone())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn provider(data: &str) -> Provider {
    Provider {
        binary: "../../target/release/neptune-provider".into(),
        data: data.into(),
        network: "neptune-regtest".into(),
        config: r#"{"networks":[{"id":"neptune-regtest","rpc":"http://127.0.0.1:9797"}]}"#.into(),
    }
}

/// Retries `f` until it gives Some, for up to `secs`.
fn wait<T>(what: &str, secs: u64, mut f: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let start = Instant::now();
    loop {
        if let Some(v) = f()? {
            return Ok(v);
        }
        if start.elapsed() > Duration::from_secs(secs) {
            bail!("timed out waiting for {what}");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

struct World {
    user_npt: Provider,
    solver_npt: Provider,
    evm: Node,
    /// The solver's second endpoint (the same local chain here: the checks run, the plumbing
    /// is what is tested).
    evm2: Node,
    user_wallet: Wallet,
    solver_wallet: Wallet,
    solver_key: SigningKey,
}

impl World {
    fn new() -> Result<Self> {
        let dirs = std::env::var("NEPTUNE_SWAP_E2E").context("NEPTUNE_SWAP_E2E=<user data>,<solver data>")?;
        let (user, solver) = dirs.split_once(',').context("two folders")?;
        let evm = Node::local("http://127.0.0.1:8545")?;
        let code = evm.call("eth_getCode", json!([hex(&HTLC_ADDRESS), "latest"]))?;
        anyhow::ensure!(evm_htlc::is_htlc_code(&evm_htlc::parse_hex(code.as_str().unwrap_or("")).unwrap_or_default()), "run scripts/deploy-htlc-local.sh first");
        Ok(Self {
            user_npt: provider(user),
            solver_npt: provider(solver),
            evm,
            evm2: Node::local("http://127.0.0.1:8545")?,
            user_wallet: Wallet::from_hex(USER_EVM_KEY)?,
            solver_wallet: Wallet::from_hex(SOLVER_EVM_KEY)?,
            solver_key: SigningKey::from_bytes(&[0x5a; 32]),
        })
    }

    fn chains(&self) -> Chains<'_> {
        Chains { neptune: &self.solver_npt, evm: &self.evm, wallet: &self.solver_wallet, evm2: Some(&self.evm2) }
    }

    fn solver_did(&self) -> String {
        DidKey::new(self.solver_key.verifying_key()).to_string()
    }

    /// The solver opens a message the user sealed to it.
    fn to_solver(&self, sealed: &[u8]) -> Result<Vec<u8>> {
        Ok(open(&self.solver_key, sealed)?)
    }

    /// The solver's signed reply, sealed to the user's one-time DID and opened by the swap.
    fn to_user(&self, swap: &Swap, signed: &[u8]) -> Result<Vec<u8>> {
        let sealed = seal(&DidKey::parse(&swap.me())?, signed)?;
        swap.open(&sealed).context("not sealed to the swap")
    }

    fn mine_evm(&self, blocks: u64) -> Result<()> {
        self.evm.call("anvil_mine", json!([format!("0x{blocks:x}")]))?;
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        self.user_npt.sync()?;
        self.solver_npt.sync()
    }
}

fn offer(give: Asset, want: Asset, rate_give: u128, rate_want: u128, min_give: u128, max_give: u128) -> Offer {
    Offer {
        v: PROTOCOL_VERSION,
        id: "ab".repeat(16),
        give,
        want,
        rate_give: Amount::new(rate_give),
        rate_want: Amount::new(rate_want),
        min_give: Amount::new(min_give),
        max_give: Amount::new(max_give),
        expires_at: now() + 1200,
        withdrawn: false,
    }
}

/// Quote and accept, the same in both directions.
fn quote_and_accept(w: &World, intent: Intent, offer: &Offer, user_account: &Address) -> Result<(Swap, Deal)> {
    let (mut swap, sealed) = Swap::start(intent, &w.solver_did(), false, rand_seed(), now()).map_err(anyhow::Error::msg)?;
    let got: intents_protocol::Decoded<Intent> = decode(&w.to_solver(&sealed)?, now(), Net::Test)?;
    let deliver = matches(offer, &got.body).context("the intent takes the offer")?;
    let (mut deal, quote) = Deal::quote(got, deliver, Amount::new(PREMIUM), &w.solver_key, Net::Test, &w.chains())?;
    swap.on_quote(&w.to_user(&swap, &quote)?, now()).map_err(anyhow::Error::msg)?;
    let key = w.user_npt.call("htlc_claim_lock", json!({ "claim_to": !swap.gives_npt }))?;
    let prepared = if swap.gives_npt { Some(w.user_npt.call("htlc_prepare", json!({}))?) } else { None };
    let prepared_ref = prepared.as_ref().map(|p| (p["hash_lock"].as_str().unwrap(), p["swap_id"].as_str().unwrap()));
    let sealed = swap
        .accept(key["claim_lock"].as_str().unwrap(), key["index"].as_u64().unwrap(), key["note_key"].as_str(), Some(&key["claim_to"]), prepared_ref, user_account, now())
        .map_err(anyhow::Error::msg)?;
    let accept: intents_protocol::Decoded<Accept> = decode(&w.to_solver(&sealed)?, now(), Net::Test)?;
    let notice = deal.on_accept(accept, &w.solver_key, Net::Test, &w.chains())?;
    if let Some(notice) = notice {
        // The solver gives NPT: its lock notice goes to the user.
        let request = swap.on_npt_locked(&w.to_user(&swap, &notice)?, now()).map_err(anyhow::Error::msg)?;
        let _ = request;
    }
    Ok((swap, deal))
}

fn rand_seed() -> [u8; 32] {
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).unwrap();
    seed
}

#[test]
#[ignore = "needs the local chains and funded regtest wallets"]
fn the_user_gives_npt_for_eth() -> Result<()> {
    let w = World::new()?;
    w.sync()?;
    let eth = Asset { chain: Chain::Base, symbol: "ETH".into() };
    // The solver gives 0.5 ETH per NPT, 0.1 to 5 ETH a swap.
    let o = offer(eth.clone(), Asset::npt(), 5 * 10u128.pow(17), NAU, 10u128.pow(17), 5 * 10u128.pow(18));
    let intent = o.intent_for("12".repeat(16), Amount::new(3 * NAU / 10), now() + 600).context("intent")?;
    let user_eth_before = w.evm.balance(&w.user_wallet.address)?;
    let (mut swap, mut deal) = quote_and_accept(&w, intent, &o, &w.user_wallet.address)?;
    assert_eq!(swap.step, Step::Accepted);

    // The user locks its NPT (here proven while it waits).
    let npt = intents_ui::intent::ASSETS.iter().find(|a| a.symbol == "NPT").unwrap();
    let mut request = swap.npt_lock_request(&intents_ui::offers_ui::to_text(swap.intent().give_amount.units(), npt), now()).map_err(anyhow::Error::msg)?;
    request["background"] = json!(false);
    let reply = w.user_npt.call("htlc_lock", request)?;
    swap.npt_lock_started(&reply).map_err(anyhow::Error::msg)?;
    let notice = swap.npt_lock_sent(now()).map_err(anyhow::Error::msg)?;
    // The user posts its premium for the solver's coming Base lock, named by its id.
    let (premium_id, poster, lock_by) = swap.premium_terms().map_err(anyhow::Error::msg)?;
    assert_eq!(poster, w.user_wallet.address);
    w.evm.send(&w.user_wallet, &HTLC_ADDRESS, swap.premium(), evm_htlc::post_premium(&premium_id, lock_by))?;
    let locked: intents_protocol::Decoded<NptLocked> = decode(&w.to_solver(&notice)?, now(), Net::Test)?;
    let mut evm_notice = deal.on_npt_locked(locked, &w.solver_key, Net::Test, &w.chains())?;
    // The solver locks on Base once the NPT lock is deep enough on its node.
    let evm_notice = wait("the solver's Base lock", 300, || {
        if evm_notice.is_none() {
            evm_notice = deal.poll(&w.solver_key, Net::Test, &w.chains())?;
        }
        Ok(evm_notice.take())
    })?;
    println!("solver: {}", deal.line);
    // The solver restarts before keeping anything after its last record, made just before
    // its Base lock went out: from the journal it finds that lock by its id and announces
    // it again, never locking twice.
    let digest = deal.intent_digest().to_string();
    let mut deal = Deal::load(&w.solver_npt)?.into_iter().find(|d| d.intent_digest() == digest).context("the deal's record")?;
    let again = wait("the resumed deal's Base lock", 60, || deal.poll(&w.solver_key, Net::Test, &w.chains()))?;
    assert_eq!(again, evm_notice, "the same lock, announced again");
    // The app finds the lock on chain by the id its premium named, notice or not.
    swap.found_evm_lock(&premium_id);
    assert_eq!(swap.step, Step::CheckEvmLock);
    swap.on_evm_locked(&w.to_user(&swap, &evm_notice)?, now()).map_err(anyhow::Error::msg)?;

    // The user reads the lock from the chain, waits for confirmations, then claims.
    let id = swap.evm_id().unwrap();
    assert_eq!(id, premium_id, "the lock the premium named");
    let view = solver::deal::lock_view(&w.evm, &id)?;
    assert_eq!(swap.check_evm_lock(&view, 0, now()), Ok(false));
    w.mine_evm(Chain::Base.confirmations())?;
    assert_eq!(swap.check_evm_lock(&view, Chain::Base.confirmations(), now()), Ok(true));
    let secret = w.user_npt.call("htlc_secret", json!({ "swap_id": swap.swap_id() }))?;
    let tx = swap.claim_tx(&evm_htlc::parse_word(secret["secret"].as_str().unwrap()).unwrap()).map_err(anyhow::Error::msg)?;
    w.evm.send(&w.user_wallet, &tx.to, tx.value, tx.data)?;
    swap.finish("claimed");
    let gained = w.evm.balance(&w.user_wallet.address)? as i128 - user_eth_before as i128;
    println!("user: +{gained} wei (0.15 ETH less gas; the premium came back with the claim)");
    assert!(gained > 14 * 10i128.pow(16), "the user got about 0.15 ETH");
    let premium = solver::deal::premium_view(&w.evm, &id, &w.user_wallet.address)?;
    assert!(premium.bound && premium.settled && premium.amount == PREMIUM, "bound, and paid back with the claim");

    // The solver sees the secret on Base and claims the NPT.
    wait("the solver's NPT claim", 120, || {
        deal.poll(&w.solver_key, Net::Test, &w.chains())?;
        Ok((deal.stage == Stage::Done).then_some(()))
    })?;
    println!("solver: {}", deal.line);
    Ok(())
}

#[test]
#[ignore = "needs the local chains and funded regtest wallets"]
fn the_user_gives_eth_for_npt() -> Result<()> {
    let w = World::new()?;
    w.sync()?;
    let eth = Asset { chain: Chain::Base, symbol: "ETH".into() };
    // The solver gives 2 NPT per 1 ETH, 0.2 to 10 NPT a swap.
    let o = offer(Asset::npt(), eth.clone(), 2 * NAU, 10u128.pow(18), NAU / 5, 10 * NAU);
    let intent = o.intent_for("34".repeat(16), Amount::new(15 * 10u128.pow(16)), now() + 600).context("intent")?;
    let (mut swap, mut deal) = quote_and_accept(&w, intent, &o, &w.user_wallet.address)?;
    assert_eq!(swap.step, Step::CheckNptLock, "the solver locked its NPT at once");

    // The user checks the solver's NPT lock on its own node until it is deep enough; the
    // solver posts its premium for the user's coming Base lock meanwhile.
    wait("the solver's NPT lock deep enough", 300, || {
        deal.poll(&w.solver_key, Net::Test, &w.chains())?;
        let reply = w.user_npt.call("htlc_check", swap.npt_check_request().map_err(anyhow::Error::msg)?)?;
        Ok(swap.npt_checked(&reply, now()).map_err(anyhow::Error::msg)?.then_some(()))
    })?;
    assert_eq!(swap.step, Step::LockingEvm);
    // The solver's premium is there, in full, before the user locks.
    let (premium_id, poster, lock_by) = swap.premium_terms().map_err(anyhow::Error::msg)?;
    assert_eq!(poster, w.solver_wallet.address);
    let premium = wait("the solver's premium", 60, || {
        deal.poll(&w.solver_key, Net::Test, &w.chains())?;
        let p = solver::deal::premium_view(&w.evm, &premium_id, &poster)?;
        Ok((p.amount != 0).then_some(p))
    })?;
    assert!(premium.amount == PREMIUM && premium.lock_by == lock_by && !premium.bound);

    // The user locks its ETH on Base and tells the solver.
    let mut block = 0;
    for tx in swap.evm_lock_txs().map_err(anyhow::Error::msg)? {
        block = w.evm.send(&w.user_wallet, &tx.to, tx.value, tx.data)?.block;
    }
    // Its notice is lost: the solver finds the lock on chain by the id its premium named.
    let notice = swap.evm_lock_sent(block, now()).map_err(anyhow::Error::msg)?;
    let _: intents_protocol::Decoded<EvmLocked> = decode(&w.to_solver(&notice)?, now(), Net::Test)?;

    // The page closes here. The user's wallet, kept running as the Home keeps it, watches the
    // locks and claims the NPT itself once the solver's claim shows the secret (NS-a908f0-09).
    let user_data = std::env::var("NEPTUNE_SWAP_E2E")?.split(',').next().unwrap_or_default().to_string();
    let mut wallet = Running::start(&user_data)?;
    let before = wallet.call("wallet_balance", json!({}))?["balance"]["total"].as_str().unwrap_or_default().to_string();
    let watching = wallet.call("htlc_watch", swap.watch_request().map_err(anyhow::Error::msg)?)?;
    assert_eq!(watching["watching"], true, "{watching}");

    // The solver checks it, waits for confirmations and claims: the secret goes public.
    wait("the solver's claim on Base", 60, || {
        w.mine_evm(1)?;
        deal.poll(&w.solver_key, Net::Test, &w.chains())?;
        Ok((deal.stage == Stage::Done).then_some(()))
    })?;
    println!("solver: {}", deal.line);

    let id = swap.evm_id().unwrap();
    assert_eq!(id, premium_id, "the lock the premium named");
    let premium = solver::deal::premium_view(&w.evm, &id, &w.solver_wallet.address)?;
    assert!(premium.bound && premium.settled, "bound, and back to the solver with its claim");
    let _ = block;

    // No page: the wallet's own watch claims the NPT (a tick every 30 s, then the proof).
    let after = wait("the wallet's own NPT claim", 300, || {
        wallet.call("wallet_sync", json!({}))?;
        let b = wallet.call("wallet_balance", json!({}))?["balance"]["total"].as_str().unwrap_or_default().to_string();
        Ok((b != before).then_some(b))
    })?;
    println!("user NPT, claimed by the wallet with the page closed: {before} → {after}");
    swap.finish("claimed by the wallet");
    Ok(())
}
