//! elastOS Runtime provider for `elastos://neptune/*`.
//!
//! Speaks the Runtime's provider-stdio protocol: one JSON request per line on
//! stdin, tagged by `op`, and one `{"status": "ok" | "error", ...}` line back.
//! The provider owns the JSON-RPC address of a local neptune-core started with
//! `--listen-rpc <loopback>:<port> --no-incoming`. App capsules ask for typed
//! operations by network id and never learn that address.

#![forbid(unsafe_code)]

mod prices;
mod wallet;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use light_core::neptune_primitives::network::Network as Chain;
use light_core::swap::HtlcNote;
use wallet::{Node, Wallets};

use serde::Deserialize;
use serde_json::{json, Value};

const RUNTIME_INVOCATION_FIELD: &str = "_runtime_invocation";
const NODE_TIMEOUT: Duration = Duration::from_secs(5);
/// Block downloads are larger (up to 100 blocks per call).
const BLOCKS_TIMEOUT: Duration = Duration::from_secs(60);

// Every variant has braces: serde enforces `deny_unknown_fields` on struct
// variants of an internally tagged enum, but not on unit variants.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Init {
        #[serde(default)]
        config: Value,
    },
    Networks {},
    Status {
        network: String,
    },
    WalletStatus {
        network: String,
    },
    WalletCreate {
        network: String,
    },
    WalletImport {
        network: String,
        phrase: String,
        #[serde(default)]
        from_height: u64,
    },
    WalletReceive {
        network: String,
    },
    /// Rebuilds the state of a wallet whose state does not read, from its
    /// seed: from `from_height`, or from block 1 when none is given.
    WalletRebuild {
        network: String,
        #[serde(default)]
        from_height: Option<u64>,
    },
    WalletSync {
        network: String,
    },
    WalletBalance {
        network: String,
    },
    WalletSend {
        network: String,
        to: String,
        amount: String,
        fee: String,
    },
    WalletSendStatus {
        network: String,
        job: String,
    },
    WalletAddresses {
        network: String,
    },
    WalletNewAddress {
        network: String,
        kind: String,
    },
    WalletHistory {
        network: String,
    },
    HtlcClaimLock {
        network: String,
        /// One note key for all swaps (a solver), not the key of this index.
        #[serde(default)]
        one_key: bool,
        /// Claim-to terms with the key, for a user who receives NPT (docs/watchtower.md).
        #[serde(default)]
        claim_to: bool,
    },
    /// Makes a lock of this wallet's that never showed up impossible (see `Wallets::htlc_cancel`).
    HtlcCancel {
        network: String,
        swap_id: String,
        fee: String,
        #[serde(default)]
        background: bool,
    },
    /// Finds this wallet's swap locks on chain from its seed (see `Wallets::htlc_restore`).
    HtlcRestore {
        network: String,
        #[serde(default)]
        search_keys: Option<u64>,
    },
    HtlcPrepare {
        network: String,
    },
    HtlcLock {
        network: String,
        amount: String,
        fee: String,
        claim_lock: String,
        refund_after_ms: u64,
        #[serde(default)]
        swap_id: Option<String>,
        /// The receiver's note key (hex), and its claim-key index when that key serves all
        /// its swaps: the lock carries its note sealed to it.
        #[serde(default)]
        note_key: Option<String>,
        #[serde(default)]
        note_index: Option<u64>,
        /// The receiver's claim-to terms (its accept's `claim_to`): the lock carries their
        /// variants and the note the terms.
        #[serde(default)]
        claim_to: Option<light_core::swap::ClaimToTerms>,
        /// Prove on a background thread and answer with a `job` at once.
        #[serde(default)]
        background: bool,
    },
    /// The NPT receiver's check of a counterparty's lock note.
    HtlcCheck {
        network: String,
        note: HtlcNote,
        from_height: u64,
        hash_lock: String,
        claim_index: u64,
        amount_nau: String,
        least_refund_after_ms: u64,
        min_depth: u64,
    },
    /// Whether a swap lock has been spent on chain.
    HtlcSpent {
        network: String,
        #[serde(default)]
        swap_id: Option<String>,
        #[serde(default)]
        note: Option<HtlcNote>,
        #[serde(default)]
        from_height: u64,
    },
    /// Where a background proof (payment, swap lock, claim, refund) stands.
    JobStatus {
        network: String,
        job: String,
    },
    /// Keeps the app's record of one swap, so a closed page can pick it up again.
    SwapSave {
        network: String,
        id: String,
        record: Value,
    },
    /// Every kept swap record of this network.
    SwapList {
        network: String,
    },
    HtlcStatus {
        network: String,
        #[serde(default)]
        swap_id: Option<String>,
        #[serde(default)]
        note: Option<HtlcNote>,
        #[serde(default)]
        from_height: u64,
    },
    HtlcSecret {
        network: String,
        swap_id: String,
    },
    HtlcClaim {
        network: String,
        note: HtlcNote,
        preimage: String,
        claim_index: u64,
        fee: String,
        #[serde(default)]
        from_height: u64,
        #[serde(default)]
        background: bool,
    },
    HtlcWatch {
        network: String,
        note: HtlcNote,
        claim_index: u64,
        #[serde(default)]
        from_height: u64,
        lock_id: String,
        from_block: u64,
    },
    HtlcRefund {
        network: String,
        swap_id: String,
        fee: String,
        #[serde(default)]
        background: bool,
    },
    /// Reference prices in USD (display only), when the configuration allows
    /// asking public sources.
    Prices {},
    /// The wallet's solver `did:key` and the offers topic of its network.
    SolverIdentity {
        network: String,
    },
    /// Checks and signs a standing offer with the solver key.
    OfferSign {
        network: String,
        offer: intents_protocol::Offer,
    },
    Shutdown {},
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    networks: Vec<NetworkConfig>,
    /// Development only: also accept `https://<host>` nodes. This breaks the
    /// project's "no domains" rule (the node sees this machine's address and
    /// the blocks it fetches) and is meant for testing against main net
    /// before an own node runs here.
    #[serde(default)]
    allow_remote_nodes: bool,
    /// Ask public price sources (CoinGecko, Kraken) for USD reference prices.
    /// They see this computer's address and when it asks; the Runtime asks
    /// the user before the capsule may call `prices`.
    #[serde(default)]
    price_sources: bool,
    /// Base sources (`http://` on this computer, or `https://`) the provider reads swap locks'
    /// `Claimed` logs from, to claim a received lock for a page that is closed (`htlc_watch`).
    #[serde(default)]
    base_rpc: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NetworkConfig {
    /// For example `neptune-main` or `neptune-testnet`.
    id: String,
    /// `http://<loopback IP>:<port>` of the node's `--listen-rpc` (or, with
    /// `allow_remote_nodes`, `https://<host>`).
    rpc: String,
    /// A second, independent node of the same network: a swap verdict (a lock deep enough to
    /// lock against, a spend settled, a lock not found) counts only when it shows the same
    /// block at the height the verdict rests on.
    #[serde(default)]
    second_rpc: Option<String>,
}

