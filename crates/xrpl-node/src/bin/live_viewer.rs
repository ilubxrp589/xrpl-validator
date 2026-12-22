//! Live XRPL peer message viewer — connects to testnet and streams
//! decoded messages to a web browser via Server-Sent Events.
//!
//! Run: cargo run -p xrpl-node --bin live_viewer
//! Open: http://localhost:3777

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use std::collections::HashSet;

// Limit rayon to 8 threads — leave cores for OS, rippled, and peer handling
static _RAYON_INIT: std::sync::LazyLock<()> = std::sync::LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new().num_threads(8).build_global().ok();
});
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::Html;
use axum::routing::get;
use axum::Router;
use bytes::BytesMut;
use futures::stream::Stream;
use parking_lot::Mutex;
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast;
use tokio::time::timeout;
use tokio_util::codec::Decoder;

use xrpl_node::peer::codec::MessageCodec;
use xrpl_node::peer::handshake;
use xrpl_node::peer::identity::NodeIdentity;
use xrpl_node::peer::message::PeerMessage;
use xrpl_node::peer::relay;

const MAINNET_PEERS: &[&str] = &[
    "s1.ripple.com:51235",
    "s2.ripple.com:51235",
];

#[derive(Clone, serde::Serialize)]
struct MessageEvent {
    seq: u64,
    time: f64,
    msg_type: String,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ledger_seq: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ledger_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peers: Option<Vec<PeerEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    validator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tx_info: Option<TxInfo>,
}

#[derive(Clone, serde::Serialize)]
struct TxInfo {
    account: String,
    fee: u64,
    sequence: u32,
    hash: String,
    sig_verified: bool,
    tx_type: String,
    #[serde(skip)]
    raw_tx: Vec<u8>,
}

#[derive(Clone, serde::Serialize)]
struct PeerEntry {
    endpoint: String,
    hops: u32,
}

/// Tracks tx_hash agreement across UNL validators.
///
/// For each trusted validator, stores their latest proposed tx_hash.
/// Groups by hash to detect supermajority agreement (threshold for consensus).
#[derive(Default, serde::Serialize, Clone)]
struct ConsensusMonitor {
    /// validator_key_hex → (tx_hash_hex, propose_seq, close_time, last_seen_millis)
    #[serde(skip)]
    positions: std::collections::HashMap<String, (String, u32, u32, u64)>,
    /// Last observed agreement (cached).
    pub last_agreement: Option<Agreement>,
    /// Total proposals received since startup.
    pub total_proposals: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
struct Agreement {
    pub tx_hash: String,
    pub count: usize,
    pub pct: f64,
    pub propose_seq_max: u32,
}

impl ConsensusMonitor {
    fn record(&mut self, validator: String, tx_hash: String, propose_seq: u32, close_time: u32) {
        self.total_proposals += 1;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        // Keep the HIGHER propose_seq (latest position this round)
        let entry = self.positions.entry(validator).or_insert((tx_hash.clone(), propose_seq, close_time, now));
        if propose_seq >= entry.1 {
            *entry = (tx_hash, propose_seq, close_time, now);
        }
    }

    fn expire_old(&mut self, _current_ledger: u32) {
        // Drop positions older than 15s (network has moved on to next ledger)
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.positions.retain(|_, (_, _, _, seen)| now.saturating_sub(*seen) < 15_000);
    }

    fn check_agreement(&mut self, unl_size: usize) -> Option<Agreement> {
        if unl_size == 0 || self.positions.is_empty() {
            self.last_agreement = None;
            return None;
        }
        // Group by tx_hash
        let mut counts: std::collections::HashMap<String, (usize, u32)> = std::collections::HashMap::new();
        for (_, (tx_hash, seq, _, _)) in &self.positions {
            let entry = counts.entry(tx_hash.clone()).or_insert((0, 0));
            entry.0 += 1;
            entry.1 = entry.1.max(*seq);
        }
        // Find the highest-count hash
        let best = counts.into_iter().max_by_key(|(_, (c, _))| *c);
        if let Some((hash, (count, seq))) = best {
            let pct = count as f64 / unl_size as f64;
            let agreement = Agreement {
                tx_hash: hash,
                count,
                pct,
                propose_seq_max: seq,
            };
            self.last_agreement = Some(agreement.clone());
            Some(agreement)
        } else {
            self.last_agreement = None;
            None
        }
    }

    fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "tracked_validators": self.positions.len(),
            "total_proposals": self.total_proposals,
            "agreement": self.last_agreement,
        })
    }
}

/// Raw peer proposal data for the consensus engine.
/// Decoded from TmProposeSet. Since added/removed are empty for large sets,
/// we primarily track validators' current_tx_hash for agreement detection.
#[derive(Clone, Debug)]
struct PeerProposal {
    /// Validator's public key (node_pub_key from TmProposeSet).
    validator_key: Vec<u8>,
    /// Proposal round number.
    propose_seq: u32,
    /// Hash identifying the full tx set this validator is proposing.
    current_tx_hash: Vec<u8>,
    /// Close time (ripple epoch seconds).
    close_time: u32,
    /// Hash of the previous ledger this proposal builds on.
    previous_ledger: Vec<u8>,
}

/// Original XRPL supply: 100 billion XRP in drops.
const ORIGINAL_SUPPLY_DROPS: u64 = 100_000_000_000_000_000;

/// Persisted engine stats path. Delegates to the central `paths` helper so
/// the writer (here) and any reader stay in agreement under `XRPL_DATA_DIR`.
fn engine_state_path() -> String {
    xrpl_node::paths::engine_state_path()
}

/// Persistent stats saved to disk.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct PersistedStats {
    total_txs: u64,
    total_fees_burned: u64,
    ledgers_processed: u32,
    last_ledger_seq: u32,
}

