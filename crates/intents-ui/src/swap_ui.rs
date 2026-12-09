//! Runs swaps from the page: carries out what each step of the engine (`swap.rs`) needs
//! (provider calls, Wallet transactions, chain reads, sealed messages on the deals topic),
//! feeds the answers back, keeps every swap in the provider's journal after every change, and
//! shows the newest in the swap card. Every open swap in the journal is driven when the page
//! opens, not only the newest: any of them may hold funds.
//!
//! Two rules from the security review shape the steps below: nothing that may hold the other
//! side's money is given up without first looking for the secret on Base, and a Neptune claim
//! or refund counts only once the lock is seen spent on chain.

use std::cell::RefCell;
use std::rc::Rc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use intents_protocol::{NPT_NEVER_LANDED_MS, NPT_SETTLED_DEPTH};
use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};

use crate::evm_leg::{self, Account};
use crate::recover::{self, Recovered};
use crate::swap::{Step, Swap};
use crate::{intent, offers_ui, runtime, wallet_ui, AddressRow, AppWindow, StepRow};

/// How often swaps look for news while they wait.
const POLL_MS: u32 = 5_000;
/// Longer pause after an error, before trying again.
const RETRY_MS: u32 = 30_000;
/// A message without an answer goes out again after this long.
const RESEND_SECS: u64 = 120;
/// A submitted Neptune claim or refund not seen on chain after this long is submitted again.
const RESUBMIT_SECS: u64 = 20 * 60;
/// Seconds before a premium post that has not landed is asked again, and a take-back (never
/// in a hurry, and a Wallet prompt each time) is asked again.
const PREMIUM_RESEND_SECS: u64 = 10 * 60;
const PREMIUM_BACK_SECS: u64 = 60 * 60;

struct Ctx {
    token: Option<String>,
    account: Rc<RefCell<Option<Account>>>,
    /// Every swap this page knows of; the last is the one the card shows.
    swaps: Vec<Swap>,
    running: bool,
    /// Why the journal could not be read or written, for the card.
    trouble: Option<String>,
    /// Finished swaps kept in the journal, for the history in Activity.
    history: Vec<Swap>,
    /// The network whose journal this page has read: until then no new swap is sent, since
    /// an open swap of an earlier page may wait in it.
    resumed: Option<String>,
    /// Swaps known only from the chain (after a restore), and whether their loop runs.
    recovered: Vec<Recovered>,
    recovering: bool,
    /// A Send is being handled: a second press makes no second swap of the same review.
    sending: bool,
}

type Shared = Rc<RefCell<Ctx>>;

pub fn wire(app: &AppWindow, token: Option<String>, account: Rc<RefCell<Option<Account>>>) {
    let state: Shared = Rc::new(RefCell::new(Ctx { token, account, swaps: vec![], running: false, trouble: None, history: vec![], resumed: None, recovered: vec![], recovering: false, sending: false }));
    {
        let (weak, state) = (app.as_weak(), state.clone());
        app.on_send_swap(move || crate::spawn(send(weak.clone(), state.clone())));
    }
    {
        let (weak, state) = (app.as_weak(), state.clone());
        app.on_swap_dismiss(move || {
            let mut s = state.borrow_mut();
            if s.swaps.last().is_some_and(|w| !w.open_ended()) {
                if let Some(done) = s.swaps.pop() {
                    s.history.push(done);
                }
            }
            drop(s);
            render(&weak.unwrap(), &state);
        });
    }
    {
        let (weak, state) = (app.as_weak(), state.clone());
        app.on_swap_resume(move || crate::spawn(resume(weak.clone(), state.clone())));
    }
}

/// Whether the reviewed swap can be sent, and if not, why: for the review sheet.
pub fn send_state(app: &AppWindow, account: Option<&Account>, token: bool) -> (bool, String) {
    if !token {
        return (false, "Open Neptune Swap from Home to send a swap.".into());
    }
    if account.is_none() {
        return (false, "Connect elastOS Wallet first: the Base side runs through it.".into());
    }
    if offers_ui::taken_offer(app).is_none() {
        return (false, "Pick a trader's price first: tap Find best offer, or choose one in Market.".into());
    }
    (true, "It goes straight to the trader, encrypted. Nobody else can read it.".into())
}

fn deals_topic(main_net: bool) -> &'static str {
    if main_net { intents_protocol::DEALS_TOPIC_MAIN } else { intents_protocol::DEALS_TOPIC_TEST }
}

async fn send(weak: Weak<AppWindow>, state: Shared) {
    // Marked before anything waits, cleared however this ends.
    if std::mem::replace(&mut state.borrow_mut().sending, true) {
        return;
    }
    struct Sending(Shared);
    impl Drop for Sending {
        fn drop(&mut self) {
            self.0.borrow_mut().sending = false;
        }
    }
    let _sending = Sending(state.clone());
    let Some(app) = weak.upgrade() else { return };
    let token = state.borrow().token.clone();
    let account = state.borrow().account.borrow().clone();
    let (ready, why) = send_state(&app, account.as_ref(), token.is_some());
    if !ready || state.borrow().swaps.iter().any(Swap::open_ended) {
        app.set_form_error(if ready { "Finish the swap in progress first.".to_string() } else { why }.into());
        return;
    }
    // The journal, not this page's list, says whether a swap is open.
    if state.borrow().resumed != wallet_ui::network(&app) {
        app.set_form_error("Reading your open swaps first; try again in a moment.".into());
        app.invoke_swap_resume();
        return;
    }
    // No swap starts without a second source for Base: every reveal, refund and ending is
    // checked against it.
    if evm_leg::chain_time(&evm_leg::second(evm_leg::BASE), token.as_deref().unwrap_or_default()).await.is_err() {
        app.set_form_error("Swaps need a second source for Base, which this Home does not have yet.".into());
        return;
    }
    let Some(solver) = offers_ui::reviewed_solver(&app) else {
        app.set_form_error("The offer or the amounts changed since the review: review the swap again.".into());
        app.set_review_open(false);
        return;
    };
    let (Some(network), Some(token)) = (wallet_ui::network(&app), token) else { return };
    let form = intent::Form {
        give: app.get_give_index() as usize,
        give_amount: &app.get_give_amount(),
        want: app.get_want_index() as usize,
        want_amount: &app.get_want_amount(),
        ttl: app.get_ttl_index() as usize,
    };
    let now = runtime::now_secs();
    let built = match intent::build(&form, intent::random_id(), now) {
        Ok(built) => built,
        Err(e) => return app.set_form_error(e.into()),
    };
    let mut seed = [0u8; 32];
    if getrandom::getrandom(&mut seed).is_err() {
        return app.set_form_error("No randomness for the one-time DID.".into());
    }
    let main_net = network == "neptune-main";
    if main_net {
        return app.set_form_error("Swaps run on test networks only until an independent audit. Pick a test network.".into());
    }
    drop(app);
    if let Some(ns) = evm_leg::namespace(built.other_chain()) {
        if let Err(e) = evm_leg::require_test_chain(ns, &token).await {
            if let Some(app) = weak.upgrade() {
                app.set_form_error(e.into());
            }
            return;
        }
    }
    let Some(app) = weak.upgrade() else { return };
    let (mut swap, sealed) = match Swap::start(built, &solver, main_net, seed, now) {
        Ok(started) => started,
        Err(e) => return app.set_form_error(e.into()),
    };
    app.set_review_open(false);
    drop(app);
    // Kept before it is sent: a swap the solver may answer is never lost.
    if let Err(e) = save(&token, &network, &swap).await {
        if let Some(app) = weak.upgrade() {
            app.set_form_error(format!("Could not keep the swap: {e}").into());
        }
        return;
    }
    if let Err(e) = deliver(&token, main_net, &swap.id, &sealed).await {
        swap.line = format!("Could not reach the carrier ({e}); trying again.");
    }
    swap.sent(&sealed, now);
    let _ = save(&token, &network, &swap).await;
    state.borrow_mut().swaps.push(swap);
    if let Some(app) = weak.upgrade() {
        render(&app, &state);
    }
    run(weak, state, network, token).await;
}