struct Network {
    id: String,
    chain: Chain,
    /// The node's JSON-RPC URL, ending in `/`.
    rpc: String,
    second: Option<String>,
}

/// Whether the network's second node, when it has one, shows the same block as its first at
/// `height` (same hash: the same chain up to there). No second node: yes. A node that cannot
/// be read, or is behind, is a no: the verdict waits.
fn second_agrees(network: &Network, height: u64) -> bool {
    let Some(second) = &network.second else { return true };
    nodes_agree(&HttpNode(network.rpc.clone()), &HttpNode(second.clone()), height)
}

/// Whether two nodes serve the same block at `height`.
fn nodes_agree(first: &dyn wallet::Node, second: &dyn wallet::Node, height: u64) -> bool {
    let at = |node: &dyn wallet::Node| wallet::block_at(node, height).map(|b| b.hash());
    matches!((at(first), at(second)), (Ok(a), Ok(b)) if a == b)
}

/// The node of one network, over JSON-RPC.
#[derive(Clone)]
struct HttpNode(String);

impl Node for HttpNode {
    fn handle(&self) -> Box<dyn Node + Send> {
        Box::new(self.clone())
    }

    fn call(&self, body: String) -> anyhow::Result<String> {
        // No redirects: a redirect would lead past the rule that admits a
        // loopback node only.
        let reply = ureq::builder()
            .redirects(0)
            .build()
            .post(&self.0)
            .timeout(BLOCKS_TIMEOUT)
            .set("content-type", "application/json")
            .send_string(&body)
            .map_err(|e| {
                eprintln!("neptune-provider: node request failed: {e}");
                anyhow::anyhow!("The local Neptune node did not answer.")
            })?;
        // A batch of blocks can exceed ureq's 10 MB `into_string` limit (blocks with many
        // outputs); read it with a bound of our own instead.
        use std::io::Read as _;
        let mut text = String::new();
        reply.into_reader().take(NODE_REPLY_MAX_BYTES + 1).read_to_string(&mut text)?;
        anyhow::ensure!(text.len() as u64 <= NODE_REPLY_MAX_BYTES, "the node's reply is too large");
        Ok(text)
    }
}