impl PersistedStats {
    fn load() -> Self {
        std::fs::read_to_string(engine_state_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self) {
        if let Ok(json) = serde_json::to_string(self) {
            let _ = std::fs::write(engine_state_path(), json);
        }
    }
}

/// Consensus engine state — tracks per-round transaction stats.
#[derive(Clone, Default, serde::Serialize)]
struct EngineState {
    /// Current ledger sequence being tracked.
    ledger_seq: u32,
    /// Transactions seen in the current round.
    round_tx_count: u32,
    /// Total fees accumulated in the current round (drops).
    round_fees: u64,
    /// Transaction type counts for the current round.
    round_tx_types: std::collections::HashMap<String, u32>,
    /// Total transactions processed since startup.
    total_txs: u64,
    /// Total fees burned since startup (drops).
    total_fees_burned: u64,
    /// Ledgers processed since startup.
    ledgers_processed: u32,
    /// Supported tx type count in current round.
    round_supported: u32,
    /// Unsupported tx type count in current round.
    round_unsupported: u32,
    /// Current total_coins from the network (drops). 0 if not yet fetched.
    network_total_coins: u64,
    /// All-time XRP burned (original supply - current total_coins) in drops.
    lifetime_burned: u64,
    /// Total messages received since startup.
    total_messages: u64,
    /// Total validations received since startup.
    total_validations: u64,
    /// Total proposals received since startup.
    total_proposals: u64,
    /// Validations in current round.
    round_validations: u32,
    /// Proposals in current round.
    round_proposals: u32,
    /// Signature verified count.
    sig_ok: u64,
    /// Signature failed count.
    sig_fail: u64,
    /// Uptime start (unix millis).
    start_time_ms: u64,
}

#[tokio::main]
async fn main() {
    eprintln!("Starting XRPL Live Viewer...");
    let start_time = std::time::Instant::now();

    // Init rustls crypto provider
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Reaudit 2026-06-10 finding F7: refuse to start a signing validator that would
    // silently verify mainnet state against PUBLIC RPC clusters. live_viewer always
    // signs (persistent seed + validation broadcast below), so require the trusted
    // endpoint overrides unless explicitly opted out for dev/localhost.
    {
        let rpc_override = std::env::var("XRPL_RPC_URL").ok();
        let ws_override = std::env::var("XRPL_WS_URL").ok();
        let allow_default = std::env::var("XRPL_ALLOW_DEFAULT_ENDPOINTS")
            .map(|v| v == "1")
            .unwrap_or(false);
        match xrpl_node::rippled_client::check_signing_endpoints(
            true,
            rpc_override.as_deref(),
            ws_override.as_deref(),
            allow_default,
        ) {
            Ok(()) => eprintln!(
                "[validator] endpoint safety (F7): OK (RPC={}, WS={})",
                if rpc_override.is_some() { "override" } else { "default" },
                if ws_override.is_some() { "override" } else { "default" },
            ),
            Err(msg) => {
                eprintln!("[validator] FATAL (reaudit F7): {msg}");
                std::process::exit(1);
            }
        }
    }

    let (tx, _) = broadcast::channel::<MessageEvent>(10000);
    let tx2 = tx.clone();

    // Peer proposal channel — full TmProposeSet data for consensus engine
    let (proposal_tx, _) = broadcast::channel::<PeerProposal>(4000);
    let proposal_tx_for_handler = proposal_tx.clone();

    // Our own frames — validations and the manifest — to the hubs and (XRPL_VALIDATIONS_TO_PEERS, on unless =0)
    // every regular peer. Nothing else rides this queue (cycle 182: see relay::OWN_FRAMES).
    let (outbound_tx, _) = broadcast::channel::<Vec<u8>>(relay::OWN_FRAMES);
    // Independence 4.1 (XRPL_PEER_FETCH=1): each validated ledger fetched from peers too, and compared.
    xrpl_node::peer_fetch::start();
    if xrpl_node::ledger_source::peers() {
        eprintln!("[fast-resume] {}", xrpl_node::fast_resume::settings().summary());
    }
    // Independence 7.1 (XRPL_PEER_PONG=1): regular peers' pings answered.
    if peer_pong_on() {
        eprintln!("[peer] pings ANSWERED (XRPL_PEER_PONG=1): regular peers keep their sessions");
    } else {
        eprintln!("[peer] pings not answered (XRPL_PEER_PONG unset): regular peers drop us about every 2 min");
    }
    // Independence 7.2 (XRPL_NODE_IDENTITY=1): load the node key now, so its line comes at start-up.
    let _ = node_identity();
    if validations_to_peers_on() {
        eprintln!("[peer] our validations go to the hubs and every regular peer; peers' transactions are not relayed");
    } else {
        eprintln!("[peer] our validations go to the hubs only (XRPL_VALIDATIONS_TO_PEERS=0); peers' transactions are not relayed");
    }
    if sign_on_quorum() {
        eprintln!("[validator] signs a ledger once the trusted validators reach quorum on its hash (XRPL_SIGN_ON_QUORUM)");
    } else if std::env::var("XRPL_SIGN_ON_QUORUM").as_deref() == Ok("0") {
        eprintln!("[validator] signs the first hash a peer announces as accepted (XRPL_SIGN_ON_QUORUM=0)");
    } else {
        eprintln!("[validator] signs the first hash a peer announces as accepted: the quorum gate needs XRPL_OWN_VALIDATED=1");
    }
    if sign_on_witness() {
        eprintln!("[validator] short of quorum here, signs .39's validated hash when our own hash of the ledger is that hash (XRPL_SIGN_ON_WITNESS)");
    } else if sign_on_quorum() {
        eprintln!("[validator] short of quorum here, signs nothing (XRPL_SIGN_ON_WITNESS=0, or XRPL_OWN_HASH is off)");
    }
    if sign_own() {
        match own_break() {
            Some(b) => eprintln!("[validator] independence 5a: signs a ledger only with our own hash of it (XRPL_SIGN_OWN=1); breaker after {} s with nothing of ours signed", b.as_secs()),
            None => eprintln!("[validator] independence 5a: signs a ledger only with our own hash of it (XRPL_SIGN_OWN=1); breaker OFF (XRPL_OWN_BREAK=off): what we cannot make goes unsigned"),
        }
    } else if std::env::var("XRPL_SIGN_OWN").as_deref() == Ok("1") {
        eprintln!("[validator] XRPL_SIGN_OWN=1 needs the quorum gate and XRPL_OWN_HASH=1: independence 5a is off");
    }
    let outbound_tx2 = outbound_tx.clone();

    // Message dedup: hash of recent messages to avoid duplicates from multiple peers. A message xrpld would parse
    // again (a validation whose validator reference named no key yet, a proposal it could not check) is handed back.
    let seen_msgs: Arc<xrpl_node::peer::seen::SeenMessages> = Arc::new(xrpl_node::peer::seen::SeenMessages::new());

    // Periodic cleanup of seen messages (every 30s, clear all)
    let seen_cleanup = seen_msgs.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            seen_cleanup.clear();
        }
    });

    // Shared set of peers we've already connected/tried
    let known_peers: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let connected_count: Arc<std::sync::atomic::AtomicUsize> = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Track which peers are currently connected (for the peers page)
    let connected_peers: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    // XRPL_MAX_PEERS: a twin beside the live validator keeps fewer, to stay light on the peers it shares an IP with.
    let max_peers: usize = std::env::var("XRPL_MAX_PEERS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(125);

    // Seed with initial peers
    for peer in MAINNET_PEERS {
        known_peers.lock().insert(peer.to_string());
    }

    // Persistent validator identity — same key across restarts
    let validator_identity = Arc::new({
        let seed_path = xrpl_node::paths::seed_path();

        // VALAUDIT Phase 4 (va-04) — seed hygiene. Fatal on bad mode, atomic
        // 0600 create, fatal on malformed seed (no silent identity rotation).
        // See xrpl_node::paths::load_or_create_seed for full audit rationale.
        // XRPL_OBSERVE=1 (a twin that signs nothing): a fresh identity for the run, the seed file untouched.
        let observe = xrpl_node::observe::enabled();
        let (identity, was_created) = match xrpl_node::observe::validator_identity(observe, &seed_path) {
            Ok(pair) => pair,
            Err(msg) => {
                eprintln!("{msg}");
                std::process::exit(1);
            }
        };
        if observe {
            eprintln!("[validator] OBSERVE: a fresh identity for this run, no seed read or written, nothing signed or sent");
        } else if was_created {
            eprintln!("[validator] Generated NEW seed (saved to {seed_path}, mode 0600)");
        } else {
            eprintln!("[validator] Loaded persistent seed from {seed_path}");
        }
        eprintln!("[validator] Signing key (Secp256k1): {}", identity.public_key_hex());
        eprintln!("[validator] Master key (Ed25519):    {}", hex::encode(identity.master_public_key()));
        identity
    });

    // Build manifest once at startup — pre-encoded as a framed TMManifests message
    let manifest_bytes = xrpl_node::validation::build_manifest(&validator_identity);
    let manifest_frame: Arc<Vec<u8>> = Arc::new({
        use prost::Message;
        let tm_manifest = xrpl_node::peer::protocol::TmManifests {
            list: vec![xrpl_node::peer::protocol::TmManifest {
                stobject: manifest_bytes.clone(),
            }],
        };
        let payload = tm_manifest.encode_to_vec();
        let type_code: u16 = 2; // mtMANIFESTS
        let len = payload.len() as u32;
        let mut frame = Vec::with_capacity(6 + payload.len());
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(&type_code.to_be_bytes());
        frame.extend_from_slice(&payload);
        frame
    });
    eprintln!("[validator] Manifest built ({} bytes)", manifest_bytes.len());

    // Dedicated validation senders — multiple peers for redundancy. Each slot's status is shared with
    // /api/connections.
    let relay_status: Vec<Arc<Mutex<relay::RelayStatus>>> = relay::RELAY_HUBS.iter().map(|_| Arc::default()).collect();
    // Observing, no relay sessions: nothing of ours goes to the hubs.
    for (hubs, status) in relay::RELAY_HUBS.into_iter().zip(relay_status.iter().cloned()).filter(|_| !xrpl_node::observe::enabled()) {
        let val_send_outbound = outbound_tx.clone();
        let val_send_manifest = manifest_frame.clone();
        tokio::spawn(async move {
        // Carried across reconnects: the last validation this relay forwarded
        let mut memory = relay::RelayMemory::default();
        loop {
            let peer = relay::hub_for_attempt(hubs, status.lock().failures());
            eprintln!("[val-sender] Connecting to {peer} for validation relay...");
            let id = match NodeIdentity::generate() {
                Ok(i) => i,
                Err(_) => { tokio::time::sleep(Duration::from_secs(10)).await; continue; }
            };

            let hs = match timeout(
                Duration::from_secs(15),
                handshake::outbound_handshake(peer, &id, handshake::NETWORK_ID_MAINNET),
            ).await {
                Ok(Ok(h)) => h,
                attempt => {
                    let why = match attempt {
                        Ok(Err(e)) => e.to_string(),
                        _ => "no answer within 15s".to_string(),
                    };
                    let failures = {
                        let mut s = status.lock();
                        s.failed(peer, &why);
                        s.failures()
                    };
                    let wait = relay::retry_delay(failures);
                    eprintln!(
                        "[val-sender] Handshake with {peer} failed ({why}); {failures} in a row, next attempt in {}s",
                        wait.as_secs()
                    );
                    tokio::time::sleep(wait).await;
                    continue;
                }
            };

            eprintln!("[val-sender] Connected! Sending manifest + validations...");
            let mut stream = hs.stream;

            // Send manifest so peers know our validator identity, then the validation the last
            // connection may have lost
            match relay::open_session(&mut stream, &val_send_manifest, &memory).await {
                Ok(resent) => {
                    status.lock().opened(peer, std::time::Instant::now());
                    eprintln!("[val-sender] Manifest sent ({} bytes)", val_send_manifest.len());
                    if resent {
                        eprintln!("[val-sender] Re-sent the last validation to {peer}");
                    }
                }
                Err(e) => {
                    let failures = {
                        let mut s = status.lock();
                        s.failed(peer, &format!("manifest write failed: {e}"));
                        s.failures()
                    };
                    let wait = relay::retry_delay(failures);
                    eprintln!("[val-sender] Manifest write failed: {e}; next attempt in {}s", wait.as_secs());
                    tokio::time::sleep(wait).await;
                    continue;
                }
            }

            // Forward validations, answering the peer's keep-alive pings, until the connection ends
            let report = relay::run_session(stream, hs.remaining_bytes, val_send_outbound.subscribe(), &mut memory).await;
            status.lock().ended();
            let pongs = report.pongs;
            match report.end {
                relay::SessionEnd::WriteFailed(e) => {
                    eprintln!("[val-sender] Write failed: {e}, reconnecting... ({pongs} pings answered)");
                }
                relay::SessionEnd::ReadFailed(e) => {
                    eprintln!("[val-sender] Read failed: {e}, reconnecting... ({pongs} pings answered)");
                }
                relay::SessionEnd::PeerClosed => {
                    eprintln!("[val-sender] {peer} closed the connection, reconnecting... ({pongs} pings answered)");
                }
                relay::SessionEnd::Shutdown => return,
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    } // end for hubs

    // Periodically broadcast manifest so all peers get it
    let manifest_broadcast = manifest_frame.clone();
    let manifest_outbound = outbound_tx.clone();
    if !xrpl_node::observe::enabled() { tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let _ = manifest_outbound.send(manifest_broadcast.to_vec());
        }
    }); }

    // Live engine — opens RocksDB and applies transactions to real state
    // (created early so peer connections can serve ledger data)
    let rocks_db_path = xrpl_node::paths::state_rocks_path();

    // Reaudit 2026-06-10 finding F5: crash-consistency gate. A clean shutdown writes
    // clean_shutdown.marker; boot consumes it. Marker present => prior shutdown was
    // clean and state.rocks is consistent. Marker absent while state.rocks exists =>
    // unclean shutdown (OOM/SIGKILL/power) => state may be torn => refuse to start
    // (no auto-recovery by design). Operator wipes+resyncs, or sets XRPL_FORCE_START=1.
    let startup_integrity = {
        let marker_path = xrpl_node::paths::clean_shutdown_marker_path();
        let rocks_exists = std::path::Path::new(&rocks_db_path)
            .read_dir()
            .map(|mut d| d.next().is_some())
            .unwrap_or(false);
        let marker_exists = std::path::Path::new(&marker_path).exists();
        let force_start = std::env::var("XRPL_FORCE_START").map(|v| v == "1").unwrap_or(false);
        use xrpl_node::startup::StartupIntegrity::*;
        let integrity = xrpl_node::startup::assess_startup_integrity(rocks_exists, marker_exists, force_start);
        match &integrity {
            FreshStart => eprintln!("[validator] startup integrity (F5): no prior state — will bulk-sync"),
            CleanResume => eprintln!("[validator] startup integrity (F5): clean prior shutdown — resuming"),
            ForcedResume => eprintln!("[validator] startup integrity (F5): WARNING — unclean prior shutdown, XRPL_FORCE_START=1 set — resuming on possibly-torn state.rocks"),
            UncleanRefuse => {
                eprintln!("[validator] FATAL (reaudit F5): previous shutdown was unclean (no clean_shutdown.marker) but state.rocks exists — it may be torn (the hasher rebuilds from inconsistent state → account_hash strikes → halt). Wipe state.rocks + markers and bulk-resync per the runbook, or set XRPL_FORCE_START=1 to resume deliberately.");
                std::process::exit(1);
            }
        }
        // Consume the marker: until the next clean shutdown rewrites it, its absence
        // means this session did not exit cleanly.
        let _ = std::fs::remove_file(&marker_path);
        integrity
    };

    let live_engine: Arc<Mutex<Option<xrpl_node::engine::LiveEngine>>> = Arc::new(Mutex::new(
        match xrpl_node::engine::LiveEngine::open(std::path::Path::new(&rocks_db_path)) {
            Ok(e) => {
                eprintln!("[live-engine] Opened RocksDB with {} entries", e.entry_count());
                Some(e)
            }
            Err(e) => {
                eprintln!("[live-engine] Failed to open RocksDB: {e}");
                None
            }
        }
    ));

    // The mempool reads the state the engine holds: the fee settings and accounts (its fee floor and account check,
    // every build since 2026-12-09) and, with feature pq, the PQPublicKey entries account references (F1) name.
    // try_lock: a busy engine reads as "not found"; with no FeeSettings read the state checks are skipped, and an
    // account or key not found holds the transaction for now instead of blocking the peer loop.
    {
        let engine = live_engine.clone();
        xrpl_node::mempool::context::set_state_reader(Some(Box::new(move |key: &[u8; 32]| {
            engine.try_lock().and_then(|g| g.as_ref().and_then(|e| e.get(key)))
        })));
    }

    // Spawn connections to seed peers
    for peer in MAINNET_PEERS {
        spawn_peer_connection(
            peer.to_string(),
            tx2.clone(),
            known_peers.clone(),
            connected_count.clone(),
            max_peers,
            seen_msgs.clone(),
            connected_peers.clone(),
            outbound_tx.clone(),
            manifest_frame.clone(),
            live_engine.clone(),
            proposal_tx_for_handler.clone(),
        );
    }
    // Fast cold start (XRPL_PEER_CACHE, xrpl_node::peer_cache): the addresses that answered the last peer state
    // fetch, dialled now beside the bootstrap peers instead of waiting for TMEndpoints to name them. Only somewhere to
    // dial: every message a peer sends is checked as before. At most max_peers of them; the rest wait for discovery.
    if let Some(path) = std::env::var("XRPL_PEER_CACHE").ok().filter(|p| !p.is_empty()) {
        let cached: Vec<String> = xrpl_node::peer_cache::read(std::path::Path::new(&path))
            .into_iter()
            .filter(|a| !MAINNET_PEERS.contains(&a.as_str()))
            .take(max_peers)
            .collect();
        eprintln!("[peer] {} cached addresses dialled at once ({path})", cached.len());
        for peer in cached {
            if known_peers.lock().insert(peer.clone()) {
                spawn_peer_connection(
                    peer,
                    tx2.clone(),
                    known_peers.clone(),
                    connected_count.clone(),
                    max_peers,
                    seen_msgs.clone(),
                    connected_peers.clone(),
                    outbound_tx.clone(),
                    manifest_frame.clone(),
                    live_engine.clone(),
                    proposal_tx_for_handler.clone(),
                );
            }
        }
    }


    // Inbound peer listener on port 51235
    // Accepts TLS connections, does XRPL handshake, processes messages
    let inbound_tx = tx2.clone();
    let inbound_known = known_peers.clone();
    let inbound_count = connected_count.clone();
    let inbound_seen = seen_msgs.clone();
    let inbound_active = connected_peers.clone();
    let inbound_identity = NodeIdentity::generate().unwrap_or_else(|_| {
        eprintln!("[inbound] Failed to generate identity");
        std::process::exit(1);
    });
    // The key /crawl shows: the one node key when 7.2 is on.
    let node_pubkey_web = hex::encode(node_identity().unwrap_or(&inbound_identity).public_key());
    let inbound_connected_web = connected_count.clone();

    tokio::spawn(async move {
        // Independence 7.3: a private validator opens no placeholder listener (see `peer_private_on`).
        if peer_private_on() {
            eprintln!("[inbound] private (XRPL_PEER_PRIVATE=1): no listener on 51235; peers are dialled out only");
            return;
        }
        let listener = match tokio::net::TcpListener::bind("0.0.0.0:51235").await {
            Ok(l) => {
                eprintln!("[inbound] Listening for peer connections on port 51235");
                l
            }
            Err(e) => {
                eprintln!("[inbound] Failed to bind port 51235: {e}");
                return;
            }
        };

        loop {
            let (stream, addr) = match listener.accept().await {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("[inbound] Accept error: {e}");
                    continue;
                }
            };

            let peer_addr = addr.to_string();
            eprintln!("[inbound] Connection from {peer_addr}");

            let tx = inbound_tx.clone();
            let known = inbound_known.clone();
            let count = inbound_count.clone();
            let seen = inbound_seen.clone();
            let active = inbound_active.clone();
            let max = max_peers;

            tokio::spawn(async move {
                let current = count.load(std::sync::atomic::Ordering::Relaxed);
                if current >= max {
                    eprintln!("[inbound] At max peers, rejecting {peer_addr}");
                    return;
                }
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                active.lock().insert(peer_addr.clone());

                // For inbound, we just read messages (simplified — no full handshake for now)
                // The connection helps us appear in the network topology
                eprintln!("[inbound] Accepted {peer_addr}");

                // Hold connection open for a while so crawlers see us
                tokio::time::sleep(Duration::from_secs(300)).await;

                active.lock().remove(&peer_addr);
                count.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                eprintln!("[inbound] {peer_addr} disconnected");
            });
        }
    });

    // Engine state — load persisted stats, then track consensus round stats
    let persisted = PersistedStats::load();
    eprintln!("[engine] Loaded persisted stats: {} txs, {} ledgers, {} fees burned",
        persisted.total_txs, persisted.ledgers_processed, persisted.total_fees_burned);
    let mut initial_state = EngineState::default();
    initial_state.total_txs = persisted.total_txs;
    initial_state.total_fees_burned = persisted.total_fees_burned;
    initial_state.ledgers_processed = persisted.ledgers_processed;
    initial_state.ledger_seq = persisted.last_ledger_seq;
    initial_state.start_time_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let engine_state: Arc<Mutex<EngineState>> = Arc::new(Mutex::new(initial_state));

    // State hash computation — build SHAMap from RocksDB in background
    // State hash: first do a targeted re-sync of corrupted entries, then build SHAMap
    let bulk_syncer = Arc::new(xrpl_node::bulk_sync::BulkSyncer::new());
    let state_hash_computer = Arc::new(xrpl_node::state_hash::StateHashComputer::new());
    // Set cache path next to the RocksDB for instant restarts
    {
        let cache_dir = std::path::Path::new(&rocks_db_path).parent().unwrap_or(std::path::Path::new("."));
        state_hash_computer.set_cache_path(cache_dir.join("leaf_cache.bin"));
    }
    // Historical data — SQLite time-series for uptime tracking
    let history_store: Arc<parking_lot::Mutex<xrpl_node::history::HistoryStore>> = {
        let history_path = std::path::Path::new(&rocks_db_path)
            .parent().unwrap_or(std::path::Path::new("."))
            .join("history.sqlite");
        let store = xrpl_node::history::HistoryStore::open(history_path.to_str().unwrap_or("history.sqlite"))
            .expect("failed to open history database");
        Arc::new(parking_lot::Mutex::new(store))
    };

    // SIGTERM: park ws-sync at a ledger boundary, flush state.rocks, write the warm-restart resume
    // ticket when it parked at a verified ledger, then the F5 clean-shutdown marker. The leaf cache
    // is no longer saved here: nothing reads it, and the save held the hasher lock while a ledger
    // could land unverified (docs/superpowers/specs/2026-09-24-warm-restart-design.md).
    {
        let stop_db = live_engine.lock().as_ref().map(|e| e.db_arc());
        tokio::spawn(async move {
            let mut sigterm = tokio::signal::unix::signal(
                tokio::signal::unix::SignalKind::terminate()
            ).expect("failed to register SIGTERM handler");
            sigterm.recv().await;
            eprintln!("[shutdown] SIGTERM received — parking ws-sync at a ledger boundary...");
            let parked = xrpl_node::sync_stop::SYNC_STOP
                .request_stop_and_park(Duration::from_secs(20))
                .await;
            if let Some(db) = stop_db.as_ref() {
                match db.flush() {
                    Ok(()) => eprintln!("[shutdown] state.rocks flushed"),
                    Err(e) => eprintln!("[shutdown] state.rocks flush failed: {e}"),
                }
            }
            match parked {
                Some((seq, account_hash)) => {
                    let ticket = xrpl_node::resume::ResumeTicket {
                        seq,
                        account_hash,
                        written_at_unix: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0),
                    };
                    let path = xrpl_node::paths::resume_ticket_path();
                    match xrpl_node::resume::write_ticket(std::path::Path::new(&path), &ticket) {
                        Ok(()) => eprintln!("[shutdown] resume ticket written: #{seq}"),
                        Err(e) => eprintln!("[shutdown] resume ticket write failed ({e}) — the next start will be cold"),
                    }
                }
                None => eprintln!("[shutdown] ws-sync did not park at a verified ledger within 20 s — no resume ticket; the next start will be cold"),
            }
            // Reaudit F5: record a clean shutdown so the next boot knows state.rocks
            // is consistent and may be resumed (rather than treated as torn).
            let marker = xrpl_node::paths::clean_shutdown_marker_path();
            match std::fs::write(&marker, "clean") {
                Ok(()) => eprintln!("[shutdown] clean-shutdown marker written. Exiting."),
                Err(e) => eprintln!("[shutdown] FAILED to write clean-shutdown marker ({e}) — next boot will treat this as unclean. Exiting."),
            }
            std::process::exit(0);
        });
    }
    // FFI verifier — replays every ledger's txs through libxrpl (rippled's
    // C++ engine) and checks 100% TER agreement with mainnet. Feature-gated.
    #[cfg(feature = "ffi")]
    let ffi_verifier = {
        let rpc_urls: Vec<String> = std::env::var("XRPL_RPC_URLS")
            .or_else(|_| std::env::var("XRPL_RPC_URL"))
            .unwrap_or_else(|_| "http://127.0.0.1:5005".to_string())
            .split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        // Independence Step 4: from peers the amendments come from our own state, not RPC.
        let state_db = if xrpl_node::ledger_source::peers() { live_engine.lock().as_ref().map(|e| e.db_arc()) } else { None };
        match state_db {
            Some(db) => {
                eprintln!("[ffi] initializing FfiVerifier: peer source, amendments from our own state");
                Arc::new(xrpl_node::ffi_verifier::FfiVerifier::from_state(rpc_urls, db))
            }
            None if xrpl_node::ledger_source::peers() => {
                eprintln!("[ffi] FATAL: XRPL_LEDGER_SOURCE=peers with no state store open");
                std::process::exit(1);
            }
            None => {
                eprintln!("[ffi] initializing FfiVerifier with {} RPC endpoint(s)", rpc_urls.len());
                Arc::new(xrpl_node::ffi_verifier::FfiVerifier::new(rpc_urls))
            }
        }
    };
    #[cfg(not(feature = "ffi"))]
    let ffi_verifier: Option<Arc<()>> = None;
    #[cfg(feature = "ffi")]
    eprintln!("[ffi] verifier ready");

    let incremental_syncer = Arc::new(xrpl_node::incremental_sync::IncrementalSyncer::new());
    {
        let engine_guard = live_engine.lock();
        if let Some(ref eng) = *engine_guard {
            let db = eng.db_arc();
            let estimated = eng.entry_count() as u64;

            // Always do a full bulk sync to get clean, consistent state.
            // After completion: build SHAMap, then incremental sync takes over.
            // This will NOT re-trigger on restart — see the completion marker below.
            let marker_path = xrpl_node::paths::sync_complete_marker_path();
            let sync_done = std::path::Path::new(&marker_path).exists();

            let warm_requested = std::env::var("XRPL_WARM_RESUME").map(|v| v == "1").unwrap_or(false);
            // Independence Step 4: from peers there is no .39 to download a state from or to backfill with. A start
            // that is not a warm resume needs a state from peers first (scripts/peer_cold_start.sh).
            if xrpl_node::ledger_source::peers() && !warm_requested {
                eprintln!("[startup] peer source: no state to resume (XRPL_WARM_RESUME unset) — run scripts/peer_cold_start.sh, then start warm");
                std::process::exit(xrpl_node::resume::FALLBACK_EXIT_CODE);
            }
            if warm_requested {
                // Warm restart (docs/superpowers/specs/2026-09-24-warm-restart-design.md). Step 0: the
                // peer-driven legacy incremental syncer stays off for good, as in the bulk branch — it
                // would otherwise write later ledgers into state.rocks while the checks run.
                incremental_syncer.backfilling.store(true, std::sync::atomic::Ordering::SeqCst);
                // Fast resume (XRPL_EARLY_MIRROR): from peers the mirror loads at once anyway; start it now, beside
                // the checks below, instead of at ws-sync's first ledger. state.rocks is not written before then.
                #[cfg(feature = "ffi")]
                if xrpl_node::ledger_source::peers() && xrpl_node::fast_resume::early_mirror() {
                    match xrpl_node::resume::read_bookmark(&db) {
                        Some(at) if xrpl_node::native_shadow::start_early(&db, at) => {
                            eprintln!("[fast-resume] the mirror loads now, from the store at #{at}, beside the resume checks");
                        }
                        Some(_) => eprintln!("[fast-resume] the mirror did not start early: ws-sync loads it at its first ledger"),
                        None => eprintln!("[fast-resume] no bookmark in state.rocks: the mirror waits for ws-sync"),
                    }
                }
                let clean = startup_integrity == xrpl_node::startup::StartupIntegrity::CleanResume;
                let warm_db = db.clone();
                let warm_hash = state_hash_computer.clone();
                let warm_hist = history_store.clone();
                #[cfg(feature = "ffi")]
                let warm_ffi = Some(ffi_verifier.clone());
                #[cfg(not(feature = "ffi"))]
                let warm_ffi: Option<Arc<()>> = None;
                tokio::spawn(async move {
                    let ticket_path = xrpl_node::paths::resume_ticket_path();
                    let ticket_path = std::path::Path::new(&ticket_path);
                    // From peers, the validated ledger and its account hash come from our own quorum and the peers.
                    let resumed = if xrpl_node::ledger_source::peers() {
                        let net = xrpl_node::resume::PeerNetwork { wait: Duration::from_secs(120) };
                        xrpl_node::resume::run_warm_resume(&net, &warm_db, &warm_hash, clean, ticket_path).await
                    } else {
                        let net = xrpl_node::resume::RpcNetwork::new();
                        xrpl_node::resume::run_warm_resume(&net, &warm_db, &warm_hash, clean, ticket_path).await
                    };
                    match resumed {
                        Ok(v) => {
                            let _ = std::fs::write(xrpl_node::paths::sync_complete_marker_path(), v.entries.to_string());
                            eprintln!(
                                "[resume] OK: #{} verified (root {}) — rebuilt in {:.1}s, {} ledgers behind — ws-sync from #{}",
                                v.seq, &v.root[..16.min(v.root.len())], v.build_secs, v.gap, v.seq + 1
                            );
                            let ws_last = Arc::new(std::sync::atomic::AtomicU32::new(v.seq));
                            xrpl_node::ws_sync::start_ws_sync(warm_db, warm_hash, ws_last, Some(warm_hist), warm_ffi).await;
                        }
                        Err(reason) => {
                            eprintln!("[resume] FALLBACK: {reason}");
                            std::process::exit(xrpl_node::resume::FALLBACK_EXIT_CODE);
                        }
                    }
                });
            } else if sync_done {
                eprintln!("[startup] Sync already completed — building SHAMap directly (~{estimated} entries)");

                // Suppress inc-sync IMMEDIATELY — before SHAMap build starts.
                // Inc-sync must not touch the tree until backfill catches up.
                incremental_syncer.backfilling.store(true, std::sync::atomic::Ordering::SeqCst);

                state_hash_computer.start_computation(db.clone(), estimated);

                // Scan wallet count in background
                {
                    let wc_db = db.clone();
                    let wc_hash = state_hash_computer.clone();
                    tokio::task::spawn_blocking(move || {
                        wc_hash.scan_wallet_count(wc_db.as_ref());
                    });
                }

                // Backfill gap: read pinned ledger from download marker, catch up to current
                let backfill_db = db.clone();
                let backfill_hash = state_hash_computer.clone();
                let backfill_syncer = incremental_syncer.clone();
                let backfill_hist = history_store.clone();
                #[cfg(feature = "ffi")]
                let backfill_ffi = Some(ffi_verifier.clone());
                #[cfg(not(feature = "ffi"))]
                let backfill_ffi: Option<Arc<()>> = None;
                tokio::spawn(async move {
                    let history_store = backfill_hist;
                    // Wait for SHAMap to finish building
                    loop {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        if backfill_hash.is_ready() {
                            break;
                        }
                    }

                    // Read pinned ledger from download marker
                    let pinned_seq: u32 = std::fs::read_to_string(xrpl_node::paths::dl_done_path())
                        .ok()
                        .and_then(|s| {
                            // Format: "ledger #103122702 — ..."
                            s.split('#').nth(1)
                                .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
                                .and_then(|n| n.parse().ok())
                        })
                        .unwrap_or(0);

                    if pinned_seq == 0 {
                        eprintln!("[backfill] Could not read pinned ledger from dl_done.txt — skipping backfill");
                        return;
                    }

                    // Get current validated ledger from rippled
                    let rpc_url = std::env::var("XRPL_RPC_URL")
                        .unwrap_or_else(|_| "http://127.0.0.1:5005".to_string());
                    let client = reqwest::Client::builder()
                        .timeout(Duration::from_secs(10))
                        .build()
                        .unwrap_or_default();
                    let current_seq: u32 = match client
                        .post(rpc_url.as_str())
                        .json(&serde_json::json!({"method":"ledger","params":[{"ledger_index":"validated"}]}))
                        .send()
                        .await
                    {
                        Ok(resp) => {
                            resp.json::<serde_json::Value>().await.ok()
                                .and_then(|v| v["result"]["ledger"]["ledger_index"].as_str()
                                    .and_then(|s| s.parse().ok()))
                                .unwrap_or(0)
                        }
                        Err(_) => 0,
                    };

                    if current_seq > pinned_seq {
                        let gap = current_seq - pinned_seq;
                        eprintln!("[backfill] Gap: {gap} ledgers (#{pinned_seq} → #{current_seq})");
                        backfill_syncer.backfill_range(
                            pinned_seq,
                            current_seq,
                            backfill_db.clone(),
                            backfill_hash.clone(),
                        );

                        // Wait for backfill to finish before starting WS sync
                        // (avoids race: leaf cache built from partially-backfilled DB)
                        loop {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            if !backfill_syncer.backfilling.load(std::sync::atomic::Ordering::SeqCst) {
                                break;
                            }
                        }
                    } else {
                        eprintln!("[backfill] No gap — already current");
                    }

                    // Get latest validated ledger (backfill may have advanced past current_seq)
                    let ws_start: u32 = {
                        let c = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().unwrap_or_default();
                        match c.post(rpc_url.as_str())
                            .json(&serde_json::json!({"method":"ledger","params":[{"ledger_index":"validated"}]}))
                            .send().await {
                            Ok(r) => r.json::<serde_json::Value>().await.ok()
                                .and_then(|v| v["result"]["ledger"]["ledger_index"].as_str()
                                    .and_then(|s| s.parse().ok()))
                                .unwrap_or(current_seq),
                            Err(_) => current_seq,
                        }
                    };

                    let ws_last = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(ws_start));
                    eprintln!("[startup] Starting WS sync from #{ws_start} after backfill");
                    xrpl_node::ws_sync::start_ws_sync(backfill_db, backfill_hash, ws_last, Some(history_store.clone()), backfill_ffi).await;
                });
            } else {
                eprintln!("[startup] Running full state sync — this is the final one");
                // Suppress inc-sync during download to prevent race conditions.
                // Bulk download writes objects at the pinned ledger; inc-sync writes
                // newer versions. Without suppression, the download can overwrite
                // newer data with stale data from the pinned ledger.
                incremental_syncer.backfilling.store(true, std::sync::atomic::Ordering::SeqCst);
                bulk_syncer.start(db.clone(), 30_000_000);

                let syncer = bulk_syncer.clone();
                let hash_comp = state_hash_computer.clone();
                let backfill_syncer = incremental_syncer.clone();
                let startup_db = db.clone();
                let startup_hist = history_store.clone();
                #[cfg(feature = "ffi")]
                let startup_ffi = ffi_verifier.clone();
                #[cfg(not(feature = "ffi"))]
                let startup_ffi: () = ();
                tokio::spawn(async move {
                    let history_store = startup_hist;
                    loop {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        if !syncer.is_running() {
                            let synced = syncer.objects_synced();
                            let pinned = syncer.pinned_seq.load(std::sync::atomic::Ordering::SeqCst);
                            let _ = std::fs::write(marker_path, format!("{synced}"));

                            // Take the SHAMap built by the syncer
                            let built_map = syncer.shamap.lock().take();
                            if let Some(map) = built_map {
                                hash_comp.set_shamap(map);
                                eprintln!("[startup] SHAMap received ({synced} entries at #{pinned})");
                                // Scan for wallet count in background
                                let wc_db = startup_db.clone();
                                let wc_hash = hash_comp.clone();
                                tokio::task::spawn_blocking(move || {
                                    wc_hash.scan_wallet_count(wc_db.as_ref());
                                });
                            } else {
                                eprintln!("[startup] ERROR: no SHAMap from syncer");
                            }

                            // Skip second download — start WS sync directly from pinned ledger
                            // The first download data is at the pinned ledger; ws_sync catches up the gap
                            let ws_db = startup_db.clone();
                            let ws_hash = hash_comp.clone();
                            let ws_last = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(pinned));
                            // Save pinned ledger for restart backfill
                            let _ = std::fs::write(xrpl_node::paths::dl_done_path(),
                                format!("ledger #{pinned} — {synced} objects"));
                            let ws_hist = history_store.clone();
                            #[cfg(feature = "ffi")]
                            let ws_ffi = Some(startup_ffi.clone());
                            #[cfg(not(feature = "ffi"))]
                            let ws_ffi: Option<Arc<()>> = None;
                            tokio::spawn(async move {
                                xrpl_node::ws_sync::start_ws_sync(ws_db, ws_hash, ws_last, Some(ws_hist), ws_ffi).await;
                            });
                            eprintln!("[startup] WS sync from #{pinned} (no second download, inc-sync DISABLED)");
                            // Keep backfilling=true
                            break;
                        }
                    }
                });
            }
        }
    }

    // Background task: poll total_coins + account_hash from local rippled every 5s
    // (using local node — no rate limits, faster feedback on hash matching)
    let coins_engine = engine_state.clone();
    let hash_computer = state_hash_computer.clone();
    // Independence Step 4: from peers, the total is the newest landed ledger's own (its proven header).
    if xrpl_node::ledger_source::peers() {
        let coins_engine = coins_engine.clone();
        tokio::spawn(async move {
            loop {
                let coins = xrpl_node::ledger_source::LAST_TOTAL_DROPS.load(std::sync::atomic::Ordering::Relaxed);
                if coins > 0 {
                    let mut state = coins_engine.lock();
                    state.network_total_coins = coins;
                    state.lifetime_burned = ORIGINAL_SUPPLY_DROPS.saturating_sub(coins);
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }
    if !xrpl_node::ledger_source::peers() { tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client builder failed");
        let rpc_url = std::env::var("XRPL_RPC_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:5005".to_string());
        loop {
            if let Ok(resp) = client
                .post(rpc_url.as_str())
                .json(&serde_json::json!({
                    "method": "ledger",
                    "params": [{"ledger_index": "validated"}]
                }))
                .send()
                .await
            {
                if let Ok(body) = resp.json::<serde_json::Value>().await {
                    if let Some(coins_str) = body["result"]["ledger"]["total_coins"].as_str() {
                        if let Ok(coins) = coins_str.parse::<u64>() {
                            let mut state = coins_engine.lock();
                            state.network_total_coins = coins;
                            state.lifetime_burned = ORIGINAL_SUPPLY_DROPS.saturating_sub(coins);
                        }
                    }
                    // Hash verification is done inline by inc-sync after each rebuild.
                    // Don't compare here — the polling interval doesn't align with
                    // the rebuild cycle and would produce false mismatches.
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }); }

    // Persist engine stats to disk every 60s
    let persist_engine = engine_state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let state = persist_engine.lock().clone();
            let stats = PersistedStats {
                total_txs: state.total_txs + state.round_tx_count as u64,
                total_fees_burned: state.total_fees_burned + state.round_fees,
                ledgers_processed: state.ledgers_processed,
                last_ledger_seq: state.ledger_seq,
            };
            stats.save();
        }
    });

    // RPCA consensus engine
    let consensus = Arc::new(Mutex::new(xrpl_node::consensus_engine::ConsensusEngine::new()));

    // Independence 5.2(a): the shadow recorder for consensus rounds. It's off unless
    // XRPL_CONSENSUS_RECORD=1, and it only observes.
    xrpl_node::consensus_record::init();

    // Independence Step 9, each off unless switched on: the clock check (XRPL_CLOCK_CHECK=1, XRPL_CLOCK_GATE=1),
    // amendment votes for pending amendments only (XRPL_VOTE_PENDING_ONLY=1) and the validator list refreshed
    // while running (XRPL_UNL_REFRESH=1, after the first load below).
    xrpl_node::clock_check::start();
    xrpl_node::validation::log_vote_switch();
    xrpl_node::unl_refresh::log_switch();

    // Fetch UNL (trusted validators) from published sources — required for consensus threshold math
    {
        let consensus_for_unl = consensus.clone();
        tokio::spawn(async move {
            // Retried until a list loads (unl_fetch::unl_retry_delay): a publisher outage or a certificate fault
            // on its side must delay consensus tracking, not disable it for the life of the process — on
            // 2026-09-23 every restart since 09-21 had come up with the monitor frozen at round 1.
            let mut attempt = 0u32;
            let loaded = loop {
                match xrpl_node::unl_fetch::fetch_default_unl_verified().await {
                    Ok(entries) => {
                        xrpl_node::consensus_record::record_unl(&entries);
                        // Independence 4.5 (XRPL_OWN_VALIDATED=1): the list our own "validated" counts against.
                        xrpl_node::own_validated::set_unl(&entries);
                        // Feature pq: the list's manifests are the manifests we hold, so their ML-DSA-44 signing
                        // keys resolve the 33-byte validator references in proposals and validations.
                        #[cfg(feature = "pq")]
                        eprintln!(
                            "[pq] validator references held: {} (the manifests the engine holds: the list's, then the ledger's and peers')",
                            xrpl_node::manifests::note_entries(&entries)
                        );
                        let mut eng = consensus_for_unl.lock();
                        // TMProposeSet messages are signed with EPHEMERAL signing keys, not master keys.
                        // So we trust the signing keys in our UNL (extracted from each validator's manifest).
                        // Fall back to master key if no signing key available (manifest rotation not tracked yet).
                        let mut with_signing = 0;
                        for e in &entries {
                            if let Some(ref sk) = e.signing_key {
                                eng.unl.add_trusted(sk.clone());
                                with_signing += 1;
                            } else {
                                eng.unl.add_trusted(e.public_key.clone());
                            }
                        }
                        eprintln!(
                            "[consensus] UNL loaded: {} validators, {} with signing keys, trust_count={}",
                            entries.len(), with_signing, eng.unl.trusted_count()
                        );
                        break entries;
                    }
                    Err(e) => {
                        let wait = xrpl_node::unl_fetch::unl_retry_delay(attempt);
                        eprintln!("[consensus] UNL fetch failed: {e} — consensus idle, retrying in {}s", wait.as_secs());
                        tokio::time::sleep(wait).await;
                        attempt = attempt.saturating_add(1);
                    }
                }
            };
            // Independence Step 9 (XRPL_UNL_REFRESH=1): fetched and verified again while running; returns at once
            // when the switch is off.
            xrpl_node::unl_refresh::run(consensus_for_unl, loaded).await;
        });
    }

    // Consensus monitor: tracks tx_hash agreement across trusted validators.
    //
    // XRPL proposals only include added/removed transactions when the set is small.
    // For typical ledger closes (>8 txs), only current_tx_hash identifies the set,
    // and validators fetch contents via TMGetObjectByHash. So we track hash-level
    // agreement: "which tx_set hash do most validators propose?".
    let consensus_monitor: Arc<Mutex<ConsensusMonitor>> = Arc::new(Mutex::new(ConsensusMonitor::default()));

    // FFI health check — runs periodically to verify libxrpl integration stays healthy
    #[cfg(feature = "ffi")]
    let ffi_stats = {
        let stats = xrpl_node::ffi_engine::new_stats();
        eprintln!("[ffi] Linked against libxrpl {}", stats.lock().libxrpl_version);
        // Run initial health check
        let passed = xrpl_node::ffi_engine::health_check(&stats);
        eprintln!("[ffi] Initial health check: {}", if passed { "PASSED" } else { "FAILED" });
        // Periodic health checks (every 10s)
        let hc_stats = stats.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                xrpl_node::ffi_engine::health_check(&hc_stats);
            }
        });
        stats
    };
    {
        let monitor = consensus_monitor.clone();
        let consensus_for_monitor = consensus.clone();
        let mut prop_rx = proposal_tx.subscribe();
        tokio::spawn(async move {
            while let Ok(p) = prop_rx.recv().await {
                let validator_key_hex = hex::encode_upper(&p.validator_key);
                let tx_hash_hex = hex::encode_upper(&p.current_tx_hash);

                // Only track proposals from trusted UNL validators
                let is_trusted = consensus_for_monitor.lock().unl.is_trusted(&validator_key_hex);
                if !is_trusted {
                    continue;
                }

                let mut m = monitor.lock();
                m.record(validator_key_hex, tx_hash_hex, p.propose_seq, p.close_time);
            }
        });
    }

    // Consensus monitor driver: every 1s, check current agreement level
    {
        let monitor = consensus_monitor.clone();
        let consensus_for_check = consensus.clone();
        tokio::spawn(async move {
            let mut last_reported_hash: Option<String> = None;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let unl_size = consensus_for_check.lock().unl.trusted_count();
                let current_ledger = consensus_for_check.lock().ledger_seq;
                let mut m = monitor.lock();
                m.expire_old(current_ledger);
                let agreement = m.check_agreement(unl_size);
                if let Some(ref a) = agreement {
                    if last_reported_hash.as_ref() != Some(&a.tx_hash) {
                        eprintln!(
                            "[consensus] Agreement: {}/{} validators on tx_hash {}... ({:.0}%)",
                            a.count, unl_size, &a.tx_hash[..16.min(a.tx_hash.len())], a.pct * 100.0
                        );
                        last_reported_hash = Some(a.tx_hash.clone());
                    }
                }
            }
        });
    }

    // Subscribe to message events for engine tracking + validation signing + consensus
    let engine_rx = tx2.subscribe();
    let engine = engine_state.clone();
    let le = live_engine.clone();
    let val_identity = validator_identity.clone();
    let val_outbound = outbound_tx2.clone();
    let val_sse = tx2.clone();
    let consensus_loop = consensus.clone();
    let state_hash_for_close = state_hash_computer.clone();
    let inc_syncer = incremental_syncer.clone();
    let inc_hash_comp = state_hash_computer.clone();
    let mut last_validated_seq: u32 = 0;
    // With the quorum gate: the hash the first peer announced as accepted, for the last ledgers, to compare.
    let mut first_peer: std::collections::BTreeMap<u32, [u8; 32]> = std::collections::BTreeMap::new();
    // Independence 5a: when the validator last signed a hash of its own (the start, until it does).
    let mut last_own_at = std::time::Instant::now();
    // Buffer raw transactions per round for full ledger close
    let mut round_raw_txs: Vec<(xrpl_core::types::Hash256, Vec<u8>)> = Vec::new();
    tokio::spawn(async move {
        let mut rx = engine_rx;
        // VALAUDIT Phase 5 (va-05): RPC client for fetching closed-ledger headers
        // from local rippled in the signing path (to recompute the ledger_hash).
        let sign_rpc_url = std::env::var("XRPL_RPC_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:5005".to_string());
        let sign_rpc_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        // VALAUDIT Phase 5 (va-05) hard-gate arm switch — reaudit 2026-06-10, F1.
        // DEFAULT OFF. The 2026-05-31 deploy proved the trailing-verify form
        // unsound: ws-sync's account_hash TRAILS the live edge, so the gate
        // paired account_hash(N−lag) with header(N) → ledger_hash mismatch on
        // every ledger → refused all signing. Phase 3's 3-consecutive-match
        // streak gate remains the production protection; lockstep M1 is the
        // successor for independent in-round verification.
        let va05_enforce = std::env::var("XRPL_VA05_ENFORCE")
            .map(|v| v == "1")
            .unwrap_or(false);
        eprintln!(
            "[validator] va-05 hard signing gate: {}",
            if va05_enforce {
                "ENFORCED (XRPL_VA05_ENFORCE=1)"
            } else {
                "DISARMED (phase-3 streak gate active; set XRPL_VA05_ENFORCE=1 to re-arm)"
            }
        );
        loop {
            match rx.recv().await {
                Ok(event) => {
                    // VALAUDIT Phase 5 (va-05): scope the engine guard in a block so
                    // it is lexically dropped before the async signing path's RPC
                    // fetch below (a parking_lot guard can't be held across `.await`).
                    {
                    let mut state = engine.lock();

                    // Track ledger sequence changes (new round)
                    if let Some(seq) = event.ledger_seq {
                        if seq > state.ledger_seq {
                            // New ledger — finalize previous round
                            if state.ledger_seq > 0 {
                                state.total_txs += state.round_tx_count as u64;
                                state.total_fees_burned += state.round_fees;
                                state.ledgers_processed += 1;
                            }
                            // Reset round stats
                            state.ledger_seq = seq;
                            state.round_tx_count = 0;
                            state.round_fees = 0;
                            state.round_tx_types.clear();
                            state.round_supported = 0;
                            state.round_unsupported = 0;
                            state.round_validations = 0;
                            state.round_proposals = 0;

                            // Collect verification data + modified keylets (separate lock)
                            let (prev_modified, _modified_keys) = {
                                if let Some(ref mut eng) = *le.lock() {
                                    eng.new_round(seq)
                                } else {
                                    (Vec::new(), Vec::new())
                                }
                            };

                            // --- Full ledger close: apply all buffered txs ---
                            let prev_round_txs = std::mem::take(&mut round_raw_txs);
                            if !prev_round_txs.is_empty() {
                                let db_for_close = {
                                    le.lock().as_ref().map(|e| e.db_arc())
                                };
                                if let Some(db) = db_for_close {
                                    let prev_seq = seq.saturating_sub(1);
                                    let ledger_hash = event.ledger_hash.as_ref()
                                        .and_then(|h| hex::decode(h).ok())
                                        .and_then(|b| if b.len() == 32 {
                                            let mut arr = [0u8; 32];
                                            arr.copy_from_slice(&b);
                                            Some(arr)
                                        } else { None })
                                        .unwrap_or([0u8; 32]);

                                    let now_ripple = (std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .unwrap_or_default()
                                        .as_secs()
                                        .saturating_sub(946684800)) as u32;

                                    let total_coins = state.network_total_coins;

                                    // DISABLED: close_ledger reads from state_db which may interfere
                                    // with WS sync writes. Disable to test if this is the cause.
                                    if false {
                                    tokio::task::spawn_blocking(move || {
                                        let _ = xrpl_node::ledger_close::close_ledger(
                                            &db,
                                            &prev_round_txs,
                                            prev_seq,
                                            ledger_hash,
                                            total_coins,
                                            now_ripple,
                                            now_ripple.saturating_sub(4),
                                        );
                                    });
                                    } // end if false — close_ledger disabled

                                    // Incremental sync: fetch ALL changed state objects
                                    // (not just accounts — offers, trust lines, directories too)
                                    // Incremental sync — pointed at local rippled (localhost:5005)
                                    {
                                        let inc_db = le.lock().as_ref().map(|e| e.db_arc());
                                        if let Some(idb) = inc_db {
                                            inc_syncer.sync_ledger(
                                                prev_seq,
                                                idb,
                                                inc_hash_comp.clone(),
                                            );
                                        }
                                    }
                                }
                            }

                            eprintln!("[verify] Round ended, {prev_modified_count} accounts to verify, {key_count} keylets modified",
                                prev_modified_count = prev_modified.len(),
                                key_count = _modified_keys.len());
                            // Balance sampling removed — was fundamentally flawed
                            // (didn't account for incoming payments, only fee deductions).
                            // Real verification is the SHAMap root hash comparison
                            // in state_hash::set_network_hash().
                            let _ = prev_modified;
                        }
                    }

                    // Count all messages
                    state.total_messages += 1;

                    // Track by type
                    if event.msg_type == "Validation" {
                        state.total_validations += 1;
                        state.round_validations += 1;
                    } else if event.msg_type == "Proposal" {
                        state.total_proposals += 1;
                        state.round_proposals += 1;
                        // Feed proposals to consensus engine
                        if let Some(ref vkey) = event.validator {
                            // For now, we follow the network's consensus rather than
                            // independently proposing. We track proposals for convergence.
                            // TODO: parse the actual tx set from the proposal
                        }
                    } else if event.msg_type == "Transaction" {
                        if let Some(ref info) = event.tx_info {
                            state.round_tx_count += 1;
                            state.round_fees += info.fee;
                            *state.round_tx_types.entry(info.tx_type.clone()).or_insert(0) += 1;

                            if info.sig_verified { state.sig_ok += 1; } else { state.sig_fail += 1; }

                            if xrpl_ledger::tx::dispatch::is_supported(&info.tx_type) {
                                state.round_supported += 1;
                            } else {
                                state.round_unsupported += 1;
                            }

                            // Feed transaction to consensus mempool
                            {
                                let tx_hash_bytes = hex::decode(&info.hash).unwrap_or_default();
                                if tx_hash_bytes.len() >= 8 {
                                    let mut hash = [0u8; 32];
                                    hash[..tx_hash_bytes.len().min(32)].copy_from_slice(
                                        &tx_hash_bytes[..tx_hash_bytes.len().min(32)]
                                    );
                                    consensus_loop.lock().on_transaction(
                                        xrpl_core::types::Hash256(hash),
                                        info.raw_tx.clone(),
                                    );
                                }
                            }

                            // Buffer raw tx for full ledger close
                            if !info.raw_tx.is_empty() {
                                let mut hash = [0u8; 32];
                                let tx_hash_bytes = hex::decode(&info.hash).unwrap_or_default();
                                hash[..tx_hash_bytes.len().min(32)].copy_from_slice(
                                    &tx_hash_bytes[..tx_hash_bytes.len().min(32)]
                                );
                                round_raw_txs.push((xrpl_core::types::Hash256(hash), info.raw_tx.clone()));
                            }

                            // DISABLED: engine apply_transaction reads from state_db
                            // which may interfere with WS sync writes
                            // if let Some(ref mut eng) = *le.lock() { ... }
                        }
                    }

                    } // VALAUDIT Phase 5 (va-05): end engine-lock scope — `state`
                      // guard released here, before the async RPC fetch below.

                    // Trigger consensus on CLOSING events
                    if event.msg_type == "StatusChange" && event.detail.contains("CLOSING") {
                        if let Some(seq) = event.ledger_seq {
                            consensus_loop.lock().on_close_trigger(seq);
                        }
                    }

                    // The ledger to sign, its hash, and what named them. By default the first peer to announce a newer ledger
                    // as accepted names both. With the quorum gate (cycle 183, XRPL_SIGN_ON_QUORUM) the trusted validators'
                    // quorum names them, checked as each validation comes in; a peer's announcement is only kept to compare.
                    // When that quorum falls short here, .39's validated hash names them if our own hash of the ledger is
                    // that hash (cycle 184, XRPL_SIGN_ON_WITNESS).
                    let accepted = if event.msg_type == "StatusChange" && event.detail.contains("ACCEPTED") {
                        event.ledger_seq.map(|seq| {
                            // Get network's ledger hash from StatusChange
                            let hash: [u8; 32] = event.ledger_hash.as_ref()
                                .and_then(|h| hex::decode(h).ok())
                                .and_then(|b| if b.len() == 32 {
                                    let mut arr = [0u8; 32];
                                    arr.copy_from_slice(&b);
                                    Some(arr)
                                } else { None })
                                .unwrap_or([0u8; 32]);
                            (seq, hash)
                        })
                    } else {
                        None
                    };
                    let target = if sign_on_quorum() {
                        if let Some((seq, hash)) = accepted {
                            first_peer.entry(seq).or_insert(hash);
                            while first_peer.len() > 32 {
                                first_peer.pop_first();
                            }
                        }
                        if event.msg_type == "Validation" {
                            use xrpl_node::own_validated::Basis;
                            let picked = if sign_own() {
                                // 5a's breaker: nothing of our own to sign for OWN_BREAK, so the quorum's hash for the
                                // ledgers we cannot make, until ours signs again.
                                let breaker = own_break().is_some_and(|b| last_own_at.elapsed() > b);
                                if breaker != SIGN_BREAKER.swap(breaker, std::sync::atomic::Ordering::Relaxed) {
                                    eprintln!("[validator] 5a breaker {}", if breaker {
                                        "ON: nothing of our own signed for a while, signing the quorum's hash for ledgers we cannot make"
                                    } else {
                                        "off: signing our own hash again"
                                    });
                                }
                                xrpl_node::own_validated::next_own_to_sign(last_validated_seq, sign_on_witness(), breaker)
                            } else {
                                xrpl_node::own_validated::next_to_sign(last_validated_seq, sign_on_witness())
                            };
                            picked.map(|(seq, hash, basis)| {
                                (seq, hash, match basis { Basis::Own => "OWN", Basis::Witness => "WITNESS", Basis::Quorum => "QUORUM" })
                            })
                        } else {
                            None
                        }
                    } else {
                        accepted.filter(|(seq, _)| *seq > last_validated_seq).map(|(seq, hash)| (seq, hash, "VERIFIED"))
                    };
                    if let Some((seq, network_hash_bytes, named_by)) = target {
                        use std::sync::atomic::Ordering;
                        if sign_on_quorum() {
                            if last_validated_seq > 0 && seq > last_validated_seq + 1 {
                                // Passed over: those the quorum here named went unsigned for want of a hash of our
                                // own (5a, until the breaker), the rest for want of a quorum.
                                let passed = u64::from(seq - last_validated_seq - 1);
                                let named = xrpl_node::own_validated::reached_in(last_validated_seq + 1, seq).min(passed);
                                SIGN_NO_OWN.fetch_add(named, Ordering::Relaxed);
                                SIGN_NO_QUORUM.fetch_add(passed - named, Ordering::Relaxed);
                            }
                            if let Some(peer) = first_peer.get(&seq).filter(|p| **p != network_hash_bytes) {
                                SIGN_FIRST_PEER_DIFFERED.fetch_add(1, Ordering::Relaxed);
                                eprintln!("[validator] #{seq}: the first peer to announce it named {}..., the {} named {}... (signing that)",
                                    hex::encode(&peer[..8]),
                                    match named_by {
                                        "OWN" => "trusted validators' quorum and our own hash",
                                        "WITNESS" => ".39 and our own hash",
                                        _ => "trusted validators' quorum",
                                    },
                                    hex::encode(&network_hash_bytes[..8]));
                            }
                        }
                        last_validated_seq = seq;

                        // VALAUDIT Phase 3 (va-03) — Signing Gate, simple form.
                        // Refuse to sign until our independently-computed
                        // account_hash has matched the network's for at least
                        // 3 consecutive ledgers (StateHashComputer::is_ready_to_sign).
                        //
                        // Pre-Phase-3 behavior: hash_source was just a log label;
                        // the validator signed network_hash_bytes regardless of
                        // whether we'd verified anything. Per the audit, that gate
                        // was tautological and effectively a no-op security control.
                        //
                        // Post-Phase-3: skip categorically (no sign, no broadcast)
                        // for either of two reasons, both counted for /metrics +
                        // /api/state-hash visibility:
                        //   - not_ready: consecutive_matches < 3
                        //   - zero_hash: StatusChange arrived without ledger_hash
                        //
                        // Operational expectation: ~3 not_ready skips at warmup
                        // after every restart, then a clean stream of VERIFIED
                        // signs forever. Mainnet 7-day watch confirms this.
                        if network_hash_bytes == [0u8; 32] {
                            state_hash_for_close.validations_skipped_zero_hash
                                .fetch_add(1, Ordering::Relaxed);
                            eprintln!("[validator] Declining to sign #{seq}: zero ledger_hash from StatusChange");
                            let _ = val_sse.send(MessageEvent {
                                seq: 0, time: 0.0,
                                msg_type: "ValidationSkipped".into(),
                                detail: format!("zero ledger_hash from StatusChange"),
                                ledger_seq: Some(seq),
                                ledger_hash: None, peers: None, validator: None, tx_info: None,
                            });
                            continue;
                        }
                        if !state_hash_for_close.is_ready_to_sign() {
                            let n = state_hash_for_close.consecutive_matches.load(Ordering::Acquire);
                            state_hash_for_close.validations_skipped_not_ready
                                .fetch_add(1, Ordering::Relaxed);
                            eprintln!("[validator] Declining to sign #{seq}: only {n} consecutive matches (need 3)");
                            let _ = val_sse.send(MessageEvent {
                                seq: 0, time: 0.0,
                                msg_type: "ValidationSkipped".into(),
                                detail: format!("only {n} consecutive matches (need 3)"),
                                ledger_seq: Some(seq),
                                ledger_hash: None, peers: None, validator: None, tx_info: None,
                            });
                            continue;
                        }
                        // VALAUDIT Phase 5 (va-05) — Signing Gate, hard form.
                        // DISARMED BY DEFAULT (reaudit 2026-06-10, finding F1)
                        // — see the va05_enforce switch above the loop. When
                        // off, this is byte-for-byte the pre-va05 production
                        // path that has signed cleanly since 2026-05-31.
                        let (ledger_hash_bytes, hash_source) = if !va05_enforce {
                            // Phase-3-only path: the 3-consecutive-match streak
                            // gate is open — sign the network's announced hash.
                            (network_hash_bytes, named_by)
                        } else {
                            // Phase 3 above proved our account_hash matched the
                            // network's for 3+ ledgers. Now recompute the FULL
                            // ledger_hash from the header fields + OUR account_hash
                            // and sign it only if it equals the network's — so the
                            // signature proves independent verification of THIS
                            // ledger. Refuse on any divergence (or missing data).
                            // KNOWN UNSOUND against the live edge (account_hash
                            // trails) — re-arm only for testing.
                            let our_account_hash = match state_hash_for_close.current_hash() {
                                Some(h) => h,
                                None => {
                                    eprintln!("[validator] Declining to sign #{seq}: no locally-computed account_hash");
                                    let _ = val_sse.send(MessageEvent {
                                        seq: 0, time: 0.0,
                                        msg_type: "ValidationSkipped".into(),
                                        detail: "no local account_hash".into(),
                                        ledger_seq: Some(seq),
                                        ledger_hash: None, peers: None, validator: None, tx_info: None,
                                    });
                                    continue;
                                }
                            };
                            let close_hdr = match fetch_close_header(&sign_rpc_client, &sign_rpc_url, seq).await {
                                Some(h) => h,
                                None => {
                                    eprintln!("[validator] Declining to sign #{seq}: could not fetch ledger header for independent verification");
                                    let _ = val_sse.send(MessageEvent {
                                        seq: 0, time: 0.0,
                                        msg_type: "ValidationSkipped".into(),
                                        detail: "ledger header fetch failed".into(),
                                        ledger_seq: Some(seq),
                                        ledger_hash: None, peers: None, validator: None, tx_info: None,
                                    });
                                    continue;
                                }
                            };
                            let verified_hash = match xrpl_node::state_hash::verify_ledger_for_signing(
                                seq,
                                close_hdr.total_drops,
                                &close_hdr.parent_hash,
                                &close_hdr.tx_hash,
                                &our_account_hash.0,
                                close_hdr.parent_close_time,
                                close_hdr.close_time,
                                close_hdr.close_resolution,
                                close_hdr.close_flags,
                                &network_hash_bytes,
                            ) {
                                Some(our_hash) => {
                                    state_hash_for_close.record_ledger_hash_result(true);
                                    our_hash
                                }
                                None => {
                                    state_hash_for_close.record_ledger_hash_result(false);
                                    let ours = xrpl_node::state_hash::compute_ledger_hash(
                                        seq, close_hdr.total_drops, &close_hdr.parent_hash,
                                        &close_hdr.tx_hash, &our_account_hash.0, close_hdr.parent_close_time,
                                        close_hdr.close_time, close_hdr.close_resolution, close_hdr.close_flags,
                                    );
                                    eprintln!("[SEV-1] [validator] Declining to sign #{seq}: ledger_hash MISMATCH ours={} network={}",
                                        hex::encode(&ours.0[..8]), hex::encode(&network_hash_bytes[..8]));
                                    let _ = val_sse.send(MessageEvent {
                                        seq: 0, time: 0.0,
                                        msg_type: "ValidationSkipped".into(),
                                        detail: format!("ledger_hash_mismatch ours={} network={}",
                                            hex::encode(&ours.0[..8]), hex::encode(&network_hash_bytes[..8])),
                                        ledger_seq: Some(seq),
                                        ledger_hash: None, peers: None, validator: None, tx_info: None,
                                    });
                                    continue;
                                }
                            };
                            (verified_hash, "INDEPENDENT")
                        };

                        // Gate passed (ready_to_sign && non-zero hash) — proceed.
                        {

                        // Independence Step 9 (XRPL_CLOCK_GATE=1): no signature while the time servers
                        // agree our clock is more than 1 s off. Never on "no answer" (clock_check).
                        if let Some(why) = xrpl_node::clock_check::gate_skip() {
                            eprintln!("[validator] Declining to sign #{seq}: {why}");
                            let _ = val_sse.send(MessageEvent {
                                seq: 0, time: 0.0,
                                msg_type: "ValidationSkipped".into(),
                                detail: why,
                                ledger_seq: Some(seq),
                                ledger_hash: None, peers: None, validator: None, tx_info: None,
                            });
                            continue;
                        }

                        // Amendment votes ride the VOTING ledger — the one
                        // directly before a flag ledger (seq % 256 == 255),
                        // rippled `isVotingLedger()`; the flag ledger itself
                        // (seq % 256 == 0) tallies them. With XRPL_VOTE_PENDING_ONLY=1,
                        // only those mainnet has not enabled (validation::amendment_votes).
                        let amendments = if xrpl_node::consensus::amendment_vote::is_voting_ledger(seq) {
                            let a = xrpl_node::validation::amendment_votes();
                            eprintln!("[validator] Voting ledger #{seq} (flag ledger #{}) — voting on {} amendments", seq + 1, a.len());
                            Some(a)
                        } else {
                            None
                        };

                        // XRPL_OBSERVE: everything up to here ran; count it instead of signing and sending.
                        if xrpl_node::observe::enabled() {
                            xrpl_node::observe::WOULD_SIGN.fetch_add(1, Ordering::Relaxed);
                            if matches!(named_by, "OWN" | "WITNESS") {
                                xrpl_node::observe::WOULD_SIGN_OWN.fetch_add(1, Ordering::Relaxed);
                                last_own_at = std::time::Instant::now();
                            }
                            continue;
                        }
                        let validation_bytes = xrpl_node::validation::sign_validation(
                            &val_identity, seq, &ledger_hash_bytes,
                            amendments.as_deref(),
                        );

                        if !validation_bytes.is_empty() {
                            // Wrap in TMValidation protobuf
                            use prost::Message;
                            // rippled 3.5.0 removed checkedSignature and hops (xrpl.proto:184, reserved
                            // 2, 3); a peer counts either as an unknown field (MessageLimits.h:80).
                            let tm_val = xrpl_node::peer::protocol::TmValidation {
                                validation: validation_bytes,
                            };
                            // Encode as framed peer message: 4-byte len + 2-byte type + payload
                            let payload = tm_val.encode_to_vec();
                            let type_code: u16 = 41; // mtVALIDATION
                            let len = payload.len() as u32;
                            let mut frame = Vec::with_capacity(6 + payload.len());
                            frame.extend_from_slice(&len.to_be_bytes());
                            frame.extend_from_slice(&type_code.to_be_bytes());
                            frame.extend_from_slice(&payload);

                            // Broadcast to all connected peers via outbound channel
                            let _ = val_outbound.send(frame);

                            // Notify the frontend
                            let hash_short = hex::encode(&ledger_hash_bytes[..8]);
                            let _ = val_sse.send(MessageEvent {
                                seq: 0, time: 0.0,
                                msg_type: "OurValidation".into(),
                                detail: format!("Validated #{seq} hash={hash_short}..."),
                                ledger_seq: Some(seq),
                                ledger_hash: None, peers: None, validator: None, tx_info: None,
                            });
                            eprintln!("[validator] Signed validation for ledger #{seq} hash={hash_short}... (src={hash_source})");
                            SIGNED.fetch_add(1, Ordering::Relaxed);
                            xrpl_node::own_validated::note_signed(seq);
                            if named_by == "WITNESS" {
                                SIGN_WITNESSED.fetch_add(1, Ordering::Relaxed);
                            }
                            // Our own hash of the ledger was checked (5a, or 184's witness), or it was not.
                            let own = matches!(named_by, "OWN" | "WITNESS");
                            if own {
                                SIGN_OWN.fetch_add(1, Ordering::Relaxed);
                                last_own_at = std::time::Instant::now();
                            } else {
                                SIGN_BORROWED.fetch_add(1, Ordering::Relaxed);
                            }
                            xrpl_node::independence_days::signed(seq, own);
                        }
                        } // gate-passed scope
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });

    // Peer info cache — crawled versions/names
    let peer_info_cache: Arc<Mutex<std::collections::HashMap<String, String>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));

    // Background: crawl connected peers for version info
    let crawl_cache = peer_info_cache.clone();
    let crawl_active = connected_peers.clone();
    tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
            .danger_accept_invalid_certs(true)
            .build()
            .expect("reqwest client builder failed");
        loop {
            let peers: Vec<String> = crawl_active.lock().iter().cloned().collect();
            for addr in peers {
                if crawl_cache.lock().contains_key(&addr) {
                    continue;
                }
                let ip = addr.split(':').next().unwrap_or(&addr);
                let port = addr.split(':').nth(1).unwrap_or("51235");
                let url = format!("https://{}:{}/crawl", ip, port);
                if let Ok(resp) = client.get(&url).send().await {
                    if let Ok(body) = resp.json::<serde_json::Value>().await {
                        crawl_cache.lock().insert(addr.clone(), xrpl_node::version::crawl_label(&body));
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });

    // Share peer state with web handlers
    let web_known = known_peers.clone();
    let web_connected = connected_count.clone();
    let web_active = connected_peers.clone();
    let web_peer_info = peer_info_cache.clone();

    // Web server
    let app = Router::new()
        .route("/", get(validator_page))
        .route("/feed", get(index_page))
        .route("/consensus", get(consensus_page))
        .route("/validator", get(validator_page))
        .route("/incidents", get(incidents_page))
        .route("/historical", get(historical_page))
        .route("/network", get(network_page))
        .route("/page/{name}", get(catch_all_page))
        .route("/dashboard", get(metrics_page))
        .route("/metrics", get({
            let prom_hash = state_hash_computer.clone();
            let prom_engine = engine_state.clone();
            let prom_connected = connected_count.clone();
            let prom_le = live_engine.clone();
            let prom_start = start_time;
            move || {
                let prom_hash = prom_hash.clone();
                let prom_engine = prom_engine.clone();
                let prom_connected = prom_connected.clone();
                let prom_le = prom_le.clone();
                async move {
                    let hash_status = prom_hash.status.lock().clone();
                    let engine = prom_engine.lock().clone();
                    let peers = prom_connected.load(std::sync::atomic::Ordering::Relaxed);
                    let db_entries = prom_le.lock().as_ref().map(|e| e.entry_count() as u64).unwrap_or(0);
                    let round_time = hash_status.sync_log.first().map(|e| e.time_secs).unwrap_or(0.0);

                    let snap = xrpl_node::rpc::metrics::ValidatorMetricsSnapshot {
                        uptime_secs: prom_start.elapsed().as_secs(),
                        peer_count: peers,
                        ledger_seq: hash_status.ledger_seq,
                        messages_received: 0, // TODO: wire node_metrics
                        messages_sent: 0,
                        consecutive_matches: hash_status.consecutive_matches,
                        total_matches: hash_status.total_matches,
                        total_mismatches: hash_status.total_mismatches,
                        round_time_secs: round_time,
                        compute_time_secs: hash_status.compute_time_secs,
                        state_objects: db_entries,
                        ready_to_sign: hash_status.ready_to_sign,
                        total_txs: engine.total_txs,
                        validations_skipped_not_ready: prom_hash.validations_skipped_not_ready
                            .load(std::sync::atomic::Ordering::Relaxed),
                        validations_skipped_zero_hash: prom_hash.validations_skipped_zero_hash
                            .load(std::sync::atomic::Ordering::Relaxed),
                        ledger_hash_match_ratio: prom_hash.ledger_hash_match_ratio(),
                        lockstep_shadow_match_ratio: xrpl_node::ws_sync::lockstep_meter().match_ratio(),
                    };
                    let mut body = xrpl_node::rpc::metrics::render_prometheus(&snap);
                    body.push_str(&xrpl_node::consensus::sig_verify::metrics_text());
                    body.push_str(&xrpl_node::amendment_guard::metrics_text());
                    body.push_str(&xrpl_node::native_meta::metrics_text());
                    body.push_str(&xrpl_node::invariant_watch::metrics_text());
                    body.push_str(&xrpl_node::native_order::metrics_text());
                    body.push_str(&xrpl_node::peer_fetch::metrics_text());
                    body.push_str(&xrpl_node::own_validated::metrics_text());
                    body.push_str(&xrpl_node::ledger_source::metrics_text());
                    body.push_str(&xrpl_node::own_hash::metrics_text());
                    (
                        axum::http::StatusCode::OK,
                        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
                        body,
                    )
                }
            }
        }))
        .route("/peers", get(peers_page))
        .route("/state", get(state_page))
        .route("/events", get(move || sse_handler(tx.clone())))
        .route("/crawl", get({
            let crawl_pubkey = node_pubkey_web.clone();
            let crawl_connected = inbound_connected_web.clone();
            move || {
                let pk = crawl_pubkey.clone();
                let cc = crawl_connected.clone();
                async move {
                    let connected = cc.load(std::sync::atomic::Ordering::Relaxed);
                    axum::Json(serde_json::json!({
                        "server": {
                            "build_version": xrpl_node::version::PEER_VERSION,
                            "server_state": "full",
                            "pubkey_node": pk,
                        },
                        "overlay": {
                            "active": [],
                        },
                        "counts": {
                            "connected": connected,
                        }
                    }))
                }
            }
        }))
        .route("/api/sync-status", get({
            let sync_le = live_engine.clone();
            let sync_bulk = bulk_syncer.clone();
            move || {
                let sync_le = sync_le.clone();
                let sync_bulk = sync_bulk.clone();
                async move {
                    // Check completion marker first — if it exists, sync is done
                    let marker_count: u64 = std::fs::read_to_string(xrpl_node::paths::sync_complete_marker_path())
                        .ok()
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or(0);

                    let rocks_path = xrpl_node::paths::state_rocks_path();
                    let db_size_mb = std::fs::read_dir(&rocks_path)
                        .map(|es| es.filter_map(|e| e.ok())
                            .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
                            .sum::<u64>())
                        .unwrap_or(0) / 1_048_576;

                    if marker_count > 0 {
                        // Sync completed — show 100%
                        axum::Json(serde_json::json!({
                            "objects": marker_count,
                            "estimated_total": marker_count,
                            "percent": 100.0,
                            "size_mb": db_size_mb,
                            "syncing": false,
                            "sync_rate": 0,
                            "sync_objects": marker_count,
                            "sync_eta_secs": 0,
                        }))
                    } else {
                        // Still syncing — show bulk sync progress
                        let bulk = sync_bulk.status.lock().clone();
                        let entries = if let Some(ref eng) = *sync_le.lock() {
                            eng.entry_count() as u64
                        } else { 0 };
                        let estimated_total: u64 = 30_000_000;
                        let pct = (entries as f64 / estimated_total as f64 * 100.0).min(100.0);
                        axum::Json(serde_json::json!({
                            "objects": entries,
                            "estimated_total": estimated_total,
                            "percent": (pct * 10.0).round() / 10.0,
                            "size_mb": db_size_mb,
                            "syncing": bulk.running,
                            "sync_rate": (bulk.rate * 10.0).round() / 10.0,
                            "sync_objects": bulk.objects_synced,
                            "sync_eta_secs": bulk.estimated_remaining_secs.round() as u64,
                        }))
                    }
                }
            }
        }))
        .route("/api/engine", get({
            let engine_web = engine_state.clone();
            let le_web = live_engine.clone();
            #[cfg(feature = "ffi")]
            let ffi_web = ffi_verifier.clone();
            move || {
                let engine_web = engine_web.clone();
                let le_web = le_web.clone();
                #[cfg(feature = "ffi")]
                let ffi_web = ffi_web.clone();
                async move {
                    let state = engine_web.lock().clone();
                    let mut json = serde_json::to_value(&state).unwrap_or_default();
                    // Add live engine stats
                    if let Some(ref eng) = *le_web.lock() {
                        let verify_pct = if eng.verified_total > 0 {
                            eng.verified_match as f64 / eng.verified_total as f64 * 100.0
                        } else { 0.0 };
                        json["live_engine"] = serde_json::json!({
                            "active": true,
                            "entries": eng.entry_count(),
                            "round_applied": eng.round_applied,
                            "round_failed": eng.round_failed,
                            "total_applied": eng.total_applied,
                            "total_failed": eng.total_failed,
                            "total_coins": eng.total_coins,
                            "verified_match": eng.verified_match,
                            "verified_mismatch": eng.verified_mismatch,
                            "verified_total": eng.verified_total,
                            "verify_pct": (verify_pct * 10.0).round() / 10.0,
                        });
                    } else {
                        json["live_engine"] = serde_json::json!({"active": false});
                    }
                    // FFI verification stats (replaces deprecated tx_engine)
                    #[cfg(feature = "ffi")]
                    {
                        let ffi_stats = ffi_web.stats();
                        json["ffi_verifier"] = serde_json::to_value(&ffi_stats).unwrap_or_default();
                    }
                    #[cfg(not(feature = "ffi"))]
                    {
                        json["ffi_verifier"] = serde_json::json!({"enabled": false, "note": "build with --features ffi"});
                    }
                    // Independence 2.7: our own transaction records, in shadow.
                    json["native_meta"] = xrpl_node::native_meta::json();
                    json["invariants"] = xrpl_node::invariant_watch::json();
                    // Independence 3.3: our own order and passes.
                    json["native_order"] = xrpl_node::native_order::json();
                    // Independence 4.1: ledgers fetched from peers.
                    json["peer_fetch"] = xrpl_node::peer_fetch::json();
                    json["ledger_source"] = xrpl_node::ledger_source::json();
                    json["witness"] = xrpl_node::witness::json();
                    json["observe"] = xrpl_node::observe::json();
                    // Independence 4.5: "validated" from our own count of trusted validations.
                    json["own_validated"] = xrpl_node::own_validated::json();
                    // Cycles 183-185: what the validator signs, and how often the first peer's hash was another.
                    json["signing"] = serde_json::json!({
                        "on_quorum": sign_on_quorum(),
                        "on_witness": sign_on_witness(),
                        "own_only": sign_own(),
                        "breaker": SIGN_BREAKER.load(std::sync::atomic::Ordering::Relaxed),
                        "signed": SIGNED.load(std::sync::atomic::Ordering::Relaxed),
                        "own": SIGN_OWN.load(std::sync::atomic::Ordering::Relaxed),
                        "borrowed": SIGN_BORROWED.load(std::sync::atomic::Ordering::Relaxed),
                        "witnessed": SIGN_WITNESSED.load(std::sync::atomic::Ordering::Relaxed),
                        "first_peer_differed": SIGN_FIRST_PEER_DIFFERED.load(std::sync::atomic::Ordering::Relaxed),
                        "no_quorum": SIGN_NO_QUORUM.load(std::sync::atomic::Ordering::Relaxed),
                        "no_own": SIGN_NO_OWN.load(std::sync::atomic::Ordering::Relaxed),
                    });
                    // The Independence page's count: days signing our own hash, from peer data.
                    json["independence"] = xrpl_node::independence_days::json();
                    // Independence 5.5: our own ledger hash, from the parts we made, trailing the network.
                    json["own_hash"] = xrpl_node::own_hash::json();
                    // Independence Step 9: the clock's offset from the time servers (XRPL_CLOCK_CHECK=1).
                    json["clock"] = xrpl_node::clock_check::json();
                    // Stage 4 Phase A: native-engine shadow counters.
                    #[cfg(feature = "ffi")]
                    {
                        use std::sync::atomic::Ordering::Relaxed;
                        let s = xrpl_node::native_shadow::stats();
                        json["native_shadow"] = serde_json::json!({
                            "enabled": s.enabled.load(Relaxed) == 1,
                            "hydrated": s.hydrated.load(Relaxed) == 1,
                            "hydrate_objects": s.hydrate_objects.load(Relaxed),
                            "hydrate_decode_err": s.hydrate_decode_err.load(Relaxed),
                            "hydrate_ms": s.hydrate_ms.load(Relaxed),
                            "ledgers": s.ledgers.load(Relaxed),
                            "full_match": s.full_match.load(Relaxed),
                            "overlay_diverged": s.overlay_diverged.load(Relaxed),
                            "txs_applied": s.txs_applied.load(Relaxed),
                            "ter_matched": s.ter_matched.load(Relaxed),
                            "ter_mismatched": s.ter_mismatched.load(Relaxed),
                            // Batch INNER disagreements, kept OUT of
                            // ter_mismatched so ter_matched + ter_mismatched
                            // stays == txs_applied (one per ledger entry).
                            "batch_inner_ter_mm": s.batch_inner_ter_mm.load(Relaxed),
                            "keys_compared": s.keys_compared.load(Relaxed),
                            "key_missing": s.key_missing.load(Relaxed),
                            "key_extra": s.key_extra.load(Relaxed),
                            "key_noop_missing": s.key_noop_missing.load(Relaxed),
                            "key_noop_extra": s.key_noop_extra.load(Relaxed),
                            "byte_mismatch": s.byte_mismatch.load(Relaxed),
                            // The receipt canary: plants and how many the
                            // compare flagged (fired > detected = blind).
                            "canary_fired": s.canary_fired.load(Relaxed),
                            "canary_detected": s.canary_detected.load(Relaxed),
                            "skipped_gap": s.skipped_gap.load(Relaxed),
                            "skipped_unverified": s.skipped_unverified.load(Relaxed),
                            "hydrate_skipped_lowmem": s.hydrate_skipped_lowmem.load(Relaxed),
                            "hydrate_reencode_bad": s.hydrate_reencode_bad.load(Relaxed),
                            "reconcile_leaks": s.reconcile_leaks.load(Relaxed),
                            "leak_retry_fixed": s.leak_retry_fixed.load(Relaxed),
                            "map_op_err": s.map_op_err.load(Relaxed),
                            "apply_ms_last": s.apply_ms_last.load(Relaxed),
                            // Stage 4 Phase B: ledgers our overlay wrote, and
                            // why the others were written from the network.
                            "writer": {
                                "enabled": s.writer_enabled.load(Relaxed) == 1,
                                "native": s.writer_native.load(Relaxed),
                                "unready": s.writer_unready.load(Relaxed),
                                "refused": s.writer_refused.load(Relaxed),
                                "distrusted": s.writer_distrusted.load(Relaxed),
                                "mismatch": s.writer_mismatch.load(Relaxed),
                                // Hash failures on our bytes in the last 1000 ledgers (3 or more: the
                                // alarm; the writer stays on), and how many the mirror came through
                                // by patching in place.
                                "strikes": s.writer_strikes.load(Relaxed),
                                "patched": s.writer_patched.load(Relaxed),
                            },
                        });
                    }
                    axum::Json(json)
                }
            }
        }))
        .route("/api/peers", get(move || async move {
            let connected_count = web_connected.load(std::sync::atomic::Ordering::Relaxed);
            let active: Vec<String> = web_active.lock().iter().cloned().collect();
            let guard = web_known.lock();
            let known = guard.len();
            let all_known: Vec<String> = guard.iter().cloned().collect();
            drop(guard);
            let active_set: std::collections::HashSet<&str> = active.iter().map(|s| s.as_str()).collect();
            let discovered: Vec<&str> = all_known.iter()
                .filter(|p| !active_set.contains(p.as_str()))
                .map(|s| s.as_str())
                .collect();
            let info = web_peer_info.lock();
            let peer_details: Vec<serde_json::Value> = active.iter().map(|addr| {
                let version = info.get(addr).cloned().unwrap_or_default();
                serde_json::json!({"addr": addr, "version": version})
            }).collect();
            drop(info);
            axum::Json(serde_json::json!({
                "connected": connected_count,
                "known": known,
                "max": max_peers,
                "handshakes": PEER_HANDSHAKES.load(std::sync::atomic::Ordering::Relaxed),
                "pings_answered": PEER_PONGS.load(std::sync::atomic::Ordering::Relaxed),
                "pong": peer_pong_on(),
                "node_key": node_identity().map(|id| id.public_key_hex()),
                "private": peer_private_on(),
                "validations_to_peers": validations_to_peers_on(),
                "own_frames_to_peers": OWN_TO_PEERS.load(std::sync::atomic::Ordering::Relaxed),
                "peers": active,
                "peer_details": peer_details,
                "discovered": discovered,
            }))
        }))
        .route("/api/state-hash", get({
            let hash_status = state_hash_computer.clone();
            let sync_status = bulk_syncer.clone();
            let hash_le = live_engine.clone();
            let inc_status = incremental_syncer.clone();
            move || {
                let hash_status = hash_status.clone();
                let sync_status = sync_status.clone();
                let hash_le = hash_le.clone();
                let inc_status = inc_status.clone();
                async move {
                    let mut status = serde_json::to_value(&hash_status.status.lock().clone()).unwrap_or_default();
                    status["bulk_sync"] = serde_json::to_value(&sync_status.status.lock().clone()).unwrap_or_default();
                    status["incremental_sync"] = serde_json::to_value(&inc_status.stats.lock().clone()).unwrap_or_default();
                    // Use marker file count (accurate) instead of estimate-num-keys (broken)
                    let marker_count: u64 = std::fs::read_to_string(xrpl_node::paths::sync_complete_marker_path())
                        .ok()
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or_else(|| {
                            hash_le.lock().as_ref().map(|e| e.entry_count() as u64).unwrap_or(0)
                        });
                    status["db_entries"] = serde_json::json!(marker_count);
                    status["wallet_count"] = serde_json::json!(
                        hash_status.wallet_count.load(std::sync::atomic::Ordering::Relaxed)
                    );
                    status["wallet_history"] = serde_json::json!(
                        hash_status.wallet_history.lock().clone()
                    );
                    // VALAUDIT Phase 3 (va-03) signing-gate skip counters.
                    status["validations_skipped_not_ready"] = serde_json::json!(
                        hash_status.validations_skipped_not_ready
                            .load(std::sync::atomic::Ordering::Relaxed)
                    );
                    status["validations_skipped_zero_hash"] = serde_json::json!(
                        hash_status.validations_skipped_zero_hash
                            .load(std::sync::atomic::Ordering::Relaxed)
                    );
                    axum::Json(status)
                }
            }
        }))
        .route("/api/history", get({
            let hist = history_store.clone();
            move || {
                let hist = hist.clone();
                async move {
                    // Default: 24h summary. Query params parsed from request if needed later.
                    let h = hist.lock();
                    let s1h = h.summary(3600);
                    let s24h = h.summary(86400);
                    let s7d = h.summary(604800);
                    let s30d = h.summary(2592000);
                    let recent = h.recent(50);
                    let total = h.total_rounds();
                    drop(h);
                    axum::Json(serde_json::json!({
                        "total_recorded": total,
                        "1h": s1h,
                        "24h": s24h,
                        "7d": s7d,
                        "30d": s30d,
                        "recent": recent,
                    }))
                }
            }
        }))
        .route("/api/consensus", get({
            let consensus_web = consensus.clone();
            let monitor_web = consensus_monitor.clone();
            move || {
                let consensus_web = consensus_web.clone();
                let monitor_web = monitor_web.clone();
                async move {
                    let status = consensus_web.lock().status();
                    let mut json = serde_json::to_value(&status).unwrap_or_default();
                    json["monitor"] = monitor_web.lock().snapshot();
                    axum::Json(json)
                }
            }
        }));

    #[cfg(feature = "ffi")]
    let app = app.route("/api/ffi-status", get({
        let ffi_stats_web = ffi_stats.clone();
        move || {
            let ffi_stats_web = ffi_stats_web.clone();
            async move {
                let snapshot = ffi_stats_web.lock().clone();
                axum::Json(serde_json::to_value(&snapshot).unwrap_or_default())
            }
        }
    }));
    #[cfg(not(feature = "ffi"))]
    let app = app.route("/api/ffi-status", get(|| async {
        axum::Json(serde_json::json!({
            "enabled": false,
            "note": "Build with --features ffi to enable libxrpl integration"
        }))
    }));

    // Which endpoints ws-sync and its RPC use, and the relay slots (for the ops copilot).
    let app = app.route("/api/connections", get({
        let relays = relay_status.clone();
        move || {
            let relays = relays.clone();
            async move {
                let now = std::time::Instant::now();
                let mut json = xrpl_node::ws_sync::client().status_json();
                json["relays"] = relay::RELAY_HUBS.iter().zip(relays.iter())
                    .map(|(hubs, status)| status.lock().to_json(hubs, now))
                    .collect();
                axum::Json(json)
            }
        }
    }));
    // This validator's amendment votes, and the pending amendments its engine implements.
    let app = app.route("/api/amendments", get(|| async { axum::Json(xrpl_node::validation::amendments_json()) }));

    // SECURITY(10.3): All /api/* endpoints are read-only (sync-status, engine, peers,
    // state-hash, history, consensus). There is no submit/transaction endpoint.
    // If a submit endpoint is ever added, it MUST require authentication (API key or mTLS).
    // Binding to 0.0.0.0 is acceptable for read-only status since Caddy fronts this
    // on the public side with its own access controls.
    let port = std::env::var("FFI_PORT").ok().and_then(|p| p.parse::<u16>().ok()).unwrap_or(3777);
    let addr = format!("0.0.0.0:{port}");
    eprintln!("[web] Listening on http://{addr}");
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap_or_else(|e| panic!("failed to bind {addr}: {e}"));
    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("[web] Server error: {e}");
    }
}

fn spawn_peer_connection(
    peer: String,
    tx: broadcast::Sender<MessageEvent>,
    known_peers: Arc<Mutex<HashSet<String>>>,
    connected_count: Arc<std::sync::atomic::AtomicUsize>,
    max_peers: usize,
    seen_msgs: Arc<xrpl_node::peer::seen::SeenMessages>,
    active_peers: Arc<Mutex<HashSet<String>>>,
    outbound_rx: broadcast::Sender<Vec<u8>>,
    manifest: Arc<Vec<u8>>,
    rocks_db: Arc<Mutex<Option<xrpl_node::engine::LiveEngine>>>,
    proposal_tx: broadcast::Sender<PeerProposal>,
) {
    tokio::spawn(async move {
        // Back off a peer that keeps failing (503 slot-full, handshake
        // timeouts, refused): 10 s doubling to 10 min, reset by a session
        // that actually ran. Before this every peer task retried every 10 s
        // forever — 1391 "Connecting" lines per 14 ledgers on 2026-09-01.
        let mut consecutive_failures: u32 = 0;
        loop {
            let current = connected_count.load(std::sync::atomic::Ordering::Relaxed);
            if current >= max_peers {
                return;
            }
            connected_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            active_peers.lock().insert(peer.clone());
            if consecutive_failures == 0 {
                eprintln!("[peer] Connecting to {peer}...");
            }
            match run_peer_connection(&peer, &tx, &known_peers, &connected_count, max_peers, &seen_msgs, &active_peers, &outbound_rx, &manifest, &rocks_db, &proposal_tx).await {
                Ok(()) => {
                    eprintln!("[peer] {peer} disconnected");
                    consecutive_failures = 0;
                }
                Err(e) => {
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    if consecutive_failures <= 2 || consecutive_failures.is_power_of_two() {
                        eprintln!("[peer] {peer}: {e} (failure #{consecutive_failures})");
                    }
                }
            }
            xrpl_node::peer_fetch::unregister(&peer);
            active_peers.lock().remove(&peer);
            connected_count.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            // 10 s, 20, 40, 80, 160, 320, then 600 s (capped).
            let backoff = Duration::from_secs(10u64 << consecutive_failures.min(6));
            tokio::time::sleep(backoff.min(Duration::from_secs(600))).await;
        }
    });
}

/// Independence 7.1 (XRPL_PEER_PONG=1): answer each regular peer's keep-alive pings, as the relay sessions already
/// do (`peer::relay`). rippled drops a peer that has not answered its previous ping by its next 60-second tick
/// (`PeerImp::onTimer`), so without pongs every peer session ends after about two minutes and is dialled again:
/// about 25,000 handshakes in the first 10 hours of cycle 176, for some 80 peers.
fn peer_pong_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("XRPL_PEER_PONG").as_deref() == Ok("1"))
}