/// Picks up every open swap from the journal (after the page was closed).
async fn resume(weak: Weak<AppWindow>, state: Shared) {
    let Some(app) = weak.upgrade() else { return };
    let (Some(network), Some(token)) = (wallet_ui::network(&app), state.borrow().token.clone()) else { return };
    drop(app);
    let Some(open) = read_journal(&weak, &state, &network, &token).await else { return };
    // No swap file (a seed imported anew, or a lost file): this wallet's swaps are found on
    // the chain and finished, beside the journal's open swaps (never holding them up).
    let followed: Vec<(Option<String>, Option<String>)> = open.iter().map(|w| (w.swap_id().map(str::to_string), w.hash_lock().map(|h| evm_htlc::hex(&h)))).collect();
    crate::spawn(restore_and_finish(weak.clone(), state.clone(), network.clone(), token.clone(), followed));
    if open.is_empty() || state.borrow().running {
        // A loop already runs: it picks up what the journal holds on its next pass.
        return;
    }
    state.borrow_mut().swaps = open;
    if let Some(app) = weak.upgrade() {
        render(&app, &state);
    }
    run(weak, state, network, token).await;
}

/// Reads the journal: keeps its finished swaps as history, marks it read for this network,
/// and returns its open swaps, oldest deadline first (`None` when it could not be read).
async fn read_journal(weak: &Weak<AppWindow>, state: &Shared, network: &str, token: &str) -> Option<Vec<Swap>> {
    let list = match runtime::provider("swap_list", &json!({ "network": network }), token).await {
        Ok(list) => list,
        Err(e) => {
            state.borrow_mut().trouble = Some(format!("Could not read your swaps: {}", e.message));
            return None;
        }
    };
    let records = list["swaps"].as_object().cloned().unwrap_or_default();
    let mut unreadable = 0;
    let mut open: Vec<Swap> = vec![];
    let mut finished: Vec<Swap> = vec![];
    let mut recovered = vec![];
    for (_, record) in records {
        if let Some(r) = record.get("recovered") {
            match serde_json::from_value::<Recovered>(r.clone()) {
                Ok(r) => recovered.push(r),
                Err(_) => unreadable += 1,
            }
            continue;
        }
        match serde_json::from_value::<Swap>(record) {
            Ok(swap) if swap.open_ended() => open.push(swap),
            Ok(swap) => {
                if completed(&swap) {
                    offers_ui::trust(&swap.solver);
                }
                finished.push(swap);
            }
            Err(_) => unreadable += 1,
        }
    }
    if unreadable > 0 {
        state.borrow_mut().trouble = Some(format!("{unreadable} kept swap record(s) could not be read by this version of the app."));
    }
    {
        let mut s = state.borrow_mut();
        s.history = finished;
        s.resumed = Some(network.to_string());
        for r in recovered {
            if !s.recovered.iter().any(|k| k.id == r.id) {
                s.recovered.push(r);
            }
        }
    }
    if let Some(app) = weak.upgrade() {
        render(&app, state);
    }
    open.sort_by_key(|s| s.intent().expires_at);
    Some(open)
}

/// The restore (when needed), then the swaps known only from the chain, each finished
/// unless an open swap of the journal (`followed`) already drives its lock.
async fn restore_and_finish(weak: Weak<AppWindow>, state: Shared, network: String, token: String, followed: Vec<(Option<String>, Option<String>)>) {
    restore_if_needed(&weak, &state, &network, &token).await;
    for r in state.borrow_mut().recovered.iter_mut().filter(|r| !r.done) {
        if followed.iter().any(|(id, hash)| r.is_for(id.as_deref(), hash.clone())) {
            r.done = true;
            r.line = "Followed by its own swap record.".into();
        }
    }
    if state.borrow().recovered.iter().any(|r| !r.done) {
        finish_recovered(weak, state, network, token).await;
    }
}

/// Runs the provider's restore when the wallet has no swap file, until it reaches the tip,
/// and keeps each swap it found in the journal.
async fn restore_if_needed(weak: &Weak<AppWindow>, state: &Shared, network: &str, token: &str) {
    let status = runtime::provider("wallet_status", &json!({ "network": network }), token).await;
    if !status.is_ok_and(|s| s["wallet"] == true && s["swap_file"] == false) {
        return;
    }
    let show = |line: String| {
        if let Some(app) = weak.upgrade() {
            app.set_recovery_line(line.into());
        }
    };
    show("Looking for swaps of this wallet on the chain…".into());
    let reply = loop {
        match runtime::provider("htlc_restore", &json!({ "network": network }), token).await {
            Ok(reply) if reply["done"] == true => break reply,
            Ok(reply) => show(format!("Looking for swaps of this wallet on the chain… block {} of {}.", reply["at"], reply["tip"])),
            Err(e) => {
                show(format!("Could not look for this wallet's swaps ({}); trying again.", e.message));
                runtime::sleep_ms(RETRY_MS).await;
            }
        }
    };
    let found = recover::from_restore(&reply);
    // A lock found again that the journal keeps already (finished or not) keeps its record.
    let kept = runtime::provider("swap_list", &json!({ "network": network }), token).await.map(|l| l["swaps"].clone()).unwrap_or_default();
    // Kept in the journal, asked again a few times: once the swap file exists, a found lock
    // that was never kept is not found again.
    for r in found.iter().filter(|r| kept.get(&r.id).is_none()) {
        for attempt in 0.. {
            match runtime::provider("swap_save", &json!({ "network": network, "id": r.id, "record": { "recovered": r } }), token).await {
                Ok(_) => break,
                Err(e) if attempt >= 4 => {
                    show(format!("Could not keep a swap found on the chain ({}); it is finished while this page is open.", e.message));
                    break;
                }
                Err(_) => runtime::sleep_ms(RETRY_MS).await,
            }
        }
    }
    show(if found.is_empty() { String::new() } else { format!("{} swap(s) of this wallet found on the chain; finishing them.", found.len()) });
    let mut s = state.borrow_mut();
    // One the journal keeps already is driven (or not, once finished) from that record.
    for r in found.into_iter().filter(|r| kept.get(&r.id).is_none()) {
        if !s.recovered.iter().any(|k| k.id == r.id) {
            s.recovered.push(r);
        }
    }
}

/// Drives the swaps known only from the chain until each is settled.
async fn finish_recovered(weak: Weak<AppWindow>, state: Shared, network: String, token: String) {
    if std::mem::replace(&mut state.borrow_mut().recovering, true) {
        return;
    }
    let waiting = |line: String| {
        if let Some(app) = weak.upgrade() {
            app.set_recovery_line(line.into());
        }
    };
    loop {
        let all = state.borrow().recovered.clone();
        let open: Vec<_> = all.into_iter().filter(|r| !r.done).collect();
        if open.is_empty() {
            break;
        }
        let account = state.borrow().account.borrow().clone();
        let chain_now = evm_leg::chain_time(evm_leg::BASE, &token).await.ok();
        let mut lines = vec![];
        for mut r in open {
            let before = r.clone();
            if let Err(e) = recover::step(&mut r, &network, &token, account.as_ref(), chain_now, &waiting).await {
                r.line = e;
            }
            if r != before {
                let _ = runtime::provider("swap_save", &json!({ "network": network, "id": r.id, "record": { "recovered": r } }), &token).await;
            }
            lines.push(r.line.clone());
            let mut s = state.borrow_mut();
            if let Some(kept) = s.recovered.iter_mut().find(|k| k.id == r.id) {
                *kept = r;
            }
        }
        let left = state.borrow().recovered.iter().filter(|r| !r.done).count();
        waiting(match left {
            0 => String::new(),
            1 => lines.last().cloned().unwrap_or_default(),
            n => format!("{n} swaps from before are being finished. {}", lines.last().cloned().unwrap_or_default()),
        });
        runtime::sleep_ms(POLL_MS * 3).await;
    }
    state.borrow_mut().recovering = false;
}