/// The largest node reply read: room for a full batch of large blocks, still bounded.
const NODE_REPLY_MAX_BYTES: u64 = 256 * 1024 * 1024;

pub struct Provider {
    networks: Vec<Network>,
    wallets: Wallets,
    price_sources: bool,
    prices: prices::Prices,
    base_rpc: Vec<String>,
}

impl Default for Provider {
    fn default() -> Self {
        Self { networks: Vec::new(), wallets: Wallets::new(None), price_sources: false, prices: Default::default(), base_rpc: Vec::new() }
    }
}

impl Provider {
    /// Takes optional startup config from `NEPTUNE_PROVIDER_CONFIG` (JSON) for
    /// running outside the Runtime. The Runtime sends the same shape in `init`.
    pub fn from_env() -> Self {
        let mut provider = Self {
            networks: Vec::new(),
            wallets: Wallets::new(std::env::var_os("NEPTUNE_PROVIDER_DATA").map(PathBuf::from)),
            price_sources: false,
            prices: Default::default(),
            base_rpc: Vec::new(),
        };
        if let Ok(raw) = std::env::var("NEPTUNE_PROVIDER_CONFIG") {
            let configured = serde_json::from_str(&raw).map_err(|e| e.to_string()).and_then(|c| provider.configure(c));
            if let Err(e) = configured {
                eprintln!("neptune-provider: ignoring NEPTUNE_PROVIDER_CONFIG: {e}");
            }
        }
        provider
    }

    /// Handles one request line. Returns the response line and whether the
    /// Runtime asked the provider to stop.
    pub fn handle_line(&mut self, line: &str) -> (String, bool) {
        let (response, shutdown) = match decode(line) {
            Ok(request) => {
                let shutdown = matches!(request, Request::Shutdown {});
                (self.handle(request), shutdown)
            }
            Err(message) => (error("invalid_request", &message), false),
        };
        (response.to_string(), shutdown)
    }