/// Independence 7.2 (XRPL_NODE_IDENTITY=1): one node key for every regular peer session, kept on disk apart from the
/// validator's keys (`paths::node_seed_path`, rippled's `node_seed`). Without it each connection makes a fresh key,
/// so every server meets a stranger each time m3060 dials it. `None` = today's key per connection; so is a seed
/// that can't be used (this key signs only session handshakes, so failing open is safe).
fn node_identity() -> Option<&'static NodeIdentity> {
    static ID: std::sync::OnceLock<Option<NodeIdentity>> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        if std::env::var("XRPL_NODE_IDENTITY").as_deref() != Ok("1") {
            return None;
        }
        let path = xrpl_node::paths::node_seed_path();
        if path == xrpl_node::paths::seed_path() {
            eprintln!("[peer] node seed path is the validator's seed ({path}): refused, a fresh key per connection");
            return None;
        }
        match xrpl_node::paths::load_or_create_seed(&path).map_err(|e| e.to_string()).and_then(|(seed, created)| {
            NodeIdentity::from_seed(&seed).map(|id| (id, created)).map_err(|e| e.to_string())
        }) {
            Ok((id, created)) => {
                let new = if created { "NEW, " } else { "" };
                eprintln!("[peer] one node key for every session (XRPL_NODE_IDENTITY=1): {} ({new}{path})", id.public_key_hex());
                Some(id)
            }
            Err(e) => {
                eprintln!("[peer] node seed {path}: {e}: a fresh key per connection");
                None
            }
        }
    })
    .as_ref()
}