/// Sends `sealed` on the deals topic under swap `tag`'s own sender id (the gateway makes it
/// from the tag): one launch's swaps do not share a sender id there.
async fn deliver(token: &str, main_net: bool, tag: &str, sealed: &[u8]) -> Result<(), String> {
    let topic = deals_topic(main_net);
    offers_ui::join(topic, token).await?;
    let message = URL_SAFE_NO_PAD.encode(sealed);
    runtime::peer("gossip_send", &json!({ "topic": topic, "message": message, "tag": tag }), token).await.map_err(|e| e.message)?;
    Ok(())
}

/// Sends `sealed` and keeps it to send again while there is no answer.
async fn tell(token: &str, swap: &mut Swap, sealed: &[u8], now: u64) -> Result<(), String> {
    swap.sent(sealed, now);
    deliver(token, swap.main_net, &swap.id, sealed).await
}

/// Everything new on the deals topic (each read consumes it): shared by all open swaps.
async fn inbox(token: &str, main_net: bool) -> Result<Vec<Vec<u8>>, String> {
    let topic = deals_topic(main_net);
    offers_ui::join(topic, token).await?;
    let mut all = vec![];
    for _ in 0..10 {
        // What was read before an error is kept: each read consumes its messages.
        let Ok(reply) = runtime::peer("gossip_recv", &json!({ "topic": topic, "limit": 50 }), token).await else { break };
        let messages = reply["messages"].as_array().cloned().unwrap_or_default();
        all.extend(messages.iter().filter_map(|m| URL_SAFE_NO_PAD.decode(m["content"].as_str()?).ok()));
        if messages.len() < 50 {
            break;
        }
    }
    Ok(all)
}

async fn save(token: &str, network: &str, swap: &Swap) -> Result<(), String> {
    let record = serde_json::to_value(swap).map_err(|e| e.to_string())?;
    runtime::provider("swap_save", &json!({ "network": network, "id": swap.id, "record": record }), token).await.map_err(|e| e.message)?;
    Ok(())
}

async fn provider(op: &str, network: &str, mut body: Value, token: &str) -> Result<Value, String> {
    body["network"] = json!(network);
    runtime::provider(op, &body, token).await.map_err(|e| {
        // A lock or a swap secret waits for the user's approval in elastOS
        // Wallet; the swap asks again on its next pass.
        if e.code == "approval_pending" {
            "Approve this step in elastOS Wallet to continue the swap.".to_string()
        } else {
            e.message
        }
    })
}

/// The Wallet account for this swap's Base side: the one it was accepted with.
fn account_for(state: &Shared, swap: &Swap) -> Result<Account, String> {
    let account = state.borrow().account.borrow().clone().ok_or("Connect elastOS Wallet to continue this swap.")?;
    match swap.account() {
        Some(a) if !a.eq_ignore_ascii_case(&evm_htlc::hex(&account.address)[2..]) => {
            Err("Connect the Wallet account this swap was made with to continue.".into())
        }
        _ => Ok(account),
    }
}

fn namespace(swap: &Swap) -> Result<&'static str, String> {
    evm_leg::namespace(swap.intent().other_chain()).ok_or("elastOS Wallet cannot pay on that chain.".into())
}

enum Job {
    Proving,
    Sent,
    Failed(String),
    /// The provider no longer knows the job (it restarted): the chain decides.
    Gone,
}

async fn job(network: &str, job: &str, token: &str) -> Job {
    match provider("job_status", network, json!({ "job": job }), token).await {
        Ok(v) if v["state"] == "sent" => Job::Sent,
        Ok(v) if v["state"] == "failed" => Job::Failed(v["message"].as_str().unwrap_or("failed").to_string()),
        Ok(_) => Job::Proving,
        Err(_) => Job::Gone,
    }
}