    fn handle(&mut self, request: Request) -> Value {
        match request {
            // The Runtime's own bridge sends its generic ProviderConfig (base_path,
            // allowed_paths, ...): no Neptune networks in it, so the startup
            // configuration from NEPTUNE_PROVIDER_CONFIG stays.
            Request::Init { config } if config.get("networks").is_none() => ok(None),
            Request::Init { config } => match self.configure(config) {
                Ok(()) => ok(None),
                Err(message) => error("invalid_config", &message),
            },
            Request::Networks {} => {
                let ids: Vec<_> = self.networks.iter().map(|n| json!({ "id": n.id })).collect();
                ok(Some(json!({ "networks": ids })))
            }
            Request::Status { network } => self.status(&network),
            Request::WalletStatus { network } => self.wallet(&network, |w, n| w.wallets.status(&n.id, n.chain)),
            Request::WalletCreate { network } => {
                self.wallet(&network, |w, n| w.wallets.create(&n.id, n.chain, &HttpNode(n.rpc.clone())))
            }
            Request::WalletImport { network, phrase, from_height } => self.wallet(&network, |w, n| {
                w.wallets.import(&n.id, n.chain, &phrase, from_height, &HttpNode(n.rpc.clone()))
            }),
            Request::WalletReceive { network } => self.wallet(&network, |w, n| w.wallets.receive(&n.id, n.chain)),
            Request::WalletRebuild { network, from_height } => {
                self.wallet(&network, |w, n| w.wallets.rebuild(&n.id, n.chain, from_height, &HttpNode(n.rpc.clone())))
            }
            Request::WalletSync { network } => {
                self.wallet(&network, |w, n| w.wallets.sync(&n.id, n.chain, &HttpNode(n.rpc.clone())))
            }
            Request::WalletBalance { network } => {
                self.wallet(&network, |w, n| w.wallets.balance(&n.id, n.chain, now_ms()))
            }
            Request::WalletSendStatus { network, job } => {
                self.wallet(&network, |w, n| w.wallets.send_status(&n.id, n.chain, &job))
            }
            Request::WalletAddresses { network } => self.wallet(&network, |w, n| w.wallets.addresses(&n.id, n.chain)),
            Request::WalletNewAddress { network, kind } => {
                self.wallet(&network, |w, n| w.wallets.new_address(&n.id, n.chain, &kind))
            }
            Request::WalletHistory { network } => self.wallet(&network, |w, n| w.wallets.history(&n.id, n.chain)),
            Request::WalletSend { network, to, amount, fee } => self.wallet(&network, |w, n| {
                w.wallets.send(&n.id, n.chain, &to, &amount, &fee, now_ms(), &HttpNode(n.rpc.clone()))
            }),
            Request::HtlcClaimLock { network, one_key, claim_to } => self.swap_start(&network, |w, n| w.wallets.htlc_claim_lock(&n.id, n.chain, one_key, claim_to)),
            // Like a refund: it only takes back what this wallet locked.
            Request::HtlcCancel { network, swap_id, fee, background } => self.wallet(&network, |w, n| {
                w.wallets.htlc_cancel(&n.id, n.chain, &swap_id, &fee, now_ms(), &HttpNode(n.rpc.clone()), proving(background))
            }),
            // Outside the swap-start rule: a restore only finds what is already locked.
            Request::HtlcRestore { network, search_keys } => {
                self.wallet(&network, |w, n| w.wallets.htlc_restore(&n.id, n.chain, search_keys, &HttpNode(n.rpc.clone())))
            }
            Request::HtlcPrepare { network } => self.swap_start(&network, |w, n| w.wallets.htlc_prepare(&n.id, n.chain, now_ms())),
            Request::HtlcLock { network, amount, fee, claim_lock, refund_after_ms, swap_id, note_key, note_index, claim_to, background } => self.swap_start(&network, |w, n| {
                let note_key = note_key.as_deref().map(|k| (k, note_index));
                w.wallets.htlc_lock(&n.id, n.chain, &amount, &fee, &claim_lock, refund_after_ms, swap_id.as_deref(), note_key, claim_to, now_ms(), &HttpNode(n.rpc.clone()), proving(background))
            }),
            Request::HtlcCheck { network, note, from_height, hash_lock, claim_index, amount_nau, least_refund_after_ms, min_depth } => {
                self.swap_start(&network, |w, n| {
                    let mut reply = w.wallets.htlc_check(&n.id, n.chain, note, from_height, &hash_lock, claim_index, &amount_nau, least_refund_after_ms, min_depth, &HttpNode(n.rpc.clone()))?;
                    if reply["deep_enough"] == true && !second_agrees(n, reply["tip"].as_u64().unwrap_or(0)) {
                        reply["deep_enough"] = json!(false);
                        reply["spendable"] = json!(false);
                        reply["second_node"] = json!("the second node does not show this chain yet");
                    }
                    Ok(reply)
                })
            }
            Request::HtlcSpent { network, swap_id, note, from_height } => self.wallet(&network, |w, n| {
                let mut reply = w.wallets.htlc_spent(&n.id, swap_id.as_deref(), note.clone(), from_height, &HttpNode(n.rpc.clone()))?;
                // A spend not settled, and a lock not found, until the second node agrees.
                if !second_agrees(n, reply["tip"].as_u64().unwrap_or(0)) {
                    if reply["spent"] == true {
                        reply["depth"] = json!(0);
                    }
                    if reply["found"] == false {
                        reply["tip_at_ms"] = json!(0);
                    }
                    reply["second_node"] = json!("the second node does not show this chain yet");
                }
                Ok(reply)
            }),
            Request::JobStatus { network, job } => self.wallet(&network, |w, n| w.wallets.send_status(&n.id, n.chain, &job)),
            Request::SwapSave { network, id, record } => self.wallet(&network, |w, n| {
                // An app's open swap is marked finished only once its money is settled on chain:
                // a page holding the launch token cannot make the app stop driving it.
                let ends = matches!(record["step"].as_str(), Some("done" | "failed"));
                let old = w.wallets.swap_record(&n.id, &id)?;
                // A found lock marked done: only once its NPT is settled.
                if let Some(old) = old.as_ref().filter(|o| !o["recovered"].is_null() && o["recovered"]["done"] != true && record["recovered"]["done"] == true) {
                    anyhow::ensure!(
                        w.wallets.found_lock_settled(&n.id, &old["recovered"], &HttpNode(n.rpc.clone()))? && second_agrees(n, w.wallets.tip_height(&HttpNode(n.rpc.clone()))?),
                        "this found lock's NPT is not settled on chain yet; it cannot be marked done"
                    );
                }
                if let Some(old) = old.filter(|o| ends && o["gives_npt"].is_boolean() && !matches!(o["step"].as_str(), Some("done" | "failed"))) {
                    let sources: Vec<wallet::HttpBase> = w.base_rpc.iter().map(|u| wallet::HttpBase(u.clone())).collect();
                    let bases: Vec<&dyn wallet::Base> = sources.iter().map(|b| b as &dyn wallet::Base).collect();
                    // Nothing at stake: fine as it is. Settled on a chain verdict: the second
                    // Neptune node, when one is configured, must show the same chain.
                    let ok = match w.wallets.ending_settled(&n.id, n.chain, &old, &HttpNode(n.rpc.clone()), &bases)? {
                        None => false,
                        Some(false) => true,
                        Some(true) => second_agrees(n, w.wallets.tip_height(&HttpNode(n.rpc.clone()))?),
                    };
                    anyhow::ensure!(ok, "this swap's money is not settled on chain yet; it cannot be marked finished");
                }
                w.wallets.swap_save(&n.id, &id, record.clone())
            }),
            Request::SwapList { network } => self.wallet(&network, |w, n| w.wallets.swap_list(&n.id)),
            Request::HtlcStatus { network, swap_id, note, from_height } => self.wallet(&network, |w, n| {
                let mut reply = w.wallets.htlc_status(&n.id, swap_id.as_deref(), note, from_height, &HttpNode(n.rpc.clone()))?;
                // "Not on chain" (a lock that never landed) counts only once the second node agrees.
                if reply["found"] == false && reply["locked"] != false && !second_agrees(n, reply["tip"].as_u64().unwrap_or(0)) {
                    reply["tip_at_ms"] = json!(0);
                    reply["found"] = Value::Null;
                    reply["second_node"] = json!("the second node does not show this chain yet");
                }
                Ok(reply)
            }),
            Request::HtlcSecret { network, swap_id } => self.wallet(&network, |w, n| w.wallets.htlc_secret(&n.id, &swap_id)),
            Request::HtlcClaim { network, note, preimage, claim_index, fee, from_height, background } => self.wallet(&network, |w, n| {
                w.wallets.htlc_claim(&n.id, n.chain, note, &preimage, claim_index, &fee, from_height, now_ms(), &HttpNode(n.rpc.clone()), proving(background))
            }),
            // Like a claim: it only ever pays this wallet.
            Request::HtlcWatch { network, note, claim_index, from_height, lock_id, from_block } => self.wallet(&network, |w, n| {
                let sources: Vec<wallet::HttpBase> = w.base_rpc.iter().map(|u| wallet::HttpBase(u.clone())).collect();
                let bases: Vec<&dyn wallet::Base> = sources.iter().map(|b| b as &dyn wallet::Base).collect();
                w.wallets.htlc_watch(&n.id, note, claim_index, from_height, &lock_id, from_block, &HttpNode(n.rpc.clone()), &bases)
            }),
            Request::HtlcRefund { network, swap_id, fee, background } => self.wallet(&network, |w, n| {
                w.wallets.htlc_refund(&n.id, n.chain, &swap_id, &fee, now_ms(), &HttpNode(n.rpc.clone()), proving(background))
            }),
            Request::SolverIdentity { network } => self.wallet(&network, |w, n| w.wallets.solver_identity(&n.id, n.chain)),
            Request::OfferSign { network, offer } => {
                self.swap_start(&network, |w, n| w.wallets.offer_sign(&n.id, n.chain, &offer, now_ms() / 1000))
            }
            Request::Prices {} if !self.price_sources => {
                error("prices_disabled", "this Home does not ask public price sources")
            }
            Request::Prices {} => match self.prices.get(prices::fetch_json) {
                Ok(value) => ok(Some(value)),
                Err(message) => error("prices_unavailable", &message),
            },
            Request::Shutdown {} => ok(None),
        }
    }