/// Independence 7.3 (XRPL_PEER_PRIVATE=1): no placeholder listener on 51235. It accepted a connection and held it
/// 5 minutes with no TLS and no handshake, and the router sends 51235 to .39 anyway (0 inbound connections in 10 h
/// of cycle 176). A validator runs private, dialling out to its hubs (rippled's `peer_private`).
fn peer_private_on() -> bool {
    std::env::var("XRPL_PEER_PRIVATE").as_deref() == Ok("1")
}

/// Cycle 182: our validations and manifest go to every regular peer as well as the hubs, so they reach the network
/// while every hub session is down (8 hub drops an hour in cycle 181, several at once). XRPL_VALIDATIONS_TO_PEERS=0
/// keeps them on the hubs alone, as 7.3's private design had it. (7.4's transaction relay is gone: every hub hears
/// those transactions first-hand, and on our validations' queue they pushed our validations out of it.)
fn validations_to_peers_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("XRPL_VALIDATIONS_TO_PEERS").as_deref() != Ok("0"))
}

/// Our own frames written to regular peers since the start (/api/peers).
static OWN_TO_PEERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A task that stops when its owner is dropped: a peer session's forwarder ends with the session.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Cycle 183: sign a ledger only once the trusted validators reach quorum on its hash (own_validated's tally), not
/// on the first hash a peer announces as accepted. On mainnet #107746977 and #107747014 (18 Oct) the first peer to
/// announce had built another ledger; we signed its hash, and data.xrpl.org scored both missed. Needs
/// XRPL_OWN_VALIDATED=1; XRPL_SIGN_ON_QUORUM=0 goes back to the first peer's hash.
fn sign_on_quorum() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("XRPL_SIGN_ON_QUORUM").as_deref() != Ok("0") && xrpl_node::own_validated::enabled())
}