/// The loop: every open swap, one step each per pass, until none is open. Every change is saved.
async fn run(weak: Weak<AppWindow>, state: Shared, network: String, token: String) {
    if std::mem::replace(&mut state.borrow_mut().running, true) {
        return;
    }
    loop {
        // Every open swap in the journal is driven, also one another page added: so the
        // topic is read for all of them, and no message is taken for a swap nobody drives.
        if let Some(open) = read_journal(&weak, &state, &network, &token).await {
            let mut s = state.borrow_mut();
            let new: Vec<Swap> = open.into_iter().filter(|o| !s.swaps.iter().any(|w| w.id == o.id)).collect();
            s.swaps.extend(new);
        }
        let swaps = state.borrow().swaps.clone();
        if !swaps.iter().any(Swap::open_ended) {
            break;
        }
        let now = runtime::now_secs();
        // Each EVM chain's own clock, read once a pass: every deadline on that chain is
        // checked against it.
        let mut clocks: Vec<(&'static str, Option<u64>)> = vec![];
        for ns in [evm_leg::BASE] {
            if swaps.iter().any(|s| s.open_ended() && namespace(s).ok() == Some(ns)) {
                // The later of the two sources' clocks: a refund starts once either is past
                // the refund time (the contract refuses an early one), so one source cannot
                // hold a refund back.
                let first = evm_leg::chain_time(ns, &token).await.ok();
                let second = evm_leg::chain_time(&evm_leg::second(ns), &token).await.ok();
                clocks.push((ns, first.max(second)));
            }
        }
        // One read of the deals topic for all swaps of each network kind.
        let mut mail: Vec<Vec<u8>> = vec![];
        for main_net in [false, true] {
            if swaps.iter().any(|s| s.open_ended() && s.main_net == main_net) {
                mail.extend(inbox(&token, main_net).await.unwrap_or_default());
            }
        }
        let mut trouble = false;
        let mut updated = vec![];
        for mut swap in swaps {
            if !swap.open_ended() {
                updated.push(swap);
                continue;
            }
            let before = swap.clone();
            swap.tick(now);
            let chain_now = namespace(&swap).ok().and_then(|ns| clocks.iter().find(|(n, _)| *n == ns).and_then(|(_, t)| *t));
            if let Some(chain_now) = chain_now {
                swap.tick_chain(chain_now, now);
            }
            let mine: Vec<Vec<u8>> = mail.iter().filter_map(|m| swap.open(m)).collect();
            if let Err(e) = step(&weak, &state, &mut swap, &network, &token, &mine, chain_now, now).await {
                swap.line = e;
                trouble = true;
            }
            if let Some(again) = swap.resend_due(now, RESEND_SECS) {
                let _ = deliver(&token, swap.main_net, &swap.id, &again).await;
            }
            if before.open_ended() && completed(&swap) {
                offers_ui::trust(&swap.solver);
            }
            if swap != before {
                if let Err(e) = save(&token, &network, &swap).await {
                    swap.line = format!("Could not keep this swap's progress ({e}); trying again.");
                    trouble = true;
                }
            }
            updated.push(swap);
        }
        // Swaps added while this pass ran (a new send) stay in.
        let mut s = state.borrow_mut();
        let added: Vec<Swap> = s.swaps.iter().filter(|n| !updated.iter().any(|u| u.id == n.id)).cloned().collect();
        updated.extend(added);
        s.swaps = updated;
        drop(s);
        match weak.upgrade() {
            Some(app) => render(&app, &state),
            None => break,
        }
        runtime::sleep_ms(if trouble { RETRY_MS } else { POLL_MS }).await;
    }
    state.borrow_mut().running = false;
}

/// The secret a claim of lock `id` shows on either Base source: a source that hides it, or
/// cannot be read, changes nothing while the other answers.
async fn secret_on_either(ns: &str, id: &evm_htlc::Word, hash_lock: &evm_htlc::Word, from: u64, token: &str) -> Result<Option<evm_htlc::Word>, String> {
    let first = evm_leg::claimed_secret(ns, id, hash_lock, from, token).await;
    if let Ok(Some(secret)) = first {
        return Ok(Some(secret));
    }
    match (first, evm_leg::claimed_secret(&evm_leg::second(ns), id, hash_lock, from, token).await) {
        (_, Ok(Some(secret))) => Ok(Some(secret)),
        (Err(e), Err(_)) => Err(e),
        _ => Ok(None),
    }
}

/// Gives NPT: posts the user's premium for the trader's Base lock before that lock is made
/// (docs/premium.md). Only while it can still bind, and never once the lock exists.
async fn post_premium(state: &Shared, swap: &mut Swap, network: &str, token: &str, chain_now: u64, now: u64, waiting: &dyn Fn(String)) -> Result<(), String> {
    let ns = namespace(swap)?;
    let (id, poster, lock_by) = swap.premium_terms()?;
    if evm_leg::premium_view(ns, &id, &poster, token).await?.poster != [0; 20] {
        return Ok(());
    }
    if chain_now + crate::swap::APPROVAL_SECS >= lock_by || swap.premium_sent.is_some_and(|at| now < at + PREMIUM_RESEND_SECS) {
        return Ok(());
    }
    if evm_leg::lock_view(ns, &id, token).await?.sender != [0; 20] {
        return Ok(());
    }
    let account = account_for(state, swap)?;
    swap.premium_sent = Some(now);
    save(token, network, swap).await?;
    waiting("Post the swap premium: approve it in the Wallet app…".into());
    // Asked in the background, so the Wallet prompt holds up no other step; whether it landed
    // is read from the contract on a later pass.
    broadcast_in_background(ns, account, evm_leg::post_premium_tx(&id, swap.premium(), lock_by), token);
    Ok(())
}

/// Gives NPT: takes the user's premium back once it can no longer bind (the trader never
/// locked in time).
async fn premium_back(state: &Shared, swap: &mut Swap, network: &str, token: &str, chain_now: u64, now: u64, waiting: &dyn Fn(String)) -> Result<(), String> {
    let ns = namespace(swap)?;
    let (id, poster, _) = swap.premium_terms()?;
    let view = evm_leg::premium_view(ns, &id, &poster, token).await?;
    if view.poster == [0; 20] || view.bound || view.settled || chain_now <= view.lock_by || swap.premium_back_sent.is_some_and(|at| now < at + PREMIUM_BACK_SECS) {
        return Ok(());
    }
    let account = account_for(state, swap)?;
    swap.premium_back_sent = Some(now);
    save(token, network, swap).await?;
    waiting("Take back the swap premium: approve it in the Wallet app…".into());
    broadcast_in_background(ns, account, evm_leg::premium_back_tx(&id, &poster), token);
    Ok(())
}

/// Asks Wallet for `tx` and broadcasts it, in the background: the step that asks goes on at
/// once. Its outcome is read from the chain, never from this task.
fn broadcast_in_background(ns: &str, account: Account, tx: evm_leg::Tx, token: &str) {
    let (ns, token) = (ns.to_string(), token.to_string());
    crate::spawn(async move {
        let _ = evm_leg::broadcast(&ns, &account, &tx, &token, &|_: String| {}, None).await;
    });
}

/// One pass over a swap's current step. `mine` are the messages sealed to it.
#[allow(clippy::too_many_arguments)]
async fn step(
    weak: &Weak<AppWindow>,
    state: &Shared,
    swap: &mut Swap,
    network: &str,
    token: &str,
    mine: &[Vec<u8>],
    chain_now: Option<u64>,
    now: u64,
) -> Result<(), String> {
    let base_clock = || chain_now.ok_or("Could not read Base's clock; trying again.".to_string());
    let waiting = |line: String| {
        if let Some(app) = weak.upgrade() {
            app.set_swap_line(line.into());
        }
    };
    match swap.step {
        Step::Asked => {
            for m in mine {
                if swap.on_quote(m, now).is_ok() {
                    break;
                }
            }
        }
        Step::Quoted => {
            evm_leg::require_test_chain(namespace(swap)?, token).await?;
            let account = account_for(state, swap)?;
            // A user who receives NPT gets claim-to terms with its key (docs/watchtower.md).
            let key = provider("htlc_claim_lock", network, json!({ "claim_to": !swap.gives_npt }), token).await?;
            let claim_lock = key["claim_lock"].as_str().ok_or("no swap key")?.to_string();
            let index = key["index"].as_u64().ok_or("no swap key index")?;
            let prepared = if swap.gives_npt { Some(provider("htlc_prepare", network, json!({}), token).await?) } else { None };
            let prepared_ref = prepared.as_ref().and_then(|p| Some((p["hash_lock"].as_str()?, p["swap_id"].as_str()?)));
            if swap.gives_npt && prepared_ref.is_none() {
                return Err("The provider made no swap secret.".into());
            }
            if !swap.gives_npt {
                swap.height_at_accept = provider("status", network, json!({}), token).await.ok().and_then(|s| s["height"].as_u64());
            }
            let sealed = swap.accept(&claim_lock, index, key["note_key"].as_str(), Some(&key["claim_to"]), prepared_ref, &account.address, now)?;
            // Kept, with the message to send again, before the accept leaves: it commits.
            swap.sent(&sealed, now);
            save(token, network, swap).await?;
            deliver(token, swap.main_net, &swap.id, &sealed).await?;
        }
        Step::Accepted => {
            if swap.quote_expired(now) {
                // The provider says whether a lock went out; the clock alone never decides.
                let status = provider("htlc_status", network, json!({ "swap_id": swap.swap_id() }), token).await.ok();
                // Waiting here is no trouble: the line says what it waits for.
                let _ = swap.accepted_after_expiry(status.as_ref(), now);
                return Ok(());
            }
            let npt = intent::ASSETS.iter().find(|a| a.symbol == "NPT").ok_or("no NPT")?;
            let text = offers_ui::to_text(swap.intent().give_amount.units(), npt);
            let request = swap.npt_lock_request(&text, now)?;
            // Kept before the request goes out, and not sent if it cannot be kept.
            swap.lock_asked(&request);
            save(token, network, swap).await?;
            // The provider answers a repeated request for this swap with the same lock.
            let reply = provider("htlc_lock", network, request, token).await?;
            swap.npt_lock_started(&reply)?;
        }
        Step::LockingNpt => {
            let sent = match swap.job.clone() {
                Some(id) => match job(network, &id, token).await {
                    Job::Sent => true,
                    Job::Proving => false,
                    Job::Failed(e) => {
                        swap.npt_lock_failed(&e);
                        return Ok(());
                    }
                    Job::Gone => {
                        swap.job = None;
                        false
                    }
                },
                None => provider("htlc_status", network, json!({ "swap_id": swap.swap_id() }), token).await?["found"] == true,
            };
            if sent {
                let sealed = swap.npt_lock_sent(now)?;
                tell(token, swap, &sealed, now).await?;
            }
        }
        Step::AwaitEvmLock | Step::CheckEvmLock => {
            // The premium never holds up the swap: its errors only show.
            if let (Step::AwaitEvmLock, true, Some(chain_now)) = (swap.step, swap.premium() != 0, chain_now) {
                if let Err(e) = post_premium(state, swap, network, token, chain_now, now, &waiting).await {
                    swap.line = format!("Premium: {e}");
                }
            }
            for m in mine {
                if swap.on_evm_locked(m, now).is_ok() {
                    break;
                }
            }
            // The trader's lock is looked for on chain too, by the id its terms give: a lock
            // whose notice never comes is still claimed (never left to refund with the premium).
            if swap.step == Step::AwaitEvmLock {
                if let (Ok((id, _, _)), Ok(ns)) = (swap.premium_terms(), namespace(swap)) {
                    if evm_leg::lock_view(ns, &id, token).await.is_ok_and(|v| v.sender != [0; 20]) {
                        swap.found_evm_lock(&id);
                    }
                }
            }
            if swap.step == Step::CheckEvmLock {
                let ns = namespace(swap)?;
                evm_leg::check_contract(ns, token).await?;
                let id = swap.evm_id().ok_or("no Base lock")?;
                let latest = evm_leg::latest_block(ns, token).await?;
                // About two days of Base blocks back: a page closed for a long while still finds it.
                swap.watch_from(latest.saturating_sub(evm_htlc::LOG_PAGE * 45));
                let view = evm_leg::lock_view(ns, &id, token).await?;
                // Confirmations from this lock's own `Locked` log, read on every pass: never a
                // block kept for an earlier lock id, and a lock a reorganisation moved counts
                // from its new block.
                let locked_at = evm_leg::locked_block(ns, &id, swap.evm_from_block(), token).await?.ok_or("The trader's Base lock is not on chain yet.")?;
                // The second source must show the same lock in the same block; depth is the
                // lesser of the two.
                let ns2 = evm_leg::second(ns);
                let view2 = evm_leg::lock_view(&ns2, &id, token).await?;
                let locked_at2 = evm_leg::locked_block(&ns2, &id, swap.evm_from_block(), token).await?;
                if view2 != view || locked_at2 != Some(locked_at) {
                    return Err("The two Base sources disagree about the trader's lock; not claiming. Reading again.".into());
                }
                let latest = latest.min(evm_leg::latest_block(&ns2, token).await?);
                let _ = swap.check_evm_lock(&view, latest.saturating_sub(locked_at) + 1, base_clock()?);
            }
        }
        Step::Claiming => {
            let ns = namespace(swap)?;
            let id = swap.evm_id().ok_or("no Base lock")?;
            let view = match evm_leg::lock_view(ns, &id, token).await {
                Ok(view) => view,
                // The endpoint never holds the NPT refund back.
                Err(_) if swap.leave_claiming_for_refund(now) => return Ok(()),
                Err(e) => return Err(e),
            };
            if view.spent {
                // Spent by a claim (a Claimed log under this hash lock) or by the solver's refund.
                // Whatever cannot be read or does not agree yet, the NPT refund is never held
                // back: from its time the swap takes its NPT back (and finds a claim of it
                // there, if the trader claimed).
                let hash_lock = swap.hash_lock().ok_or("no hash lock")?;
                let ns2 = evm_leg::second(ns);
                let outcome: Result<(), String> = async {
                    if secret_on_either(ns, &id, &hash_lock, swap.evm_from_block(), token).await?.is_some() {
                        // Done once the claim is deep enough that no re-org can undo it, on both
                        // sources.
                        let at = evm_leg::claimed_block(ns, &id, swap.evm_from_block(), token).await?.ok_or("Reading the claim's block; trying again.")?;
                        let at2 = evm_leg::claimed_block(&ns2, &id, swap.evm_from_block(), token).await?.ok_or("The second Base source does not show the claim yet.")?;
                        let latest = evm_leg::latest_block(ns, token).await?.min(evm_leg::latest_block(&ns2, token).await?);
                        let depth = latest.saturating_sub(at.max(at2)) + 1;
                        let needed = swap.intent().other_chain().confirmations();
                        if depth >= needed {
                            swap.finish(format!("Swap complete: {} is in your Wallet account.", swap.want_label()));
                        } else {
                            swap.line = format!("Claimed on Base; waiting for confirmations ({depth}/{needed}).");
                        }
                        Ok(())
                    } else if evm_leg::refunded(ns, &id, swap.evm_from_block(), token).await? && evm_leg::refunded(&ns2, &id, swap.evm_from_block(), token).await? {
                        // Refunded by the solver, on both sources: wait for the NPT refund at its timeout.
                        swap.step = Step::CheckEvmLock;
                        swap.line = "The trader took its Base lock back. Your NPT comes back after its timeout.".into();
                        Ok(())
                    } else {
                        // Spent, but no log says how yet (the logs lag, or the sources disagree).
                        Err("The Base lock is spent; waiting for the chain's logs.".into())
                    }
                }
                .await;
                return match outcome {
                    Err(_) if swap.step == Step::Claiming && swap.leave_claiming_for_refund(now) => Ok(()),
                    other => other,
                };
            }
            if swap.leave_claiming_for_refund(now) {
                return Ok(());
            }
            // A claim already out: give it time to be mined before asking again.
            if let Some(hash) = swap.claim_hash.clone().filter(|h| evm_htlc::parse_word(h).is_some()) {
                if evm_leg::wait_mined(ns, &hash, &format!("Claim {}", swap.want_label()), token, &waiting).await.is_ok() {
                    swap.line = "Claimed on Base; waiting for confirmations.".into();
                    return Ok(());
                }
            }
            let account = account_for(state, swap)?;
            let secret = provider("htlc_secret", network, json!({ "swap_id": swap.swap_id() }), token).await?;
            let secret = secret["secret"].as_str().and_then(evm_htlc::parse_word).ok_or("the provider has no secret")?;
            let tx = swap.claim_tx(&secret)?;
            // Checked right before each request, with Base's clock and the computer's; kept as
            // asked before it is asked. The claim names its gas, so its calldata (the secret)
            // reaches no endpoint until it is approved and judged safe again.
            let ns2 = evm_leg::second(ns);
            // The first: nothing of it was ever sent. Once a send was asked (even with its
            // answer lost) the secret counts as out.
            let first = swap.claim_hash.is_none();
            let chain_time = if first {
                // Both sources must show the same unspent lock, deep enough, read on this very
                // pass, and "too late" takes the later of their clocks. No first claim is
                // asked for without the second source.
                if evm_leg::lock_view(&ns2, &id, token).await? != view {
                    return Err("The two Base sources disagree about the trader's lock; not claiming yet.".into());
                }
                let at = evm_leg::locked_block(ns, &id, swap.evm_from_block(), token).await?.ok_or("Reading the trader's Base lock again…")?;
                let at2 = evm_leg::locked_block(&ns2, &id, swap.evm_from_block(), token).await?;
                let latest = evm_leg::latest_block(ns, token).await?.min(evm_leg::latest_block(&ns2, token).await?);
                let needed = swap.intent().other_chain().confirmations();
                if at2 != Some(at) || latest.saturating_sub(at) + 1 < needed {
                    return Err("The trader's Base lock is not deep enough on both sources yet; not claiming.".into());
                }
                evm_leg::chain_time(ns, token).await?.max(evm_leg::chain_time(&ns2, token).await?)
            } else {
                // Asked again once the secret may be out: on the first source's clock alone,
                // never held back by the second.
                evm_leg::chain_time(ns, token).await?
            };
            swap.ready_to_reveal(&view, chain_time, runtime::now_secs())?;
            save(token, network, swap).await?;
            let judge = swap.clone();
            let still_safe = move |chain_now: u64| judge.still_safe_to_send(first, chain_now, runtime::now_secs());
            // Approved first (declined or too late: nothing went out); then marked as out and
            // kept, and only then sent.
            let request_id = evm_leg::approve(ns, &account, &tx, token, &waiting, Some(&still_safe)).await?;
            if first {
                swap.claim_broadcast(String::new());
                save(token, network, swap).await?;
            }
            let hash = evm_leg::send_approved(&request_id, &tx.what, token, &waiting).await?;
            swap.claim_broadcast(hash.clone());
            save(token, network, swap).await?;
            evm_leg::wait_mined(ns, &hash, &tx.what, token, &waiting).await?;
            // Counted done once the claim is deep enough (the spent path above).
            swap.line = "Claimed on Base; waiting for confirmations.".into();
        }
        Step::AwaitNptLock | Step::CheckNptLock => {
            if swap.step == Step::AwaitNptLock {
                for m in mine {
                    if let Ok(request) = swap.on_npt_locked(m, now) {
                        let reply = provider("htlc_check", network, request, token).await?;
                        swap.npt_checked(&reply, base_clock()?.max(now))?;
                        break;
                    }
                }
            } else {
                let reply = provider("htlc_check", network, swap.npt_check_request()?, token).await?;
                swap.npt_checked(&reply, base_clock()?.max(now))?;
            }
        }
        Step::LockingEvm => {
            let ns = namespace(swap)?;
            evm_leg::check_contract(ns, token).await?;
            let id = swap.planned_evm_id()?;
            // Landed already (the page closed before it could say so)?
            if evm_leg::lock_view(ns, &id, token).await?.sender != [0; 20] {
                let sealed = swap.evm_lock_sent(swap.evm_from_block(), now)?;
                tell(token, swap, &sealed, now).await?;
                return Ok(());
            }
            if swap.lock_broadcast {
                // Sent before: never send again; watch until its refund time, when a lock that
                // has not landed cannot land any more.
                let ns2 = evm_leg::second(ns);
                let on_second = evm_leg::lock_view(&ns2, &id, token).await?.sender != [0; 20];
                // Past the refund time on both sources' clocks: one running ahead never ends
                // a lock that may still land.
                let both_past = match (evm_leg::chain_time(ns, token).await, evm_leg::chain_time(&ns2, token).await) {
                    (Ok(a), Ok(b)) => swap.evm_refund_after().is_some_and(|at| a.min(b) > at),
                    _ => false,
                };
                if !on_second && both_past {
                    swap.step = Step::Failed;
                    swap.line = "Your Base lock never landed; nothing of yours was locked. The trader's NPT goes back to it.".into();
                } else {
                    swap.line = "Waiting for your Base lock to land…".into();
                }
                return Ok(());
            }
            evm_leg::require_test_chain(ns, token).await?;
            if !swap.evm_lock_in_time(base_clock()?.max(now)) {
                swap.step = Step::Failed;
                swap.line = "Too late to lock on Base safely; nothing of yours was locked there. The trader's NPT goes back to it.".into();
                return Ok(());
            }
            // A quoted premium: the user locks only once the trader's premium for this lock is
            // posted, in full, still able to bind.
            if swap.premium() != 0 {
                let (id, poster, lock_by) = swap.premium_terms()?;
                let view = evm_leg::premium_view(ns, &id, &poster, token).await?;
                if !(view.amount >= swap.premium() && view.lock_by >= lock_by && !view.bound && !view.settled) {
                    if base_clock()?.max(now) + crate::swap::APPROVAL_SECS > lock_by {
                        swap.step = Step::Failed;
                        swap.line = "The trader posted no premium in time; nothing of yours was locked on Base. The trader's NPT goes back to it.".into();
                        return Ok(());
                    }
                    return Err("Waiting for the trader's premium on Base…".into());
                }
            }
            // The trader's NPT lock checked again right before ours goes out: still there, deep,
            // and spendable (its membership proof verifies: a block composer can freeze a lock).
            let again = provider("htlc_check", network, swap.npt_check_request()?, token).await?;
            if again["deep_enough"] != true {
                return Err("Checking the trader's NPT lock again before locking yours…".into());
            }
            let account = account_for(state, swap)?;
            // Where to look for the solver's claim from, kept before the lock goes out.
            swap.watch_from(evm_leg::latest_block(ns, token).await?);
            // The wallet watches the lock this swap's terms give before it goes out: a page
            // closed right after the broadcast still has its NPT claimed.
            if !swap.watched {
                if let Ok(reply) = provider("htlc_watch", network, swap.watch_request()?, token).await {
                    swap.watched = reply["watching"] == true;
                }
            }
            save(token, network, swap).await?;
            // A token's approval first: declined, nothing is locked and it is asked again.
            let txs = swap.evm_lock_txs()?;
            let (lock, approvals) = txs.split_last().ok_or("no lock to send")?;
            for tx in approvals {
                evm_leg::send(ns, &account, tx, token, &waiting).await?;
            }
            // Marked as sent once the lock itself is broadcast (or may be): a lock asked again
            // is the same lock (its id follows from its terms), which the contract takes once.
            let hash = match evm_leg::broadcast(ns, &account, lock, token, &waiting, None).await {
                Ok(hash) => hash,
                Err(evm_leg::SendError::NotSent(e)) => return Err(e),
                Err(evm_leg::SendError::Unknown(e)) => {
                    swap.lock_broadcast = true;
                    save(token, network, swap).await?;
                    return Err(e);
                }
            };
            swap.lock_broadcast = true;
            save(token, network, swap).await?;
            let block = evm_leg::wait_mined(ns, &hash, &lock.what, token, &waiting).await?.block;
            let sealed = swap.evm_lock_sent(block, now)?;
            tell(token, swap, &sealed, now).await?;
        }
        Step::AwaitSecret | Step::RefundingEvm => {
            // The wallet watches the locks too, so the NPT is claimed with this page closed. An
            // older provider without the watch changes nothing: the page claims as before.
            if !swap.watched {
                if let Ok(reply) = provider("htlc_watch", network, swap.watch_request()?, token).await {
                    swap.watched = reply["watching"] == true;
                }
            }
            if swap.step == Step::AwaitSecret {
                let until = swap.present_until().unwrap_or_default();
                swap.line = if swap.watched {
                    format!("Locked on Base. Keep this Home running until {until}: your wallet claims your NPT as soon as the trader takes its side, also with Neptune Swap closed.")
                } else {
                    format!("Locked on Base. Keep Neptune Swap open until {until}: it claims your NPT as soon as the trader takes its side (this Home's wallet cannot read Base to do it alone).")
                };
            }
            let ns = namespace(swap)?;
            let (id, hash_lock) = (swap.evm_id().ok_or("no Base lock")?, swap.hash_lock().ok_or("no hash lock")?);
            // Always look for the secret first: a claim in the last block before the refund
            // time still pays the solver, so the NPT must be claimed.
            if let Some(secret) = secret_on_either(ns, &id, &hash_lock, swap.evm_from_block(), token).await? {
                let request = swap.npt_claim_request(&secret)?;
                let reply = provider("htlc_claim", network, request, token).await?;
                swap.job = reply["job"].as_str().map(str::to_string);
                swap.submitted_at = Some(now);
                return Ok(());
            }
            if swap.step == Step::RefundingEvm {
                let ns2 = evm_leg::second(ns);
                let view = evm_leg::lock_view(ns, &id, token).await?;
                // The second source can confirm an ending; it never holds the refund back.
                let view2 = evm_leg::lock_view(&ns2, &id, token).await.ok();
                let latest2 = evm_leg::latest_block(&ns2, token).await.ok();
                let latest = evm_leg::latest_block(ns, token).await?.min(latest2.unwrap_or(u64::MAX));
                let needed = swap.intent().other_chain().confirmations();
                if view.sender == [0; 20] && view2.as_ref().is_some_and(|v| v.sender == [0; 20]) {
                    // No such lock on chain (a reorganisation dropped it): nothing to refund. Ended
                    // only once it read absent for the confirmation depth, and only after the
                    // trader's NPT refund time: until then a claim of it may still show up.
                    let since = *swap.absent_since.get_or_insert(latest);
                    let refund_after = swap.evm_refund_after().unwrap_or(0);
                    if latest.saturating_sub(since) + 1 < needed || swap.neptune_refund_ms().is_some_and(|ms| now * 1000 < ms) {
                        swap.line = "Your Base lock was not found on chain; still watching for it and for a claim of it.".into();
                        return Ok(());
                    }
                    swap.lock_absent = true;
                    swap.fail(format!(
                        "Your Base lock was not found on chain, so nothing was refunded. If it ever appears, anyone may refund it at the swap contract {} (lock id {}) from {}.",
                        evm_htlc::hex(&evm_htlc::HTLC_ADDRESS),
                        evm_htlc::hex(&id),
                        runtime::format_time(refund_after * 1000)
                    ));
                    return Ok(());
                }
                swap.absent_since = None;
                if view.spent {
                    // Spent: finished only on a Refunded log deep enough; otherwise a claim's log
                    // is late and the secret is looked for again.
                    let refunded2 = evm_leg::refunded_block(&ns2, &id, swap.evm_from_block(), token).await.ok().flatten();
                    if let (Some(at), Some(at2), true) = (evm_leg::refunded_block(ns, &id, swap.evm_from_block(), token).await?, refunded2, latest2.is_some()) {
                        let depth = latest.saturating_sub(at.max(at2)) + 1;
                        if depth >= needed {
                            swap.finish(format!("{} is back in your Wallet account. The swap did not happen.", swap.give_label()));
                        } else {
                            swap.line = format!("Your Base refund is in a block; waiting for confirmations ({depth}/{needed}).");
                        }
                        return Ok(());
                    }
                    return Err("The Base lock is spent; reading the chain again for the secret.".into());
                }
                if view.sender == [0; 20] {
                    return Err("Your Base lock does not show on the first source; reading again.".into());
                }
                let account = account_for(state, swap)?;
                evm_leg::send(ns, &account, &swap.evm_refund_tx()?, token, &waiting).await?;
                swap.line = "Your Base refund is sent; waiting for confirmations.".into();
            }
        }
        Step::ClaimingNpt => {
            if let Some(id) = swap.job.clone() {
                match job(network, &id, token).await {
                    Job::Proving => return Ok(()),
                    Job::Sent | Job::Gone => swap.job = None,
                    Job::Failed(e) => {
                        swap.job = None;
                        swap.submitted_at = None;
                        swap.line = format!("The NPT claim failed ({e}); trying again.");
                    }
                }
            }
            let note = swap.npt_note().ok_or("no lock note")?;
            let spent = provider("htlc_spent", network, json!({ "note": note, "from_height": swap.npt_from_height() }), token).await?;
            if spent["spent"] == true {
                let depth = spent["depth"].as_u64().unwrap_or(0);
                if spent["by_claim"] != true {
                    swap.finish("The NPT lock was refunded to its giver, not claimed by you. Check your Neptune wallet.");
                } else if depth >= NPT_SETTLED_DEPTH {
                    swap.finish(format!("Swap complete: {} is in your Neptune wallet.", swap.want_label()));
                } else {
                    swap.line = format!("Your NPT claim is in a block; waiting for confirmations ({depth}/{NPT_SETTLED_DEPTH}).");
                }
                return Ok(());
            }
            if swap.submitted_at.is_none_or(|at| now >= at + RESUBMIT_SECS) {
                // Claim (again): the secret is public on Base.
                let secret = match swap.secret.as_deref().and_then(evm_htlc::parse_word) {
                    Some(secret) => secret,
                    None => {
                        let ns = namespace(swap)?;
                        let (id, hash_lock) = (swap.evm_id().ok_or("no Base lock")?, swap.hash_lock().ok_or("no hash lock")?);
                        secret_on_either(ns, &id, &hash_lock, swap.evm_from_block(), token).await?.ok_or("The secret is not on Base yet.")?
                    }
                };
                let request = swap.npt_claim_request(&secret)?;
                let reply = provider("htlc_claim", network, request, token).await?;
                swap.job = reply["job"].as_str().map(str::to_string);
                swap.submitted_at = Some(now);
            }
        }
        Step::RefundingNpt => {
            // Once the refund is under way; the prompt runs in the background.
            if let (true, true, Some(chain_now)) = (swap.premium() != 0, swap.submitted_at.is_some(), chain_now) {
                if let Err(e) = premium_back(state, swap, network, token, chain_now, now, &waiting).await {
                    swap.line = format!("Premium: {e}");
                }
            }
            if let Some(id) = swap.job.clone() {
                match job(network, &id, token).await {
                    Job::Proving => return Ok(()),
                    Job::Sent | Job::Gone => swap.job = None,
                    Job::Failed(e) => {
                        swap.job = None;
                        swap.submitted_at = None;
                        swap.line = format!("The NPT refund failed ({e}); trying again.");
                    }
                }
            }
            let spent = provider("htlc_spent", network, json!({ "swap_id": swap.swap_id() }), token).await?;
            if spent["spent"] == true && spent["by_claim"] == true {
                // The trader claimed the NPT with the secret: our claim on Base went out. Its
                // Claimed log (or its receipt, while the logs lag) says whether it landed.
                return claimed_after_all(swap, token, &spent).await;
            }
            if spent["spent"] == true {
                let depth = spent["depth"].as_u64().unwrap_or(0);
                if depth >= NPT_SETTLED_DEPTH {
                    swap.finish("Your NPT is back in your wallet. The swap did not happen.");
                } else {
                    swap.line = format!("Your NPT refund is in a block; waiting for confirmations ({depth}/{NPT_SETTLED_DEPTH}).");
                }
                return Ok(());
            }
            // A lock that never reached the chain: decided only when this Home's node has blocks
            // from well past the refund time (a node behind or syncing knows too little).
            // Then it is made impossible (an input it spends is spent back), and the swap ends
            // only once that spend is settled: a lock held back by a node could still land.
            let tip_at = spent["tip_at_ms"].as_u64().unwrap_or(0);
            if spent["found"] == false && swap.neptune_refund_ms().is_some_and(|ms| tip_at > ms + NPT_NEVER_LANDED_MS) {
                let swap_id = swap.swap_id().ok_or("no NPT lock of yours")?.to_string();
                let opened = swap.neptune_refund_ms().unwrap_or(0) + NPT_NEVER_LANDED_MS;
                let fee = intents_protocol::npt_refund_fee(now * 1000, opened);
                let cancel = provider("htlc_cancel", network, json!({ "swap_id": swap_id, "fee": fee, "background": true }), token).await?;
                if cancel["input_spent"] == true {
                    let depth = cancel["depth"].as_u64().unwrap_or(0);
                    if depth >= NPT_SETTLED_DEPTH {
                        swap.finish("Your NPT lock never reached the chain, and now it cannot: your NPT stayed in your wallet.");
                    } else {
                        swap.line = format!("Your NPT lock did not reach the chain; making sure it never can ({depth}/{NPT_SETTLED_DEPTH}).");
                    }
                    return Ok(());
                }
                if cancel["lock_found"] != true {
                    swap.job = cancel["job"].as_str().map(str::to_string).or(swap.job.take());
                    swap.line = "Your NPT lock did not reach the chain; making sure it never can.".into();
                    return Ok(());
                }
            }
            if swap.submitted_at.is_none_or(|at| now >= at + RESUBMIT_SECS) {
                let reply = provider("htlc_refund", network, swap.npt_refund_request(now)?, token).await?;
                swap.job = reply["job"].as_str().map(str::to_string);
                swap.submitted_at = Some(now);
            }
        }
        Step::Done | Step::Failed => {}
    }
    Ok(())
}

/// Gives NPT, and the trader claimed the NPT: the swap is complete if our claim on Base
/// landed, and lost if it did not.
async fn claimed_after_all(swap: &mut Swap, token: &str, spent: &Value) -> Result<(), String> {
    let lost = "The trader claimed your NPT and your claim on Base did not land.";
    let (Ok(ns), Some(id)) = (namespace(swap), swap.evm_id()) else {
        swap.fail(lost);
        return Ok(());
    };
    // Both Base sources decide: done only when both show our claim deep enough, lost only when
    // neither shows it (a source that cannot be read decides nothing).
    let ns2 = evm_leg::second(ns);
    let first = evm_leg::claimed_block(ns, &id, swap.evm_from_block(), token).await?;
    let second = evm_leg::claimed_block(&ns2, &id, swap.evm_from_block(), token).await?;
    match (first, second) {
        (Some(at), Some(at2)) => {
            let latest = evm_leg::latest_block(ns, token).await?.min(evm_leg::latest_block(&ns2, token).await?);
            let depth = latest.saturating_sub(at.max(at2)) + 1;
            let needed = swap.intent().other_chain().confirmations();
            if depth >= needed {
                swap.finish(format!("Swap complete: {} is in your Wallet account.", swap.want_label()));
            } else {
                swap.line = format!("Claimed on Base; waiting for confirmations ({depth}/{needed}).");
            }
            return Ok(());
        }
        (Some(_), None) | (None, Some(_)) => return Err("One Base source shows your claim and the other does not yet; reading both again.".into()),
        (None, None) => {}
    }
    let hash = swap.claim_hash.clone().filter(|h| evm_htlc::parse_word(h).is_some());
    let landed = match &hash {
        Some(hash) => evm_leg::receipt(ns, hash, token).await,
        None => None,
    };
    if landed == Some(true) {
        return Err("Claimed on Base; waiting for the chain's logs.".into());
    }
    // Settled on Neptune and still no claim of ours on Base.
    if spent["depth"].as_u64().unwrap_or(0) >= NPT_SETTLED_DEPTH {
        swap.fail(lost);
    }
    Ok(())
}

/// A swap that finished with both sides paid.
fn completed(swap: &Swap) -> bool {
    swap.step == Step::Done && swap.line.starts_with("Swap complete")
}

/// The steps the card lists for this direction, and where the swap is among them.
fn steps(swap: &Swap) -> (Vec<&'static str>, usize) {
    if swap.gives_npt {
        let names = vec!["A trader answers", "You accept the price", "Your NPT is locked safely", "The trader locks their side", "You receive your coins"];
        let at = match swap.step {
            Step::Asked => 0,
            Step::Quoted => 1,
            Step::Accepted | Step::LockingNpt => 2,
            Step::AwaitEvmLock | Step::CheckEvmLock | Step::RefundingNpt => 3,
            Step::Claiming => 4,
            _ => 5,
        };
        (names, at)
    } else {
        let names = vec!["A trader answers", "You accept the price", "The trader locks the NPT", "Your side is locked safely", "The trader takes their side", "You receive your NPT"];
        let at = match swap.step {
            Step::Asked => 0,
            Step::Quoted => 1,
            Step::AwaitNptLock | Step::CheckNptLock => 2,
            Step::LockingEvm => 3,
            Step::AwaitSecret | Step::RefundingEvm => 4,
            Step::ClaimingNpt => 5,
            _ => 6,
        };
        (names, at)
    }
}

/// Finished swaps, newest first, except the one the card shows.
fn history_rows(s: &Ctx) -> Vec<AddressRow> {
    let shown = s.swaps.last().map(|w| w.id.clone());
    // The live copy of a swap wins over an older one kept in the journal.
    let mut seen = std::collections::HashSet::new();
    let mut done: Vec<&Swap> = s
        .swaps
        .iter()
        .filter(|w| !w.open_ended())
        .chain(s.history.iter())
        .filter(|w| Some(&w.id) != shown.as_ref() && seen.insert(w.id.clone()))
        .collect();
    done.sort_by_key(|w| std::cmp::Reverse(w.when()));
    done.iter()
        .map(|w| {
            let status = if completed(w) { "Completed".to_string() } else { w.line.clone() };
            let when = runtime::format_time(w.when().saturating_mul(1000));
            AddressRow {
                title: format!("{} → {}", w.give_label(), w.want_label()).into(),
                detail: format!("{when} · {status}").into(),
                current: completed(w),
            }
        })
        .collect()
}

fn render(app: &AppWindow, state: &Shared) {
    let s = state.borrow();
    app.set_swap_history(ModelRc::new(VecModel::from(history_rows(&s))));
    let Some(swap) = s.swaps.last() else {
        app.set_swap_on(false);
        return;
    };
    let (names, at) = steps(swap);
    let failed = swap.step == Step::Failed;
    let rows: Vec<StepRow> = names
        .iter()
        .enumerate()
        .map(|(i, name)| StepRow {
            text: SharedString::from(*name),
            state: SharedString::from(match (i.cmp(&at), failed) {
                (std::cmp::Ordering::Less, _) => "done",
                (std::cmp::Ordering::Equal, true) => "failed",
                (std::cmp::Ordering::Equal, false) => "now",
                _ => "todo",
            }),
        })
        .collect();
    let others = s.swaps.iter().filter(|w| w.open_ended()).count().saturating_sub(usize::from(swap.open_ended()));
    let mut line = swap.line.clone();
    if others > 0 {
        line = format!("{line} ({others} more swap(s) running.)");
    }
    if let Some(trouble) = &s.trouble {
        line = format!("{line} {trouble}");
    }
    app.set_swap_on(true);
    app.set_swap_title(format!("{} → {}", swap.give_label(), swap.want_label()).into());
    app.set_swap_line(line.into());
    app.set_swap_finished(!swap.open_ended());
    let progress = if swap.open_ended() { at as f32 / names.len() as f32 } else { 1.0 };
    app.set_swap_progress(progress);
    app.set_swap_steps(ModelRc::new(VecModel::from(rows)));
}

/// Development only: the swap card in a given state, for screenshots.
pub fn demo(app: &AppWindow, which: &str) {
    let rows = |at: usize, names: &[&str]| -> Vec<StepRow> {
        names
            .iter()
            .enumerate()
            .map(|(i, n)| StepRow { text: (*n).into(), state: (if i < at { "done" } else if i == at { "now" } else { "todo" }).into() })
            .collect()
    };
    app.set_swap_on(true);
    app.set_page(3);
    if which == "swap-get" {
        app.set_swap_title("250 USDC → 1,600 NPT".into());
        app.set_swap_line("Your side is locked. Waiting for the trader to take theirs.".into());
        let names = ["A trader answers", "You accept the price", "The trader locks the NPT", "Your side is locked safely", "The trader takes their side", "You receive your NPT"];
        app.set_swap_steps(ModelRc::new(VecModel::from(rows(4, &names))));
        app.set_swap_progress(4.0 / 6.0);
    } else {
        app.set_swap_title("1,600 NPT → 250 USDC".into());
        app.set_swap_line("The trader's lock is good; waiting for confirmations (4/10).".into());
        let names = ["A trader answers", "You accept the price", "Your NPT is locked safely", "The trader locks their side", "You receive your coins"];
        app.set_swap_steps(ModelRc::new(VecModel::from(rows(3, &names))));
        app.set_swap_progress(3.0 / 5.0);
    }
}