    fn configure(&mut self, config: Value) -> Result<(), String> {
        let config: Config = serde_json::from_value(config).map_err(|e| e.to_string())?;
        let mut networks = Vec::with_capacity(config.networks.len());
        for network in config.networks {
            let id_ok = network.id.starts_with("neptune-")
                && network.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !id_ok {
                return Err(format!("network id {:?} must be neptune-<a-z0-9->", network.id));
            }
            let rpc = node_url(&network.rpc, config.allow_remote_nodes)?;
            if !rpc.starts_with("http://") {
                eprintln!("neptune-provider: {} uses a remote node (development only)", network.id);
            }
            let chain = chain_of(&network.id)?;
            let second = network.second_rpc.as_deref().map(|url| node_url(url, config.allow_remote_nodes)).transpose()?;
            networks.push(Network { id: network.id, chain, rpc, second });
        }
        // None named: the Base sources the host's chain provider reads (the gateway's
        // environment), so the lock watch reads what the app's own Base reads come from.
        // The first defaults as the host's does (`https://mainnet.base.org`).
        let base_rpc = if config.base_rpc.is_empty() {
            let first = std::env::var("BASE_RPC_URL").ok().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| "https://mainnet.base.org".into());
            std::iter::once(first).chain(std::env::var("BASE_SECOND_RPC_URL").ok().filter(|u| !u.trim().is_empty())).collect()
        } else {
            config.base_rpc
        };
        for url in &base_rpc {
            let local = url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:") || url.starts_with("http://[::1]:");
            if !local && !url.starts_with("https://") {
                return Err(format!("a Base source is http:// on this computer or https://, not {url:?}"));
            }
        }
        self.networks = networks;
        self.price_sources = config.price_sources;
        self.base_rpc = base_rpc;
        Ok(())
    }

    /// One pass of the lock watch (`htlc_watch`): claims received locks whose secret showed on
    /// Base, whether or not a page is open. Asked by the provider's own loop.
    pub fn tick(&self) {
        let sources: Vec<wallet::HttpBase> = self.base_rpc.iter().map(|u| wallet::HttpBase(u.clone())).collect();
        let bases: Vec<&dyn wallet::Base> = sources.iter().map(|b| b as &dyn wallet::Base).collect();
        for n in &self.networks {
            if let Err(e) = self.wallets.watch_tick(&n.id, n.chain, &HttpNode(n.rpc.clone()), &bases, now_ms()) {
                if e.downcast_ref::<wallet::NoSwapFile>().is_none() {
                    eprintln!("neptune-provider: lock watch on {}: {e:#}", n.id);
                }
            }
        }
    }

    /// Starting a swap (a swap key, a secret, a lock, an offer) on main net is refused, whatever
    /// asks: real money waits for an independent audit (docs/swap-safety.md), and a swap
    /// starts only with a node on this computer. Claims and refunds stay open, so nothing
    /// already locked can get stuck.
    fn swap_start(&self, network: &str, op: impl FnOnce(&Self, &Network) -> anyhow::Result<Value>) -> Value {
        match self.networks.iter().find(|n| n.id == network) {
            Some(found) if found.chain == Chain::Main && !MAIN_NET_SWAPS => {
                error("swaps_off_on_main_net", "swaps run on test networks only until an independent audit")
            }
            // A swap rests on what the node says about locks; a node of someone else's could
            // show a lock on no chain. Until the view is checked against a second source, only
            // this computer's own node starts swaps or vouches for a counterparty's lock.
            Some(found) if !found.rpc.starts_with("http://") => {
                error("remote_node", "swaps start only with a Neptune node on this computer")
            }
            _ => self.wallet(network, op),
        }
    }

    /// Runs a wallet operation on a configured network; errors become a
    /// `wallet_error` reply with the operation's message.
    fn wallet(&self, network: &str, op: impl FnOnce(&Self, &Network) -> anyhow::Result<Value>) -> Value {
        let Some(found) = self.networks.iter().find(|n| n.id == network) else {
            return error("unknown_network", &format!("{network} is not configured"));
        };
        match op(self, found) {
            Ok(data) => ok(Some(data)),
            // Its own code: the app answers it with a restore, never with "no swaps".
            Err(e) if e.downcast_ref::<wallet::NoSwapFile>().is_some() => error("no_swap_file", &format!("{e:#}")),
            Err(e) => error("wallet_error", &format!("{e:#}")),
        }
    }

    fn status(&self, network: &str) -> Value {
        let Some(found) = self.networks.iter().find(|n| n.id == network) else {
            return error("unknown_network", &format!("{network} is not configured"));
        };
        match chain_height(&found.rpc) {
            Ok(height) => ok(Some(json!({ "network": found.id, "height": height }))),
            Err((code, message)) => error(code, &message),
        }
    }
}