/// Cycle 184: when the trusted validations reaching us fall short of quorum on a ledger, sign the hash .39 called
/// validated if our own hash of the ledger (own_hash, every part ours) is that hash. On mainnet #107783807-814
/// (20 Oct) only 26 or 27 of quorum 28 reached us, so cycle 183 signed none of the eight, though .39 validated each.
/// Needs the quorum gate and XRPL_OWN_HASH=1; XRPL_SIGN_ON_WITNESS=0 signs nothing short of quorum again.
fn sign_on_witness() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("XRPL_SIGN_ON_WITNESS").as_deref() != Ok("0") && sign_on_quorum() && xrpl_node::own_hash::enabled()
    })
}

/// Independence 5a (cycle 185, `XRPL_SIGN_OWN=1`): sign a ledger only with our own hash of it (own_hash, every part
/// ours), once the trusted validators' quorum names it too, or, short of quorum, .39 validated it. A ledger whose
/// hash we cannot make, or make differently, is not signed. After [`OWN_BREAK`] with nothing of our own signed, a
/// breaker signs the quorum's hash for those until ours signs again. Needs the quorum gate and XRPL_OWN_HASH=1.
fn sign_own() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("XRPL_SIGN_OWN").as_deref() == Ok("1") && sign_on_quorum() && xrpl_node::own_hash::enabled())
}

/// 5a's breaker: this long with nothing of our own signed (a restart's warm-up, about four minutes, stays under it).
const OWN_BREAK: std::time::Duration = std::time::Duration::from_secs(900);

/// `XRPL_OWN_BREAK`: the breaker's wait in seconds (default [`OWN_BREAK`]), or `off` — never sign the quorum's hash
/// for want of our own. The 30-day count wants it off: a ledger left unsigned costs only coverage (a day may miss 2%),
/// a borrowed signature costs the whole day.
fn own_break() -> Option<std::time::Duration> {
    static B: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *B.get_or_init(|| match std::env::var("XRPL_OWN_BREAK").ok().map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if v == "off" || v == "0" => None,
        Some(v) => Some(v.parse().map(std::time::Duration::from_secs).unwrap_or(OWN_BREAK)),
        None => Some(OWN_BREAK),
    })
}
static SIGN_BREAKER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Since the start (/api/engine "signing"): ledgers signed; of those, signed with our own hash of the ledger checked
/// (5a, or the witness), without it, and on .39's word and our own hash; ledgers the first peer announced with another
/// hash than the one signed; ledgers passed over with nothing to sign them on: short of quorum here, or (since cycle
/// 189, counted apart) named by the quorum but with no hash of our own to sign (#107886399-620, 25 Oct: .39's xrpld
/// was down, so ws-sync landed nothing for the 15 minutes before the breaker, though 30 of quorum 28 named each).
static SIGNED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SIGN_OWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SIGN_BORROWED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SIGN_WITNESSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SIGN_FIRST_PEER_DIFFERED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SIGN_NO_QUORUM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SIGN_NO_OWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Regular peer sessions opened since the start, and the pings they answered (/api/peers).
static PEER_HANDSHAKES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PEER_PONGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