/// The chain a network id names: `neptune-main`, `neptune-testnet` or
/// `neptune-regtest` (mock proofs, local development).
fn chain_of(id: &str) -> Result<Chain, String> {
    let name = id.strip_prefix("neptune-").unwrap_or(id);
    light_core::parse_network(name).map_err(|_| format!("network id {id:?} names no Neptune network (main, testnet, regtest)"))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The node URL for `rpc`. By default only `http://<loopback IP literal>:<port>`:
/// host names are refused, so the provider never resolves DNS or reaches a
/// remote node. With `allow_remote` (development), `https://<host>[:port]` too.
fn node_url(rpc: &str, allow_remote: bool) -> Result<String, String> {
    let refused = || format!("rpc {rpc:?} must be http://<loopback IP>:<port>");
    if let Some(host_port) = rpc.strip_prefix("http://") {
        let addr: SocketAddr = host_port.trim_end_matches('/').parse().map_err(|_| refused())?;
        return if addr.ip().is_loopback() { Ok(format!("http://{addr}/")) } else { Err(refused()) };
    }
    if let Some(host) = rpc.strip_prefix("https://").map(|h| h.trim_end_matches('/')) {
        if !allow_remote {
            return Err(refused());
        }
        let valid = !host.is_empty()
            && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
        return if valid { Ok(format!("https://{host}/")) } else { Err(refused()) };
    }
    Err(refused())
}

/// Errors carry only a fixed message: transport details name the node's
/// address, which stays in the provider's log.
fn chain_height(rpc: &str) -> Result<u64, (&'static str, String)> {
    let unreachable = |e: &dyn std::fmt::Display| {
        eprintln!("neptune-provider: node request failed: {e}");
        ("node_unreachable", "The local Neptune node did not answer.".to_string())
    };
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "chain_height", "params": [] });
    // No redirects: a redirect would lead past the rule that admits a loopback node only.
    let reply = ureq::builder()
        .redirects(0)
        .build()
        .post(rpc)
        .timeout(NODE_TIMEOUT)
        .set("content-type", "application/json")
        .send_string(&request.to_string())
        .map_err(|e| unreachable(&e))?
        .into_string()
        .map_err(|e| unreachable(&e))?;
    let node_error = || ("node_error", "The local Neptune node sent an unexpected reply.".to_string());
    let reply: Value = serde_json::from_str(&reply).map_err(|_| node_error())?;
    if let Some(err) = reply.get("error") {
        eprintln!("neptune-provider: node error: {err}");
        return Err(node_error());
    }
    reply["result"]["height"].as_u64().ok_or_else(node_error)
}