async fn run_peer_connection(
    peer_addr: &str,
    tx: &broadcast::Sender<MessageEvent>,
    known_peers: &Arc<Mutex<HashSet<String>>>,
    connected_count: &Arc<std::sync::atomic::AtomicUsize>,
    max_peers: usize,
    seen_msgs: &Arc<xrpl_node::peer::seen::SeenMessages>,
    active_peers: &Arc<Mutex<HashSet<String>>>,
    outbound: &broadcast::Sender<Vec<u8>>,
    manifest: &Arc<Vec<u8>>,
    rocks_db: &Arc<Mutex<Option<xrpl_node::engine::LiveEngine>>>,
    proposal_tx: &broadcast::Sender<PeerProposal>,
) -> Result<(), String> {
    // Independence 7.2: the one node key, or (switch off) a fresh one for this connection.
    let fresh;
    let identity: &NodeIdentity = match node_identity() {
        Some(id) => id,
        None => {
            fresh = NodeIdentity::generate().map_err(|e| format!("identity: {e}"))?;
            &fresh
        }
    };

    let mut hs = timeout(
        Duration::from_secs(15),
        handshake::outbound_handshake(peer_addr, identity, handshake::NETWORK_ID_MAINNET),
    )
    .await
    .map_err(|_| "handshake timeout".to_string())?
    .map_err(|e| format!("handshake: {e}"))?;

    eprintln!("[peer] Handshake with {peer_addr} successful!");
    PEER_HANDSHAKES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let _ = tx.send(MessageEvent {
        seq: 0,
        time: 0.0,
        msg_type: "CONNECTED".into(),
        detail: format!("Handshake with {peer_addr}"),
        ledger_seq: None,
        ledger_hash: None,
        peers: None,
        validator: None,
        tx_info: None,
    });

    // Split stream for read + write (needed to respond to GetLedger/GetObjects)
    let (mut reader, writer) = tokio::io::split(hs.stream);
    let writer = Arc::new(tokio::sync::Mutex::new(writer));
    // Cycle 182: our validations and manifest go to this peer too, from their own task like the pongs (a slow peer
    // holds only its own writer); it stops when this session ends.
    let _own_frames = validations_to_peers_on().then(|| {
        AbortOnDrop(tokio::spawn(relay::forward_own(outbound.subscribe(), writer.clone(), &OWN_TO_PEERS)))
    });
    // Independence 4.1: this peer can be asked for ledgers (XRPL_PEER_FETCH=1); the driver's frames go out here.
    if let Some(mut frames) = xrpl_node::peer_fetch::register(peer_addr) {
        let w = writer.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Some(f) = frames.recv().await {
                if w.lock().await.write_all(&f).await.is_err() {
                    break;
                }
            }
        });
    }

    let mut codec = MessageCodec;
    let mut buf = BytesMut::with_capacity(65536);
    buf.extend_from_slice(&hs.remaining_bytes);

    let mut msg_seq: u64 = 0;
    let start = Instant::now();

    loop {
        // Decode from buffer
        loop {
            match codec.decode(&mut buf) {
                Ok(Some(msg)) => {
                    msg_seq += 1;
                    let elapsed = start.elapsed().as_secs_f64();

                    // Independence 4.1: a reply to our ledger fetch, before the duplicate filter below (two
                    // peers' replies for one ledger are byte-identical).
                    if let PeerMessage::LedgerData(ref d) = msg {
                        xrpl_node::peer_fetch::on_ledger_data(peer_addr, d);
                    }

                    // Independence 7.1: the peer's keep-alive ping is answered at once (two pings can be
                    // byte-identical, so before the duplicate filter too). Written from its own task, as the
                    // GetLedger replies are: one of those can hold the writer through a long write to a slow
                    // peer, and this read loop must not wait for it. A failed write shows up as the read ending.
                    if peer_pong_on() {
                        if let Some(pong) = xrpl_node::peer::codec::pong_frame_for(&msg) {
                            let w = writer.clone();
                            tokio::spawn(async move {
                                use tokio::io::AsyncWriteExt;
                                if w.lock().await.write_all(&pong).await.is_ok() {
                                    PEER_PONGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                            });
                        }
                    }

                    // Auto-discover peers from Endpoints messages
                    if let PeerMessage::Endpoints(ref ep) = msg {
                        let current = connected_count.load(std::sync::atomic::Ordering::Relaxed);
                        if current < max_peers {
                            for peer_ep in &ep.endpoints_v2 {
                                if peer_ep.hops <= 3 {
                                    let addr = peer_ep.endpoint.clone();
                                    // Skip invalid/local addresses
                                    if addr.starts_with("[::") || addr.starts_with("0.") || addr.starts_with("127.") || addr.starts_with("10.") || addr.starts_with("192.168.") || addr.starts_with("172.") || addr.starts_with("169.") || addr.starts_with("100.64") {
                                        continue;
                                    }
                                    let mut known = known_peers.lock();
                                    if !known.contains(&addr) {
                                        known.insert(addr.clone());
                                        drop(known);
                                        eprintln!("[discovery] Found new peer: {addr}");
                                        spawn_peer_connection(
                                            addr,
                                            tx.clone(),
                                            known_peers.clone(),
                                            connected_count.clone(),
                                            max_peers,
                                            seen_msgs.clone(),
                                            active_peers.clone(),
                                            outbound.clone(),
                                            manifest.clone(),
                                            rocks_db.clone(),
                                            proposal_tx.clone(),
                                        );
                                    }
                                }
                            }
                        }
                    }

                    // Dedup: hash the raw message bytes to skip duplicates from multiple peers. A validation or proposal
                    // that could not be checked is handed back below (`parse_again`), so its next copy is checked.
                    let msg_hash = xrpl_node::peer::seen::SeenMessages::key(&msg);
                    if !seen_msgs.first_copy(msg_hash) {
                        continue; // duplicate from another peer, skip
                    }

                    // Peers' transactions are not relayed (cycle 182): every hub hears them first-hand, and on our
                    // validations' queue a big ledger's worth pushed our validations out of it.

                    // --- Serve ledger data: respond to GetLedger / GetObjects ---
                    if let PeerMessage::GetLedger(ref req) = msg {
                        // Respond with objects from RocksDB if we have them
                        let writer_c = writer.clone();
                        let db_c = rocks_db.clone();
                        let itype = req.itype;
                        let node_ids = req.node_i_ds.clone();
                        let ledger_hash_req = req.ledger_hash.clone();
                        let ledger_seq_req = req.ledger_seq;
                        let cookie = req.request_cookie;
                        tokio::spawn(async move {
                            serve_get_ledger(
                                &writer_c, &db_c, itype, &node_ids,
                                ledger_hash_req.as_deref(), ledger_seq_req, cookie,
                            ).await;
                        });
                    }

                    if let PeerMessage::GetObjects(ref req) = msg {
                        if req.query {
                            let writer_c = writer.clone();
                            let db_c = rocks_db.clone();
                            let objects = req.objects.clone();
                            let obj_type = req.r#type;
                            let ledger_hash_req = req.ledger_hash.clone();
                            tokio::spawn(async move {
                                serve_get_objects(
                                    &writer_c, &db_c, obj_type, &objects,
                                    ledger_hash_req.as_deref(),
                                ).await;
                            });
                        }
                    }

                    // Publish peer proposals to consensus engine channel. S1 (SECURITY 7.4):
                    // verify the ECDSA signature over rippled's proposal signing hash first —
                    // observe-mode counts every outcome; XRPL_SIG_ENFORCE=1 drops failures.
                    if let PeerMessage::ProposeSet(p) = &msg {
                        if !p.node_pub_key.is_empty() {
                            use xrpl_node::consensus::sig_verify::{self, SigOutcome};
                            let outcome = sig_verify::verify_proposal(
                                &p.node_pub_key,
                                &p.signature,
                                p.propose_seq,
                                p.close_time,
                                &p.previousledger,
                                &p.current_tx_hash,
                            );
                            // Catch-up 3: xrpld checks a proposal's key before its suppression, so a proposal it could
                            // not check (a validator reference with no manifest yet, a key its amendment does not allow
                            // yet) is not remembered and a copy from another peer is checked again.
                            seen_msgs.after_proposal(msg_hash, outcome);
                            if outcome == SigOutcome::Invalid {
                                let (_, fails, _) = sig_verify::PROPOSAL_SIG.snapshot();
                                if fails <= 3 || fails.is_multiple_of(500) {
                                    eprintln!(
                                        "[sig-verify] proposal signature FAILED (fail #{fails}, enforce={}) key={}…",
                                        sig_verify::enforce(),
                                        hex::encode(&p.node_pub_key[..p.node_pub_key.len().min(6)])
                                    );
                                }
                            }
                            // Feature pq: a 33-byte validator reference names an ML-DSA-44 signing key; the
                            // recorder and the consensus monitor key the proposal by that key, as xrpld does from the
                            // moment it resolves it (PeerImp.cpp:1943-1956). One we cannot resolve keeps its bytes.
                            let signer: Vec<u8> = sig_verify::signing_key_of(&p.node_pub_key)
                                .map_or_else(|| p.node_pub_key.clone(), |k| k.into_owned());
                            if outcome == SigOutcome::Valid {
                                xrpl_node::consensus_record::record_proposal(
                                    &signer,
                                    &p.previousledger,
                                    p.propose_seq,
                                    p.close_time,
                                    &p.current_tx_hash,
                                );
                            }
                            if outcome != SigOutcome::Invalid || !sig_verify::enforce() {
                                let _ = proposal_tx.send(PeerProposal {
                                    validator_key: signer,
                                    propose_seq: p.propose_seq,
                                    current_tx_hash: p.current_tx_hash.clone(),
                                    close_time: p.close_time,
                                    previous_ledger: p.previousledger.clone(),
                                });
                            } else {
                                sig_verify::PROPOSALS_DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }

                    // Feature pq (catch-up 2's item 5): a peer's manifests, kept as xrpld keeps them
                    // (OverlayImpl::onManifests); nothing is relayed. XRPL_MANIFEST_GOSSIP=0 stands for [manifest_gossip] 0.
                    #[cfg(feature = "pq")]
                    if let PeerMessage::Manifests(m) = &msg {
                        let list: Vec<Vec<u8>> = m.list.iter().map(|x| x.stobject.clone()).collect();
                        let r = xrpl_node::manifests::on_gossip(&list);
                        if r.accepted > 0 {
                            eprintln!("[pq] manifests from a peer: {} of {} accepted {:?}", r.accepted, r.received, r.results);
                        }
                    }

                    // S2 (SECURITY 7.3): verify incoming validation signatures. Observe-mode
                    // counters only for now — nothing downstream consumes validations for
                    // decisions yet; when the ValidationCollector / lockstep M2 starts gating on
                    // them, the XRPL_SIG_ENFORCE drop moves to that consumer.
                    if let PeerMessage::Validation(v) = &msg {
                        use xrpl_node::consensus::sig_verify::{self, SigOutcome};
                        // Catch-up 3 (xrplf/quantum @ab28517, a5c67f8): a validation whose validator reference named no
                        // key is handed back to the duplicate filter, so a copy is parsed again, as xrpld's UNRESOLVED
                        // flag does: its manifest may have come since. Until now it stayed in the seen set for up to
                        // 30 s and was never counted.
                        let outcome = seen_msgs.check_validation(msg_hash, &v.validation).outcome;
                        if outcome == SigOutcome::Invalid {
                            // Who sent it decides whether it matters: a trusted validator's failing is worth a
                            // look (always logged, and counted apart); anyone else's is ignored as before.
                            use xrpl_node::own_validated::Signer;
                            let (_, fails, _) = sig_verify::VALIDATION_SIG.snapshot();
                            let f = sig_verify::describe_validation_failure(&v.validation);
                            let signer = f.signing_key.as_deref().map(xrpl_node::own_validated::signer);
                            let trusted = matches!(signer, Some(Signer::Trusted(_)));
                            if trusted {
                                sig_verify::VALIDATION_FAIL_TRUSTED
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            if trusted || fails <= 2000 || fails.is_multiple_of(500) {
                                let who = match &signer {
                                    Some(Signer::Trusted(m)) => format!("TRUSTED validator {}", hex::encode_upper(m)),
                                    Some(Signer::NotListed) => "not on the trusted list".to_string(),
                                    Some(Signer::ListNotLoaded) => "trusted list not loaded yet".to_string(),
                                    None => "no signing key in it".to_string(),
                                };
                                let key = f.signing_key.as_deref().map_or_else(|| "-".to_string(), hex::encode_upper);
                                let seq = f.ledger_seq.map_or_else(|| "-".to_string(), |s| format!("#{s}"));
                                eprintln!(
                                    "[sig-verify] validation signature FAILED (fail #{fails}, {}B blob) · {who} · key {key} · ledger {seq} · {} · via peer {peer_addr}",
                                    v.validation.len(),
                                    f.reason
                                );
                            }
                        }
                        if outcome == SigOutcome::Valid {
                            xrpl_node::consensus_record::record_validation(&v.validation);
                            // Independence 4.5: our own tally of trusted validations, ledger by ledger.
                            xrpl_node::own_validated::on_validation(&v.validation);
                            // Feature pq (catch-up 3): a valid validation from a validator no list names refreshes its
                            // manifest's untrusted tier, as xrpld's `noteKeyUse` (RCLValidations.cpp:212-226). The engine
                            // relays nothing; a promotion or a released update is only logged.
                            #[cfg(feature = "pq")]
                            if let Some(key) = sig_verify::split_validation_blob(&v.validation)
                                .and_then(|s| sig_verify::signing_key_of(&s.signing_pub_key).map(|k| k.into_owned()))
                            {
                                if let Some(m) = xrpl_node::manifests::on_valid_validation(&key) {
                                    eprintln!("[pq] untrusted manifest made live or its update released ({} bytes; xrpld would relay it)", m.len());
                                }
                            }
                        }
                    }

                    let (msg_type, detail, ledger_seq, ledger_hash, peers, validator, tx_info) = format_message(&msg);

                    let event = MessageEvent {
                        seq: msg_seq,
                        time: elapsed,
                        msg_type,
                        detail,
                        ledger_seq,
                        ledger_hash,
                        peers,
                        validator,
                        tx_info,
                    };

                    let _ = tx.send(event);
                    continue;
                }
                Ok(None) => break,
                Err(e) => {
                    eprintln!("[peer] Codec error: {e}");
                    return Err(format!("codec: {e}"));
                }
            }
        }

        // Read more from stream
        let mut chunk = vec![0u8; 32768];
        match timeout(Duration::from_secs(30), reader.read(&mut chunk)).await {
            Ok(Ok(0)) => return Ok(()),
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
            Ok(Err(e)) => return Err(format!("read: {e}")),
            Err(_) => continue,
        }
    }
}

/// Write a framed peer protocol message to a stream.
async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &tokio::sync::Mutex<W>,
    type_code: u16,
    payload: &[u8],
) {
    use tokio::io::AsyncWriteExt;
    let len = payload.len() as u32;
    let mut frame = Vec::with_capacity(6 + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&type_code.to_be_bytes());
    frame.extend_from_slice(payload);
    let mut w = writer.lock().await;
    let _ = w.write_all(&frame).await;
}

/// Serve a TMGetLedger request — look up SHAMap nodes from RocksDB.
async fn serve_get_ledger<W: tokio::io::AsyncWrite + Unpin + Send>(
    writer: &tokio::sync::Mutex<W>,
    rocks_db: &Arc<Mutex<Option<xrpl_node::engine::LiveEngine>>>,
    itype: i32,
    node_ids: &[Vec<u8>],
    ledger_hash: Option<&[u8]>,
    ledger_seq: Option<u32>,
    cookie: Option<u64>,
) {
    use prost::Message;

    // Only serve account state nodes (liAS_NODE = 2) and tx nodes (1)
    if itype != 2 && itype != 1 {
        return;
    }

    // Look up nodes under the lock, then drop it before awaiting
    let (nodes, hash_vec, seq_val) = {
        let engine_guard = rocks_db.lock();
        let engine = match engine_guard.as_ref() {
            Some(e) => e,
            None => return,
        };

        let mut nodes = Vec::new();
        for node_id in node_ids {
            if node_id.len() != 32 { continue; }
            if let Some(data) = engine.get(node_id) {
                nodes.push(xrpl_node::peer::protocol::TmLedgerNode {
                    nodedata: data,
                    nodeid: Some(node_id.clone()),
                });
            }
        }
        (nodes, ledger_hash.map(|h| h.to_vec()).unwrap_or_default(), ledger_seq.unwrap_or(0))
    }; // engine_guard dropped here

    if nodes.is_empty() {
        return;
    }

    let resp = xrpl_node::peer::protocol::TmLedgerData {
        ledger_hash: hash_vec,
        ledger_seq: seq_val,
        r#type: itype,
        nodes,
        request_cookie: cookie.map(|c| c as u32),
        error: None,
    };

    let payload = resp.encode_to_vec();
    write_frame(writer, 32, &payload).await; // mtLEDGER_DATA = 32
}

/// Serve a TMGetObjectByHash request — look up objects from RocksDB.
async fn serve_get_objects<W: tokio::io::AsyncWrite + Unpin + Send>(
    writer: &tokio::sync::Mutex<W>,
    rocks_db: &Arc<Mutex<Option<xrpl_node::engine::LiveEngine>>>,
    obj_type: i32,
    objects: &[xrpl_node::peer::protocol::TmIndexedObject],
    ledger_hash: Option<&[u8]>,
) {
    use prost::Message;

    // Look up objects under the lock, then drop it before awaiting
    let (found, hash_vec) = {
        let engine_guard = rocks_db.lock();
        let engine = match engine_guard.as_ref() {
            Some(e) => e,
            None => return,
        };

        // As rippled 3.5.0 answers (PeerImp.cpp:3683-3739): looked up by hash; each object found carries its
        // hash, its data and the query's ledgerSeq. TMIndexedObject's nodeID/index and the request's seq/fat are
        // gone from 3.5.0's xrpl.proto (reserved), so nothing else is copied back.
        let mut found = Vec::new();
        for obj in objects {
            if let Some(k) = obj.hash.as_deref() {
                if k.len() == 32 {
                    if let Some(data) = engine.get(k) {
                        found.push(xrpl_node::peer::protocol::TmIndexedObject {
                            hash: obj.hash.clone(),
                            data: Some(data),
                            ledger_seq: obj.ledger_seq,
                        });
                    }
                }
            }
        }
        (found, ledger_hash.map(|h| h.to_vec()))
    }; // engine_guard dropped here

    if found.is_empty() {
        return;
    }

    let resp = xrpl_node::peer::protocol::TmGetObjectByHash {
        r#type: obj_type,
        query: false, // This is a reply
        ledger_hash: hash_vec,
        objects: found,
    };

    let payload = resp.encode_to_vec();
    write_frame(writer, 42, &payload).await; // mtGET_OBJECTS = 42
}

/// Returns (msg_type, detail, ledger_seq, ledger_hash, peers, validator_key, tx_info)
#[allow(clippy::type_complexity)]
fn format_message(msg: &PeerMessage) -> (String, String, Option<u32>, Option<String>, Option<Vec<PeerEntry>>, Option<String>, Option<TxInfo>) {
    match msg {
        PeerMessage::StatusChange(sc) => {
            let status = sc.new_status.map(|s| match s {
                1 => "CONNECTING",
                2 => "CONNECTED",
                3 => "MONITORING",
                4 => "VALIDATING",
                5 => "SHUTTING",
                _ => "?",
            }).unwrap_or("?");
            let event = sc.new_event.map(|e| match e {
                1 => "CLOSING",
                2 => "ACCEPTED",
                3 => "SWITCHED",
                4 => "LOST_SYNC",
                _ => "?",
            }).unwrap_or("?");
            let hash = sc.ledger_hash.as_ref().map(|h| hex::encode(h));
            (
                "StatusChange".into(),
                format!("status={status} event={event}"),
                sc.ledger_seq,
                hash,
                None,
                None,
                None,
            )
        }
        PeerMessage::Validation(v) => {
            // Extract validator key from serialized validation blob.
            // The blob is an XRPL serialized object. The SigningPubKey field
            // (field code 0x73) is typically at a known offset. We scan for
            // the 33-byte key prefix (0x02/0x03 for secp256k1, 0xED for ed25519).
            let vkey = extract_key_from_validation(&v.validation);
            let detail = format!("{}B", v.validation.len());
            ("Validation".into(), detail, None, None, None, vkey, None)
        }
        PeerMessage::Manifests(m) => {
            // Dump first manifest for debugging
            if !m.list.is_empty() {
                static DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                if !DUMPED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    let raw = &m.list[0].stobject;
                    eprintln!("[manifest-debug] Real manifest: {} bytes: {}", raw.len(), hex::encode(raw));
                    // Parse fields
                    let mut i = 0;
                    while i < raw.len() {
                        let b = raw[i];
                        let (tc, fc) = if b & 0xF0 != 0 && b & 0x0F != 0 {
                            (b >> 4, b & 0x0F)
                        } else if b & 0xF0 == 0 {
                            i += 1; if i >= raw.len() { break; }
                            (raw[i], b & 0x0F)
                        } else {
                            i += 1; if i >= raw.len() { break; }
                            (b >> 4, raw[i])
                        };
                        eprintln!("[manifest-debug]   offset={i} byte=0x{b:02X} type={tc} field={fc}");
                        i += 1;
                    }
                }
            }
            ("Manifests".into(), format!("{} manifests", m.list.len()), None, None, None, None, None)
        }
        PeerMessage::ValidatorListCollection(_) => {
            ("ValidatorList".into(), "UNL bootstrap".into(), None, None, None, None, None)
        }
        PeerMessage::Transaction(t) => {
            use xrpl_node::mempool::{validate_transaction, ValidationResult};

            let (result, tx_hash, fields) = validate_transaction(&t.raw_transaction);
            let sig_ok = matches!(result, ValidationResult::Valid);

            let tx_info = fields.map(|f| {
                // Try to get TransactionType from decoded blob, with the numbering the mempool read it with
                let tx_type = xrpl_node::numbering::decode(&xrpl_node::numbering::active(), &t.raw_transaction)
                    .ok()
                    .and_then(|v| v.get("TransactionType").and_then(|t| t.as_str()).map(String::from))
                    .unwrap_or_else(|| "?".into());

                TxInfo {
                    account: f.account.clone(),
                    fee: f.fee,
                    sequence: f.sequence,
                    hash: hex::encode(&tx_hash.0[..8]),
                    sig_verified: sig_ok,
                    tx_type,
                    raw_tx: t.raw_transaction.clone(),
                }
            });

            let detail = if let Some(ref info) = tx_info {
                #[allow(unused_mut)]
                let mut sig_icon = if info.sig_verified { "OK" } else { "FAIL" };
                // Held: not judged for good (a key reference, an account, funds or a fee the state does not cover
                // yet), not a failed signature.
                if matches!(result, ValidationResult::Held(_)) {
                    sig_icon = "HELD";
                }
                format!("{} from {} fee={} sig={sig_icon}", info.tx_type, &info.account[..8], info.fee)
            } else {
                format!("{}B undecoded", t.raw_transaction.len())
            };

            ("Transaction".into(), detail, None, None, None, None, tx_info)
        }
        PeerMessage::ProposeSet(p) => {
            let hash = hex::encode(&p.current_tx_hash[..std::cmp::min(8, p.current_tx_hash.len())]);
            let vkey = if !p.node_pub_key.is_empty() {
                Some(hex::encode(&p.node_pub_key))
            } else {
                None
            };
            ("Proposal".into(), format!("seq={} hash={hash}...", p.propose_seq), None, None, None, vkey, None)
        }
        PeerMessage::HaveTransactionSet(h) => {
            let hash = hex::encode(&h.hash[..std::cmp::min(8, h.hash.len())]);
            ("HaveTxSet".into(), format!("hash={hash}..."), None, None, None, None, None)
        }
        PeerMessage::Endpoints(e) => {
            let peers: Vec<PeerEntry> = e.endpoints_v2.iter()
                .map(|ep| PeerEntry {
                    endpoint: ep.endpoint.clone(),
                    hops: ep.hops,
                })
                .collect();
            let detail = format!("{} peers", peers.len());
            ("Endpoints".into(), detail, None, None, Some(peers), None, None)
        }
        PeerMessage::GetLedger(g) => {
            ("GetLedger".into(), format!("seq={:?}", g.ledger_seq), None, None, None, None, None)
        }
        PeerMessage::LedgerData(d) => {
            ("LedgerData".into(), format!("{} nodes seq={}", d.nodes.len(), d.ledger_seq), None, None, None, None, None)
        }
        PeerMessage::Ping(p) => {
            let kind = if p.r#type == 0 { "ping" } else { "pong" };
            ("Ping".into(), format!("{kind} seq={:?}", p.seq), None, None, None, None, None)
        }
        other => (other.name().into(), String::new(), None, None, None, None, None),
    }
}

/// Try to extract a public key from a serialized XRPL validation object.
/// Scans for the SigningPubKey field: type code 0x73 followed by a
/// length byte (0x21 = 33) and a 33-byte compressed public key.
fn extract_key_from_validation(blob: &[u8]) -> Option<String> {
    // Scan for 0x73 0x21 (SigningPubKey, length 33)
    for i in 0..blob.len().saturating_sub(35) {
        if blob[i] == 0x73 && blob[i + 1] == 0x21 {
            let key_start = i + 2;
            let key_end = key_start + 33;
            if key_end <= blob.len() {
                let first_byte = blob[key_start];
                // Valid compressed key prefix: 0x02, 0x03 (secp256k1) or 0xED (ed25519)
                if first_byte == 0x02 || first_byte == 0x03 || first_byte == 0xED {
                    return Some(hex::encode(&blob[key_start..key_end]));
                }
            }
        }
    }
    None
}

/// Serve a static HTML file from the static dir (disk, not compiled in).
/// Falls back to compiled-in validator.html for "/" if disk file missing.
async fn serve_static(filename: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Try disk paths in order: ./static/, crate static dir
    let paths = [
        std::path::PathBuf::from(format!("static/{filename}")),
        std::path::PathBuf::from(format!("crates/xrpl-node/static/{filename}")),
    ];
    for path in &paths {
        if let Ok(content) = tokio::fs::read_to_string(path).await {
            return axum::response::Html(content).into_response();
        }
    }
    // Fallback: compiled-in validator.html for index
    axum::response::Html("Page not found").into_response()
}

async fn index_page() -> axum::response::Response { serve_static("viewer.html").await }
async fn consensus_page() -> axum::response::Response { serve_static("consensus.html").await }
async fn metrics_page() -> axum::response::Response { serve_static("metrics.html").await }
async fn peers_page() -> axum::response::Response { serve_static("peers.html").await }
async fn state_page() -> axum::response::Response { serve_static("state.html").await }
async fn validator_page() -> axum::response::Response { serve_static("validator.html").await }
async fn incidents_page() -> axum::response::Response { serve_static("incidents.html").await }
async fn historical_page() -> axum::response::Response { serve_static("historical.html").await }
async fn network_page() -> axum::response::Response { serve_static("network.html").await }

/// Catch-all: serve any page from static/ by name (e.g., /network → network.html)
async fn catch_all_page(axum::extract::Path(page): axum::extract::Path<String>) -> axum::response::Response {
    // Sanitize: only allow alphanumeric + hyphens + underscores
    let clean: String = page.chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').collect();
    if clean.is_empty() { return serve_static("validator.html").await; }
    serve_static(&format!("{clean}.html")).await
}

async fn sse_handler(
    tx: broadcast::Sender<MessageEvent>,
) -> Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>> {
    let rx = tx.subscribe();
    let stream = async_stream::stream! {
        let mut rx = rx;
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let data = serde_json::to_string(&event).unwrap_or_default();
                    yield Ok(Event::default().data(data));
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    yield Ok(Event::default().data(
                        format!("{{\"msg_type\":\"LAGGED\",\"detail\":\"skipped {n} messages\",\"seq\":0,\"time\":0}}")
                    ));
                }
                Err(_) => break,
            }
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// VALAUDIT Phase 5 (va-05): closed-ledger header fields needed to independently
/// recompute a ledger_hash. `account_hash` is intentionally excluded — the signing
/// path substitutes OUR independently-computed account_hash.
struct CloseHeader {
    parent_hash: [u8; 32],
    tx_hash: [u8; 32],
    parent_close_time: u32,
    close_time: u32,
    close_resolution: u8,
    close_flags: u8,
    total_drops: u64,
}

/// Fetch a closed ledger's header from local rippled (no transactions) and parse
/// the fields needed to recompute its ledger_hash. Returns `None` on any RPC or
/// parse failure — the caller then refuses to sign (fail-closed).
async fn fetch_close_header(
    client: &reqwest::Client,
    rpc_url: &str,
    seq: u32,
) -> Option<CloseHeader> {
    let resp = client
        .post(rpc_url)
        .json(&serde_json::json!({
            "method": "ledger",
            "params": [{"ledger_index": seq, "transactions": false, "expand": false, "binary": false}]
        }))
        .send()
        .await
        .ok()?;
    let body: serde_json::Value = resp.json().await.ok()?;
    let l = &body["result"]["ledger"];
    let h32 = |v: &serde_json::Value| -> Option<[u8; 32]> {
        let b = hex::decode(v.as_str()?).ok()?;
        if b.len() == 32 {
            let mut a = [0u8; 32];
            a.copy_from_slice(&b);
            Some(a)
        } else {
            None
        }
    };
    Some(CloseHeader {
        parent_hash: h32(&l["parent_hash"])?,
        tx_hash: h32(&l["transaction_hash"])?,
        parent_close_time: l["parent_close_time"].as_u64()? as u32,
        close_time: l["close_time"].as_u64()? as u32,
        close_resolution: l["close_time_resolution"].as_u64()? as u8,
        close_flags: l["close_flags"].as_u64().unwrap_or(0) as u8,
        total_drops: l["total_coins"].as_str()?.parse().ok()?,
    })
}