fn decode(line: &str) -> Result<Request, String> {
    // A key given twice is refused, never read as its last value.
    serde_json::from_str::<NoRepeatedKeys>(line).map_err(|e| e.to_string())?;
    let mut value: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let object = value.as_object_mut().ok_or("request must be a JSON object")?;
    // The Runtime has already checked the caller's capability for this op; the
    // read operations here need nothing else from its invocation envelope.
    object.remove(RUNTIME_INVOCATION_FIELD);
    serde_json::from_value(value).map_err(|e| e.to_string())
}

/// Reads any JSON and fails on an object with a key twice, at any depth.
struct NoRepeatedKeys;

impl<'de> serde::Deserialize<'de> for NoRepeatedKeys {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = NoRepeatedKeys;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<NoRepeatedKeys, A::Error> {
                let mut seen = std::collections::HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("the key {key:?} is given twice")));
                    }
                    map.next_value::<NoRepeatedKeys>()?;
                }
                Ok(NoRepeatedKeys)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<NoRepeatedKeys, A::Error> {
                while seq.next_element::<NoRepeatedKeys>()?.is_some() {}
                Ok(NoRepeatedKeys)
            }
            fn visit_bool<E>(self, _: bool) -> Result<NoRepeatedKeys, E> { Ok(NoRepeatedKeys) }
            fn visit_i64<E>(self, _: i64) -> Result<NoRepeatedKeys, E> { Ok(NoRepeatedKeys) }
            fn visit_u64<E>(self, _: u64) -> Result<NoRepeatedKeys, E> { Ok(NoRepeatedKeys) }
            fn visit_f64<E>(self, _: f64) -> Result<NoRepeatedKeys, E> { Ok(NoRepeatedKeys) }
            fn visit_str<E>(self, _: &str) -> Result<NoRepeatedKeys, E> { Ok(NoRepeatedKeys) }
            fn visit_unit<E>(self) -> Result<NoRepeatedKeys, E> { Ok(NoRepeatedKeys) }
        }
        d.deserialize_any(Visit)
    }
}

fn ok(data: Option<Value>) -> Value {
    match data {
        Some(data) => json!({ "status": "ok", "data": data }),
        None => json!({ "status": "ok" }),
    }
}

fn error(code: &str, message: &str) -> Value {
    json!({ "status": "error", "code": code, "message": message })
}

#[cfg(test)]
mod tests;

/// Swaps with real money: off until an independent audit, and not a setting.
const MAIN_NET_SWAPS: bool = false;

fn proving(background: bool) -> wallet::Proving {
    if background { wallet::Proving::Background } else { wallet::Proving::Wait }
}

#[cfg(test)]
mod second_node_tests {
    use super::nodes_agree;
    use crate::wallet::test_chain::{first_key, ChainNode};

    #[test]
    fn a_second_node_agrees_only_on_the_same_chain_up_to_the_height() {
        let first = ChainNode::new();
        first.mine(6);
        let same = first.clone();
        assert!(nodes_agree(&first, &same, 6));
        let other = ChainNode::new();
        other.mine(2);
        other.pay(&[(&first_key(), 1)]);
        other.mine(3);
        assert!(!nodes_agree(&first, &other, 6), "another chain at that height");
        let behind = ChainNode::new();
        assert!(!nodes_agree(&first, &behind, 6), "a node behind decides nothing");
    }
}
