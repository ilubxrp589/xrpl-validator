//! Real-time state sync via WebSocket subscription to rippled.
//!
//! Architecture:
//! 1. Subscribe to "ledger" + "transactions" streams
//! 2. Accumulate transaction metadata as txs stream in
//! 3. On ledgerClosed: process the accumulated data, fetch objects, update state
//! 4. For the FIRST ledger after subscribe: use RPC to get full tx metadata
//!    (some txs may have streamed before we subscribed)
//!
//! No gap fill. No historical fetches. Objects hot in rippled's cache.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::connect_async;
use xrpl_core::types::Hash256;
use xrpl_ledger::shamap::hash::{sha512_half_prefixed, HASH_PREFIX_LEAF_NODE};
use crate::rippled_client::RippledClient;

/// Process-wide lockstep shadow match meter (VALAUDIT M1). Records, per ledger,
/// whether our independently-recomputed `ledger_hash` matched the network's;
/// read by the `xrpl_lockstep_shadow_match_ratio` gauge. Lazily initialized so
/// it's available in the non-ffi build too (ratio 1.0 until the first record).
pub fn lockstep_meter() -> &'static crate::lockstep::LockstepMeter {
    static METER: std::sync::OnceLock<crate::lockstep::LockstepMeter> = std::sync::OnceLock::new();
    METER.get_or_init(crate::lockstep::LockstepMeter::new)
}

/// Halt-on-mismatch: how many consecutive ws-sync MISMATCH ledgers we
/// tolerate before SIGTERM-ing the process. The previous behaviour was
/// "log and move on" forever, which produced 263-ledger cascades of
/// state.rocks corruption (incident 2026-05-19). Three is enough to
/// rule out transient causes (one bad RPC fetch, single overlay edge
/// case) without letting the rot propagate.
const MAX_MISMATCH_STREAK: u32 = 3;

/// Cross-call counter for consecutive MISMATCH ledgers. Reset on each
/// MATCH. Exceeding MAX_MISMATCH_STREAK triggers immediate process exit
/// — recovery requires an operator wipe+resync (see feedback_wipe_resync_on_restart).
static MISMATCH_STREAK: AtomicU32 = AtomicU32::new(0);

/// Lag breadcrumb threshold (ledgers). When the watchdog's live_edge
/// poller reports our last_processed is more than this many ledgers
/// behind the network, every ledger in the danger window emits a
/// per-stage timing breadcrumb so we can root-cause what's preceding
/// a 51-ledger spike (the watchdog's hard trigger).
const LAG_BREADCRUMB_THRESHOLD: u32 = 10;

#[cfg(feature = "ffi")]
type FfiVerifierHandle = Arc<crate::ffi_verifier::FfiVerifier>;
#[cfg(not(feature = "ffi"))]
type FfiVerifierHandle = Arc<()>;

/// The RPC/WebSocket client ws-sync uses — one per process, shared so the validator's `/api/connections`
/// can report which endpoints it is on.
pub fn client() -> &'static RippledClient {
    static CLIENT: std::sync::OnceLock<RippledClient> = std::sync::OnceLock::new();
    CLIENT.get_or_init(RippledClient::new)
}

pub async fn start_ws_sync(
    db: Arc<rocksdb::DB>,
    hash_comp: Arc<crate::state_hash::StateHashComputer>,
    last_synced: Arc<AtomicU32>,
    history: Option<Arc<parking_lot::Mutex<crate::history::HistoryStore>>>,
    ffi_verifier: Option<FfiVerifierHandle>,
) {
    let rpc = client().clone();

    // Drift watchdog: independent poller of rippled's validated_ledger.seq.
    // The WebSocket subscription can silently buffer/lag and we wouldn't know
    // about it from inside the read loop. The watchdog measures the network's
    // live edge via HTTP RPC every 5s. The main loop compares last_processed
    // against this atomic and forces a WebSocket reconnect when drift exceeds
    // the threshold — reconnecting flushes any buffered/stale subscription
    // and lets the existing hash-verified gap-fill code catch up cleanly.
    let watchdog_live_edge: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));
    let watchdog_alarms: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));
    // Independence Step 4: with peers as the source (XRPL_LEDGER_SOURCE=peers) nothing here asks .39. The live
    // edge is our own newest quorum ledger, and each ledger comes from peers (peer_ledgers).
    let peers = crate::ledger_source::peers();
    if !peers {
        let live_edge_w = watchdog_live_edge.clone();
        let rpc_w = rpc.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                match rpc_w.call("server_info", serde_json::json!({})).await {
                    Ok(json) => {
                        if let Some(seq) = json["result"]["info"]["validated_ledger"]["seq"].as_u64() {
                            live_edge_w.store(seq as u32, Ordering::Release);
                        }
                    }
                    Err(_) => {
                        // rippled momentarily unreachable; don't alarm, just retry next tick.
                    }
                }
            }
        });
    }

    #[cfg(feature = "ffi")]
    let stage3_cfg = crate::stage3::Stage3Config::from_env();
    // VALAUDIT lockstep M1: env-gated shadow ledger_hash recomputation (no signing impact).
    #[cfg(feature = "ffi")]
    let lockstep_shadow = std::env::var("XRPL_LOCKSTEP_SHADOW").map(|v| v == "1").unwrap_or(false);
    #[cfg(feature = "ffi")]
    eprintln!(
        "[stage3] start_ws_sync reached: Stage3Config.enabled={} XRPL_FFI_STAGE3={:?}",
        stage3_cfg.enabled,
        std::env::var("XRPL_FFI_STAGE3").ok()
    );
    #[cfg(feature = "ffi")]
    if stage3_cfg.enabled {
        eprintln!("[stage3] ENABLED — FFI overlay will source state.rocks bytes (singletons still RPC)");
    }
    // Stage 4 Phase A: optional native-engine shadow (XRPL_NATIVE_SHADOW=1).
    // Only meaningful under Stage 3 — the awaited FFI overlay is what it
    // compares against; without Stage 3 it simply never fires.
    #[cfg(feature = "ffi")]
    // Fast resume: the warm start may have started this shadow's mirror already (XRPL_EARLY_MIRROR).
    let mut native_shadow = crate::native_shadow::take_early().or_else(crate::native_shadow::NativeShadow::maybe_new);
    // Stage 4 Phase B: the native writer (XRPL_NATIVE_WRITER=1, needs the
    // shadow). Our overlay becomes the authoritative source for state.rocks;
    // the FFI leg is a comparison only, so XRPL_FFI_STAGE3 is ignored. A
    // ledger the engine cannot vouch for is written from the network's bytes.
    #[cfg(feature = "ffi")]
    let native_writer = std::env::var("XRPL_NATIVE_WRITER")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    #[cfg(feature = "ffi")]
    let native_writer = match native_shadow.as_mut() {
        Some(shadow) if native_writer => {
            shadow.enable_writer();
            if stage3_cfg.enabled {
                eprintln!("[native-writer] XRPL_FFI_STAGE3 ignored: the native overlay writes state.rocks, the FFI leg compares");
            }
            true
        }
        None if native_writer => {
            eprintln!("[native-writer] WARNING: XRPL_NATIVE_WRITER set without XRPL_NATIVE_SHADOW — writer OFF");
            false
        }
        _ => false,
    };
    #[cfg(feature = "ffi")]
    if native_shadow.is_some() && !stage3_cfg.enabled && !native_writer {
        eprintln!("[native-shadow] WARNING: XRPL_NATIVE_SHADOW set but Stage 3 is OFF — shadow will never run");
    }
    // Independence Step 4: from peers the native writer makes every ledger's bytes (the system objects too), and the
    // keyed peer fetch stands in only for ledgers it cannot vouch for. Without it nothing could land.
    #[cfg(feature = "ffi")]
    if peers && !native_writer {
        eprintln!("[ws-sync] FATAL: XRPL_LEDGER_SOURCE=peers needs the native writer (XRPL_NATIVE_SHADOW=1 and XRPL_NATIVE_WRITER=1)");
        std::process::exit(1);
    }
    #[cfg(not(feature = "ffi"))]
    if peers {
        eprintln!("[ws-sync] FATAL: XRPL_LEDGER_SOURCE=peers needs the ffi build (the native writer)");
        std::process::exit(1);
    }
    // Independence 5.5: our own ledger hash is judged at the writer's commit, so it needs the writer.
    #[cfg(feature = "ffi")]
    if crate::own_hash::enabled() {
        if native_writer {
            eprintln!(
                "[own-hash] ON — our own ledger hash per ledger (records {}, order {:?}, validators {})",
                if crate::native_meta::enabled() { "on" } else { "OFF: transactions borrowed" },
                crate::native_order::mode(),
                if crate::own_validated::enabled() { "on" } else { "off" }
            );
        } else {
            eprintln!("[own-hash] WARNING: XRPL_OWN_HASH set without the native writer — nothing will be judged");
        }
    }
    // Publish stage3 state to FfiStats so /api/engine can expose it for
    // dashboards + watch_engine.py. Only when the ffi verifier is present.
    #[cfg(feature = "ffi")]
    if let Some(ref verifier) = ffi_verifier {
        verifier.shared_stats().lock().stage3_enabled = stage3_cfg.enabled && !native_writer;
    }
    // Phase B (2026-12-04): the one place the libxrpl compare runs beside the ledger loop, across reconnects.
    #[cfg(feature = "ffi")]
    let compare_slot = CompareSlot::<Option<crate::native_shadow::LateOverlay>>::new();

    // Watchdog hysteresis state: tracks the last time the watchdog forced a
    // WebSocket reconnect. Prevents reconnect-spam if rippled momentarily
    // stutters or we're catching up after a real fault. 30s minimum gap.
    let mut last_watchdog_reconnect_ms: u64 = 0;
    // While the WebSocket is on a fallback, the primary is looked at once a minute, and ws-sync goes
    // back to it as soon as it serves the live edge. A fallback stint used to last until the next
    // restart: on 2026-09-25 the reference node's xrpld upgrade left ws-sync on a public WebSocket
    // until a warm restart moved it back.
    let mut last_primary_probe_ms: u64 = 0;

    if peers {
        eprintln!("[ws-sync] peer source: each ledger from peers, by the hash our own quorum names; no .39");
        if !crate::own_validated::enabled() {
            eprintln!("[ws-sync] WARNING: the peer source needs XRPL_OWN_VALIDATED=1 (our own quorum names each ledger) — nothing will be taken");
        }
        if !crate::peer_fetch::start() {
            eprintln!("[ws-sync] WARNING: the peer fetch driver did not start — nothing will be taken");
        }
    }
    type Msgs = std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error>> + Send>>;
    loop {
        // From .39: its WebSocket's ledger stream. From peers: our own quorum, said the same way.
        let (mut sink, mut stream): (Option<_>, Msgs) = if peers {
            let closed = crate::peer_ledgers::trigger().map(ledger_closed);
            (None, Box::pin(closed))
        } else {
            let ws_url = rpc.ws_url();
            eprintln!("[ws-sync] Connecting to {ws_url}...");
            let ws = match connect_async(ws_url).await {
                Ok((ws, _)) => ws,
                Err(e) => {
                    eprintln!("[ws-sync] Connect failed: {e}");
                    let next = rpc.next_ws_endpoint();
                    eprintln!("[ws-sync] Switching to {next}");
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                }
            };
            let (mut sink, stream) = ws.split();

            // Subscribe to ledger stream only — we fetch tx metadata via RPC
            // (streaming txs arrive BEFORE ledgerClosed, causing timing issues)
            let sub = serde_json::json!({"command":"subscribe","streams":["ledger"]});
            if let Err(e) = sink.send(tokio_tungstenite::tungstenite::Message::Text(sub.to_string())).await {
                eprintln!("[ws-sync] Subscribe failed: {e}");
                continue;
            }
            eprintln!("[ws-sync] Connected + subscribed");
            (Some(sink), Box::pin(stream))
        };

        // Flat cache builds from RocksDB on first call — no invalidation needed.

        // Accumulate tx metadata per ledger
        let mut acc_seq: u32 = 0;
        let mut acc_modified: HashSet<String> = HashSet::new();
        let mut acc_deleted: HashSet<String> = HashSet::new();
        let mut acc_tx_count: u32 = 0;
        let mut first_ledger = true;
        let mut processing = false;
        let mut last_processed: u32 = 0;

        while let Some(msg) = stream.next().await {
            let text = match msg {
                Ok(tokio_tungstenite::tungstenite::Message::Text(t)) => t,
                Ok(tokio_tungstenite::tungstenite::Message::Ping(data)) => {
                    if let Some(sink) = sink.as_mut() {
                        let _ = sink.send(tokio_tungstenite::tungstenite::Message::Pong(data)).await;
                    }
                    continue;
                }
                Ok(tokio_tungstenite::tungstenite::Message::Close(_)) => {
                    eprintln!("[ws-sync] Server closed connection");
                    break;
                }
                Err(e) => {
                    eprintln!("[ws-sync] Read error: {e}");
                    break;
                }
                _ => continue,
            };

            let body: serde_json::Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let msg_type = body.get("type").and_then(|t| t.as_str()).unwrap_or("");

            // Ledger closed — process ALL ledgers from last_synced+1 to this one
            if msg_type == "ledgerClosed" {
                let closed_seq = body["ledger_index"].as_u64().unwrap_or(0) as u32;
                if closed_seq == 0 { continue; }

                // Fill gap from last_processed+1 to closed_seq
                // SECURITY(5.3): Use Acquire ordering to ensure visibility of prior stores
                let mut start_seq = if last_processed > 0 { last_processed + 1 } else { last_synced.load(Ordering::Acquire) + 1 };

                // If behind, skip to current. DON'T invalidate the tree — it's correct.
                // Gap ledgers are processed via fast path (tree update, no hash check).
                // Only the final ledger gets a hash check.
                if closed_seq > start_seq + 1 {
                    let gap = closed_seq - start_seq;
                    eprintln!("[ws-sync] {gap} ledgers behind — processing gap via fast path");
                }

                for process_seq in start_seq..=closed_seq {
                    // Independence Step 4: from peers, the whole ledger now (its hash from our own quorum, or the
                    // parent chain from one), before the stop gate: nothing is written while it comes, so a warm stop
                    // need not wait for it. A ledger peers have not delivered holds position like a failed metadata
                    // fetch: the next trigger re-drives this same seq.
                    let peer_ledger = if peers {
                        match crate::peer_ledgers::ledger(process_seq).await {
                            Ok(p) => Some(p),
                            Err(e) => {
                                crate::ledger_source::stats().holds.fetch_add(1, Ordering::Relaxed);
                                eprintln!("[ws-sync] peer source #{process_seq}: {e} — holding position, will retry");
                                last_processed = process_seq.saturating_sub(1);
                                break;
                            }
                        }
                    } else {
                        None
                    };
                    if peers {
                        if let Some((newest, _)) = crate::own_validated::newest_quorum() {
                            watchdog_live_edge.store(newest, Ordering::Release);
                        }
                    }
                    // Warm restart: hold the stop gate for the whole ledger. After a SIGTERM stop
                    // request, park here — at a ledger boundary — and process nothing more.
                    let Some(_ledger_gate) = crate::sync_stop::SYNC_STOP.enter_ledger().await else {
                        eprintln!("[ws-sync] stop requested — parked after #{}", last_synced.load(Ordering::Acquire));
                        loop {
                            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                        }
                    };
                    // Fetch account_hash for EVERY ledger so every one can be
                    // hash-verified (not just the latest in a gap-fill batch).
                    let account_hash = match &peer_ledger {
                        Some(p) => p.account_hash.clone(),
                        None => fetch_account_hash(&rpc, process_seq).await.unwrap_or_default(),
                    };

                    acc_modified.clear();
                    acc_deleted.clear();
                    acc_tx_count = 0;

                    #[cfg(feature = "ffi")]
                    let mut ffi_overlay_opt: Option<crate::ffi_engine::LedgerOverlay> = None;

                    // A: kick off tx_blobs fetch in parallel with metadata fetch
                    // when we know we'll need it (FFI shadow won't be skipped).
                    // Saves ~50ms per ledger by overlapping the two RPCs.
                    #[cfg(feature = "ffi")]
                    let tx_blobs_handle = {
                        let lag = closed_seq.saturating_sub(process_seq);
                        if lag <= 25 && ffi_verifier.is_some() && !peers {
                            let rpc_c = rpc.clone();
                            let seq_c = process_seq;
                            Some(tokio::spawn(async move {
                                fetch_ledger_tx_blobs(&rpc_c, seq_c).await
                            }))
                        } else {
                            None
                        }
                    };

                    let mut meta_ok = false;
                    let mut peer_wallet_delta: i64 = 0;
                    let mut ledger_header: LedgerHeader = LedgerHeader::default();
                    // B: capture sorted_txs so we can extract outcomes/mutations
                    // from the same JSON later, instead of making a duplicate RPC.
                    #[cfg(feature = "ffi")]
                    let mut sorted_txs: Vec<serde_json::Value> = Vec::new();
                    for attempt in 0..3u32 {
                        let got = match &peer_ledger {
                            Some(p) => {
                                acc_modified = p.modified.clone();
                                acc_deleted = p.deleted.clone();
                                acc_tx_count = p.tx_count;
                                Ok((p.txs.clone(), p.header.clone(), p.wallet_delta))
                            }
                            None => fetch_ledger_metadata(&rpc, process_seq, &mut acc_modified, &mut acc_deleted, &mut acc_tx_count).await,
                        };
                        match got {
                            Ok((_txs, hdr, wallet_delta)) => {
                                ledger_header = hdr;
                                // 5.2(a): one channel send, and nothing at all unless XRPL_CONSENSUS_RECORD=1.
                                crate::consensus_record::record_header(process_seq, &ledger_header);
                                // Step 3: the order's seed may be the set this ledger's own validators named.
                                crate::native_order::note_building(process_seq, ledger_header.ledger_hash);
                                // Independence 4.5 (XRPL_OWN_VALIDATED=1): .39 calls this ledger validated; our own
                                // tally of trusted validations is held against it, under the negative UNL the
                                // newest written ledger carries.
                                if crate::own_validated::enabled() {
                                    let nunl = db.get(xrpl_ledger::ledger::keylet::negative_unl_key().0).ok().flatten();
                                    crate::own_validated::set_negative_unl(nunl.as_deref());
                                    // From peers the hash is the quorum's own: nothing to judge (a witness may, later).
                                    if !peers {
                                        crate::own_validated::network_validated(process_seq, ledger_header.ledger_hash);
                                    }
                                }
                                // Feature pq (catch-up 2's item 5): the trusted validators' manifests stored on the
                                // ledger (OnChainManifests), read from the state the engine holds, as xrpld reads them
                                // each round (NetworkOPs.cpp:2434-2446). Reads nothing unless OnChainManifests is on.
                                #[cfg(feature = "pq")]
                                crate::manifests::on_validated_ledger(process_seq, &|k: &[u8; 32]| db.get(k).ok().flatten());
                                #[cfg(feature = "ffi")]
                                { sorted_txs = _txs; }
                                // From peers a ledger is held more often after its records are in (a keyed fetch
                                // not delivered), so its wallet count waits until it lands.
                                if wallet_delta != 0 {
                                    if peers {
                                        peer_wallet_delta = wallet_delta;
                                    } else {
                                        hash_comp.adjust_wallet_count(wallet_delta, process_seq);
                                    }
                                }
                                meta_ok = true;
                                break;
                            }
                            Err(e) => {
                                if attempt < 2 {
                                    eprintln!("[ws-sync] Metadata #{process_seq} attempt {}: {e} — retry", attempt + 1);
                                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                                    acc_modified.clear();
                                    acc_deleted.clear();
                                    acc_tx_count = 0;
                                } else {
                                    // Metadata unavailable — break the batch WITHOUT
                                    // advancing (see !meta_ok below): the next
                                    // ledgerClosed re-drives this same seq.
                                    eprintln!("[ws-sync] Metadata #{process_seq} FAILED — holding position, will retry");
                                    break;
                                }
                            }
                        }
                    }
                    // The libxrpl leg's amendment set: tell the verifier about every ledger read here, compared or not,
                    // so its RPC catch-up path asks the endpoint for the Amendments object only past a ledger that can
                    // have rewritten it (or past one never read). A held ledger is reported again when re-driven: the
                    // same fact twice.
                    #[cfg(feature = "ffi")]
                    if meta_ok {
                        if let Some(ref verifier) = ffi_verifier {
                            verifier.note_ledger(process_seq, carries_amendment_change(&sorted_txs));
                        }
                    }
                    // Include protocol-level singletons BEFORE FFI shadow hash
                    // so the shadow overlay covers ALL state changes.
                    if meta_ok {
                        // From .39 the network's bytes for these are fetched with the rest. From peers the engine
                        // writes its own (native_shadow::singleton_writes), checked by the state hash.
                        if !peers {
                            acc_modified.extend(singleton_hex(process_seq));
                        }
                        for d in acc_deleted.iter().cloned().collect::<Vec<_>>() {
                            acc_modified.remove(&d);
                        }
                    }
                    // FFI independent verification — blocking, spawn off-thread.
                    // Use OwnedSnapshot when DB is caught up (steady state),
                    // fall back to pure RPC during catchup (stale DB = crash).
                    //
                    // Skip the shadow check when ws-sync is far behind the live
                    // edge. Each shadow check fires N parallel ledger_entry RPCs
                    // (one per modified/deleted key); when catching up, that
                    // budget is better spent advancing process_seq. The shadow
                    // check is diagnostic in Phase A, so skipping it during
                    // catchup loses observability but not correctness.
                    // With a hydrated native mirror the budget flips: hydration
                    // blocks ~123s and leaves ~31 ledgers of backlog, and every
                    // FFI-skipped ledger in that backlog starves the mirror of
                    // its overlay — position freezes, gap, drop, 600s cooldown,
                    // re-hydrate, same backlog: the 3-compares-per-cycle
                    // livelock (2026-08-31, the SECOND layer of it — removing
                    // the shadow-side lag guard exposed this one). 200 rides
                    // out any hydration wake with margin; a catch-up deeper
                    // than that gaps the mirror and the drop/re-hydrate path
                    // handles it as before.
                    // The native writer's mirror follows what ws-sync writes, not
                    // the FFI overlay, so under Phase B the compare is optional;
                    // since 2026-12-04 it runs beside the loop (below).
                    #[cfg(feature = "ffi")]
                    let ffi_catchup_budget: u32 =
                        ffi_catchup_budget(native_writer, native_shadow.as_ref().map_or(false, |s| s.is_active()));
                    #[cfg(feature = "ffi")]
                    let skip_shadow_for_catchup =
                        closed_seq.saturating_sub(process_seq) > ffi_catchup_budget;
                    // From peers the FFI leg runs only on the snapshot of our own state: its other path reads every
                    // object over RPC.
                    #[cfg(feature = "ffi")]
                    let ffi_from_snapshot = {
                        let synced = last_synced.load(Ordering::Acquire);
                        synced > 0 && process_seq.saturating_sub(synced) <= 2
                    };
                    // Phase B (2026-12-04): the ledger whose compare starts here, to keep its apply at the proposal.
                    #[cfg(feature = "ffi")]
                    let mut late_compare: Option<u32> = None;
                    #[cfg(feature = "ffi")]
                    if native_writer {
                        // Under the writer the compare decides nothing (the mirror follows what ws-sync writes), yet
                        // it held this loop between a ledger's close and its signature: a clone of the whole state
                        // hasher (0.68 s at 20.3M entries, and from peers never used), from .39 a ledger_entry read
                        // of every changed object, then up to 3 s of the replay, and each replay that outran the 3 s
                        // ran on beside the next ones (12-03 12:17 UTC: #108737144's ended after #150 was signed).
                        // Now the loop waits on none of it: one compare at a time, beside the loop, only with nothing
                        // behind it (compare_at_tip), its reads under their own limit. The overlay comes back ledgers
                        // later and the mirror's compare (receipts, canary, counters) runs then, against the apply
                        // kept at the proposal.
                        if let Some((seq, done)) = compare_slot.take_done() {
                            if let Err(why) = &done {
                                eprintln!("[native-writer] FFI compare for #{seq}: {why} — not compared");
                                if let Some(ref verifier) = ffi_verifier {
                                    verifier.shared_stats().lock().compare_failed += 1;
                                }
                            }
                            if let Some(shadow) = native_shadow.as_mut() {
                                shadow.compare_late(seq, done.ok().flatten().as_ref());
                            }
                        }
                        if meta_ok {
                            if let Some(ref verifier) = ffi_verifier {
                                let live_edge = watchdog_live_edge.load(Ordering::Acquire);
                                let synced = last_synced.load(Ordering::Acquire);
                                // The peers' pairs carry the pseudo-txs too, which libxrpl is not handed (below).
                                let nothing = peer_ledger
                                    .as_ref()
                                    .is_some_and(|p| p.pairs.iter().all(|(tx, _)| is_pseudo_tx_blob(tx)));
                                if !compare_at_tip(process_seq, closed_seq, live_edge, synced) {
                                    verifier.shared_stats().lock().compare_skipped_behind += 1;
                                } else if !nothing {
                                    match compare_slot.try_begin(process_seq) {
                                        None => verifier.shared_stats().lock().compare_skipped_busy += 1,
                                        Some(slot) => {
                                            // Taken now, before the ledger lands: the snapshot and the hasher are
                                            // the parent's. From peers there is no root check (it reads .39), so
                                            // no hasher to copy.
                                            let mut keys: Vec<String> = Vec::new();
                                            if !peers {
                                                keys.extend(acc_modified.iter().cloned());
                                                keys.extend(acc_deleted.iter().cloned());
                                            }
                                            let job = LateJob {
                                                verifier: verifier.clone(),
                                                seq: process_seq,
                                                hdr: ledger_header.clone(),
                                                blobs: peer_ledger.as_ref().map(|p| {
                                                    p.pairs
                                                        .iter()
                                                        .filter(|(tx, _)| !is_pseudo_tx_blob(tx))
                                                        .map(|(tx, _)| tx.clone())
                                                        .collect()
                                                }),
                                                fetching: tx_blobs_handle,
                                                expected: expected_from(&sorted_txs),
                                                snap: crate::ffi_engine::OwnedSnapshot::new(db.clone()),
                                                rpc: (!peers).then(|| rpc.clone()),
                                                keys,
                                                deleted: if peers { HashSet::new() } else { acc_deleted.clone() },
                                                account_hash: account_hash.clone(),
                                                hasher: if peers { None } else { hash_comp.snapshot_hasher() },
                                                lockstep_shadow,
                                            };
                                            tokio::spawn(run_late_compare(job, slot));
                                            verifier.shared_stats().lock().compare_started += 1;
                                            late_compare = Some(process_seq);
                                        }
                                    }
                                }
                            }
                        }
                    } else if meta_ok && !skip_shadow_for_catchup && (!peers || ffi_from_snapshot) {
                        if let Some(ref verifier) = ffi_verifier {
                            // A: tx_blobs was started in parallel with metadata
                            // (when lag<=25 and ffi_verifier present). Just await
                            // the spawned task here. Sequential path remains as
                            // fallback for the rare case the handle wasn't created.
                            let tx_blobs = match (&peer_ledger, tx_blobs_handle) {
                                // The peers' pairs carry the pseudo-txs too; skip them as the RPC path does.
                                // #108012288 / #108020224: libxrpl applied a flag ledger's UNLModify to the
                                // parent's NegativeUNL without the flag ledger's own rotation (rippled's
                                // updateNegativeUNL, before any tx), so a pending change from the last flag
                                // ledger refused it tefFAILURE where the network had tesSUCCESS.
                                (Some(p), _) => p
                                    .pairs
                                    .iter()
                                    .filter(|(tx, _)| !is_pseudo_tx_blob(tx))
                                    .map(|(tx, _)| tx.clone())
                                    .collect(),
                                (None, Some(h)) => h.await.unwrap_or_default(),
                                (None, None) => fetch_ledger_tx_blobs(&rpc, process_seq).await,
                            };
                            if !tx_blobs.is_empty() {
                                let v = verifier.clone();
                                let hdr = ledger_header.clone();
                                let seq = process_seq;
                                // B: extract outcomes + mutations from the txs we
                                // already fetched via fetch_ledger_metadata. The
                                // previous code re-fetched the same JSON via a
                                // duplicate RPC (fetch_ledger_expected_outcomes),
                                // costing ~50ms per ledger for no reason.
                                let expected = expected_from(&sorted_txs);
                                let synced = last_synced.load(Ordering::Acquire);
                                let steady = synced > 0 && process_seq.saturating_sub(synced) <= 2;
                                let shadow_ah = account_hash.clone();
                                // Always snapshot the hasher — we want the diff dump on EVERY
                                // mismatch, not just after the first 5 matches.
                                let hasher_snap = hash_comp.snapshot_hasher();
                                // Collect protocol-level modified objects for shadow hash.
                                // These are the keys ws_sync knows about but FFI doesn't
                                // apply (singletons, pseudo-tx effects). Fetch post-state
                                // from RPC so the shadow overlay is complete.
                                //
                                // Properly classify each RPC result as: present (use bytes),
                                // entryNotFound (treat as deleted), or fetch_error. If ANY
                                // modified key fails to fetch, abort the shadow check rather
                                // than reporting a false mismatch with an incomplete overlay.
                                //
                                // Parallelize across keys: a single ledger may modify 100-300
                                // state objects. Serial RPC for each (50ms+) blew the per-ledger
                                // budget by 5-15s and was the underlying cause of ws-sync drift.
                                // buffer_unordered(16) caps concurrent in-flight requests at 16,
                                // which rippled handles fine on its IO thread pool.
                                // From peers the FFI leg still applies and compares every result and object; only
                                // this extra root check, which reads .39's copy of each changed object, is left out.
                                let (proto_modified, shadow_fetch_ok) = if peers {
                                    (Vec::new(), false)
                                } else {
                                    let mut keys: Vec<String> = acc_modified.iter().cloned().collect();
                                    keys.extend(acc_deleted.iter().map(|k| k.clone()));
                                    fetch_root_check_objects(&rpc, process_seq, keys).await
                                };
                                let deleted_keys: HashSet<String> = acc_deleted.clone();
                                // Build shadow overlay from RPC canonical bytes
                                // (same source as process_ledger uses for DB writes)
                                let shadow_overlay = build_shadow_overlay(&proto_modified, &deleted_keys);
                                let root = RootCheck { ok: shadow_fetch_ok, account_hash: shadow_ah, overlay: shadow_overlay, hasher: hasher_snap };
                                let snap = steady.then(|| crate::ffi_engine::OwnedSnapshot::new(db.clone()));
                                let task = tokio::task::spawn_blocking(move || {
                                    ffi_replay(&v, seq, &tx_blobs, &hdr, snap.as_ref(), &expected, root, lockstep_shadow)
                                });
                                if stage3_cfg.enabled && !native_writer {
                                    match task.await {
                                        Ok(o) => ffi_overlay_opt = Some(o),
                                        Err(e) => eprintln!("[stage3] FFI verify task join failed for #{seq}: {e}"),
                                    }
                                }
                                if stage3_cfg.enabled && !native_writer {
                                    // Stage 4 Phase A: the native Rust engine shadows the
                                    // FFI leg — same txs, in-RAM mirror, overlay-vs-overlay
                                    // compare. Requires Stage 3 (the awaited overlay IS the
                                    // comparand). First call hydrates the mirror from
                                    // state.rocks (~minutes, once); the hold-position
                                    // machinery absorbs the stall.
                                    if let (Some(shadow), Some(overlay)) =
                                        (native_shadow.as_mut(), ffi_overlay_opt.as_ref())
                                    {
                                        let lag_now = closed_seq.saturating_sub(process_seq);
                                        if !shadow.hydrated {
                                            // Only hydrate at the live edge and at most
                                            // once per cooldown — a mid-catch-up
                                            // hydration guarantees the next overlay
                                            // ledger gaps past the mirror (v3's death
                                            // loop; the OOM did the killing).
                                            if shadow.can_hydrate(lag_now) {
                                                shadow.hydrate(&db, process_seq - 1);
                                            }
                                        }
                                        // Compare EVERY ledger this loop processes —
                                        // including gap-fill: this path builds a real
                                        // single-ledger overlay per iteration, and the
                                        // shadow follows it sequentially. v7's lag<=2
                                        // guard here was the livelock (2026-08-31):
                                        // hydration blocks ~123s, the backlog runs
                                        // through this same loop, the guard skipped
                                        // every backlog ledger, at_seq froze, and the
                                        // first at-edge compare manufactured the very
                                        // gap the guard meant to avoid — 3 compares
                                        // per 600s cooldown cycle, forever. The
                                        // catch-up diverges that motivated the guard
                                        // were stale-birth mirrors (as_of race), which
                                        // the meta:last_seq stamp now fixes at the
                                        // root. The gap check stays as the backstop
                                        // for true jumps (reconnects, resyncs).
                                        shadow.on_ledger(
                                            process_seq,
                                            &ledger_header.parent_hash,
                                            ledger_header.parent_close_time,
                                            ledger_header.close_resolution,
                                            ledger_header.total_drops,
                                            &sorted_txs,
                                            overlay,
                                        );
                                    }
                                }
                                // else: drop(task) is implicit; task continues running fire-and-forget
                            }
                        }
                    }
                    #[cfg(not(feature = "ffi"))]
                    let _ = (&ffi_verifier, &ledger_header);
                    if !meta_ok {
                        // Break the entire batch WITHOUT advancing past this seq —
                        // the next ledgerClosed event re-drives it. Skipping a
                        // ledger whose delta never landed permanently diverges
                        // state.rocks and guarantees halt-on-mismatch (2026-07-10
                        // halt: #105500328 aborted+skipped → 3 strikes by #105500331).
                        last_processed = process_seq.saturating_sub(1);
                        break;
                    }

                    // --- Tx-set completeness gate (input-side) --------------------
                    // Verify the pulled tx set against the header transaction_hash
                    // BEFORE applying. A transient incomplete RPC pull (the 2026-05-28
                    // halt) is then re-driven instead of producing a spurious state-hash
                    // divergence that counts toward halt-on-mismatch. Mode via
                    // XRPL_WSSYNC_TXGATE (off|shadow|enforce, default shadow), read per
                    // ledger so shadow->enforce needs no restart. Only at low lag, where
                    // binary blobs are cheap. NOTE: issues one extra binary:true RPC per
                    // gated ledger — can be merged with the FFI shadow's tx_blobs fetch
                    // when promoting past shadow.
                    // Independence 2.7: the gate's binary pairs, kept for the native records' check below.
                    #[cfg(feature = "ffi")]
                    let mut gate_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
                    #[cfg(feature = "ffi")]
                    {
                        let gate = txgate_mode();
                        if gate != TxGate::Off && gate_reads_pairs(peer_ledger.is_some(), closed_seq.saturating_sub(process_seq)) {
                            let triples = match &peer_ledger {
                                Some(p) => p.pairs.clone(),
                                None => fetch_ledger_tx_meta_all(&rpc, process_seq).await,
                            };
                            if crate::native_meta::enabled() {
                                gate_pairs = triples.clone();
                            }
                            if !triples.is_empty() {
                                let root =
                                    xrpl_ledger::shamap::tx_tree::compute_tx_tree_root(&triples);
                                let root_ok = root.0 == ledger_header.transaction_hash;
                                // Cross-check: the binary:true tx set (gate) must carry the
                                // same txids as the binary:false metadata (which drives the
                                // state writes), so a partial *either* response is caught.
                                let blob_ids: std::collections::HashSet<String> = triples
                                    .iter()
                                    .map(|(tx, _)| {
                                        hex::encode_upper(xrpl_ledger::shamap::tx_tree::tx_id(tx).0)
                                    })
                                    .collect();
                                let meta_ids: std::collections::HashSet<String> = sorted_txs
                                    .iter()
                                    .filter_map(|tx| tx["hash"].as_str().map(|h| h.to_uppercase()))
                                    .collect();
                                let ids_ok = blob_ids == meta_ids;
                                if root_ok && ids_ok {
                                    // Independence 4.1: the same ledger, fetched from peers, is compared with
                                    // this proven copy (XRPL_PEER_FETCH=1; nothing when off).
                                    // Step 4 stage A: with what the engine takes from .39 (header, state root, JSON), so the
                                    // peers' copy is also made into the engine's inputs and held against these.
                                    if !peers {
                                        let inputs = crate::peer_fetch::enabled().then(|| crate::peer_fetch::Inputs {
                                            header: ledger_header.clone(),
                                            account_hash: account_hash.clone(),
                                            txs: sorted_txs.clone(),
                                        });
                                        crate::peer_fetch::offer_network(process_seq, ledger_header.ledger_hash, &triples, inputs);
                                    }
                                    let v = TXGATE_VERIFIED.fetch_add(1, Ordering::Relaxed) + 1;
                                    // Heartbeat every 256 ledgers so burn-in can confirm the gate
                                    // is live and read the running tallies (the happy path is
                                    // otherwise silent in shadow mode).
                                    if v % 256 == 0 {
                                        eprintln!(
                                            "[ws-sync] tx-gate heartbeat: verified={v} incomplete={}",
                                            TXGATE_INCOMPLETE.load(Ordering::Relaxed)
                                        );
                                    }
                                } else {
                                    TXGATE_INCOMPLETE.fetch_add(1, Ordering::Relaxed);
                                    let tag = if gate == TxGate::Enforce { "ENFORCE" } else { "SHADOW" };
                                    eprintln!(
                                        "[ws-sync] tx-set INCOMPLETE #{process_seq} [{tag}] root_ok={root_ok} ids_ok={ids_ok} computed={} header={} blob_txs={} meta_txs={}",
                                        hex::encode_upper(root.0),
                                        hex::encode_upper(ledger_header.transaction_hash),
                                        blob_ids.len(),
                                        meta_ids.len()
                                    );
                                    if gate == TxGate::Enforce {
                                        // Re-drive like meta_ok==false: break the batch, do
                                        // NOT advance process_seq, do NOT bump MISMATCH_STREAK.
                                        // (last_processed = process_seq would SKIP this ledger —
                                        // the batch resumes at last_processed + 1.)
                                        last_processed = process_seq.saturating_sub(1);
                                        break;
                                    }
                                }
                            }
                        }
                    }

                    // Stage 4 Phase B: the native engine proposes this ledger's
                    // writes. It must agree with the metadata on every result and
                    // on exactly which objects changed, or the ledger is written
                    // from the network's bytes — counted, never a strike.
                    #[cfg(feature = "ffi")]
                    let mut wrote_native = false;
                    #[cfg(feature = "ffi")]
                    let authoritative = if native_writer {
                        let ffi_cmp = ffi_overlay_opt.take();
                        match native_shadow.as_mut() {
                            Some(shadow) => {
                                let lag_now = closed_seq.saturating_sub(process_seq);
                                // From peers, load the mirror at once, however far behind: until it is in, every
                                // ledger needs the keyed state fetch, about ten peer requests, too slow to catch up on
                                // (the twin, 10-27: 3 ledgers a minute to the network's 15). Ledgers landed while it
                                // loads are queued and replayed (pending).
                                let hydrate_lag = if peers { 0 } else { lag_now };
                                if !shadow.is_active() && shadow.can_hydrate(hydrate_lag) {
                                    shadow.hydrate(&db, process_seq - 1);
                                }
                                let key = |h: &String| -> Option<[u8; 32]> {
                                    hex::decode(h).ok().and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                                };
                                let meta_deleted: HashSet<[u8; 32]> = acc_deleted.iter().filter_map(key).collect();
                                let mut meta_keys: HashSet<[u8; 32]> = acc_modified.iter().filter_map(key).collect();
                                meta_keys.extend(meta_deleted.iter().copied());
                                let proposal = shadow.propose(
                                    process_seq,
                                    &ledger_header.parent_hash,
                                    ledger_header.parent_close_time,
                                    ledger_header.close_resolution,
                                    ledger_header.total_drops,
                                    &sorted_txs,
                                    &meta_keys,
                                    &meta_deleted,
                                    ffi_cmp.as_ref(),
                                );
                                // Phase B (2026-12-04): a compare started beside the loop for this ledger is judged
                                // against this apply when it comes back. Any other ledger goes uncompared, and a
                                // result of ours that disagreed with the network's still makes a receipt.
                                if late_compare == Some(process_seq) {
                                    shadow.keep_for_compare(process_seq, &sorted_txs);
                                } else {
                                    shadow.note_uncompared(process_seq);
                                }
                                match proposal {
                                    Some(p) => match p.refusal {
                                        None => {
                                            wrote_native = true;
                                            let mut overlay = p.overlay;
                                            if peers {
                                                overlay.extend(shadow.singleton_writes(process_seq));
                                            }
                                            Some(overlay)
                                        }
                                        Some(why) => {
                                            eprintln!("[native-writer] #{process_seq}: network bytes — {why}");
                                            None
                                        }
                                    },
                                    None => None,
                                }
                            }
                            None => None,
                        }
                    } else {
                        ffi_overlay_opt.take()
                    };
                    // Independence Step 4: from peers there are no network bytes to fall back on over RPC. A ledger
                    // the engine could not vouch for (a refusal, the mirror not loaded yet) is written from the
                    // objects its records name and the system objects, each fetched from peers and proven to the
                    // ledger's state root. Not delivered: hold, like a failed fetch.
                    #[cfg(feature = "ffi")]
                    let authoritative = match authoritative {
                        None if peers => match peer_state_bytes(process_seq, &ledger_header, &account_hash, &acc_modified, &acc_deleted).await {
                            Ok(o) => Some(o),
                            Err(e) => {
                                crate::ledger_source::stats().holds.fetch_add(1, Ordering::Relaxed);
                                eprintln!("[ws-sync] peer source #{process_seq}: state objects: {e} — holding position, will retry");
                                if let Some(shadow) = native_shadow.as_mut() {
                                    shadow.abort(process_seq, false);
                                }
                                last_processed = process_seq.saturating_sub(1);
                                break;
                            }
                        },
                        a => a,
                    };
                    let rpc_for_bytes = (!peers).then_some(&rpc);

                    // Hash-check EVERY ledger (gap or tip). Validation count requires it,
                    // and root recompute is only ~50ms per ledger (dirty-bucket parallel).
                    let compute_hash = true;
                    let _ = closed_seq;
                    #[cfg(feature = "ffi")]
                    let mut landed = LedgerWrite { keep: native_writer, trial: wrote_native, ..LedgerWrite::default() };
                    #[cfg(not(feature = "ffi"))]
                    let mut landed = LedgerWrite::default();
                    #[allow(unused_mut)]
                    let mut result = process_ledger(
                        rpc_for_bytes, &db, &hash_comp,
                        process_seq, &acc_modified, &acc_deleted,
                        &account_hash, acc_tx_count, compute_hash,
                        &history,
                        #[cfg(feature = "ffi")] authoritative,
                        &watchdog_live_edge,
                        &mut landed,
                    ).await;
                    // Phase B: our bytes failed the state hash and were rolled back
                    // quietly. Drop the mirror's proposal and redo this same ledger
                    // from the network's bytes now, through the ordinary path.
                    #[cfg(feature = "ffi")]
                    if native_writer && wrote_native && !result && landed.mismatched {
                        if let Some(shadow) = native_shadow.as_mut() {
                            shadow.abort(process_seq, true);
                        }
                        wrote_native = false;
                        landed = LedgerWrite { keep: true, ..LedgerWrite::default() };
                        let redo = if peers {
                            match peer_state_bytes(process_seq, &ledger_header, &account_hash, &acc_modified, &acc_deleted).await {
                                Ok(o) => Some(o),
                                Err(e) => {
                                    eprintln!("[ws-sync] peer source #{process_seq}: state objects for the redo: {e}");
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        result = if peers && redo.is_none() {
                            false
                        } else {
                            process_ledger(
                            rpc_for_bytes, &db, &hash_comp,
                            process_seq, &acc_modified, &acc_deleted,
                            &account_hash, acc_tx_count, compute_hash,
                            &history,
                            redo,
                            &watchdog_live_edge,
                            &mut landed,
                        ).await
                        };
                    }
                    // Phase B: the mirror follows what was written, or undoes
                    // its own writes when nothing landed.
                    #[cfg(feature = "ffi")]
                    if native_writer {
                        if let Some(shadow) = native_shadow.as_mut() {
                            if result {
                                shadow.commit(process_seq, &landed.written, wrote_native);
                                let tx_root = crate::native_meta::check_ledger(process_seq, &gate_pairs, &ledger_header.transaction_hash);
                                // Independence 5.5: our own hash of the ledger just landed, from the parts this
                                // validator made itself (XRPL_OWN_HASH=1; nothing when off).
                                if crate::own_hash::enabled() {
                                    let parts = crate::own_hash::Parts {
                                        state_root: hash_comp.current_hash().map(|h| h.0),
                                        state_not_ours: shadow.state_not_ours(process_seq),
                                        tx_root,
                                        order_ours: crate::native_order::exact_for(process_seq),
                                        burned: shadow.burned(process_seq),
                                    };
                                    crate::own_hash::ledger(process_seq, &ledger_header, &account_hash, &parts);
                                }
                            } else {
                                shadow.abort(process_seq, wrote_native && landed.mismatched);
                            }
                        }
                    }

                    if !result {
                        // process_ledger did not land this ledger (aborted fetch,
                        // DB write failure, or a rolled-back MISMATCH). HOLD
                        // position and re-drive the SAME seq on the next
                        // ledgerClosed/reconnect — never advance past a ledger that
                        // isn't cleanly applied: every later hash would mismatch on
                        // the missing delta and the validator halts (2026-07-10,
                        // #105500328). MISMATCH_STREAK still halts a deterministic
                        // divergence, now after 3 attempts at ONE ledger instead of
                        // a 3-ledger cascade on progressively corrupted state.
                        last_processed = process_seq.saturating_sub(1);
                        break;
                    }
                    last_processed = process_seq;
                    if peers {
                        crate::ledger_source::stats().from_peers.fetch_add(1, Ordering::Relaxed);
                        crate::ledger_source::LAST_TOTAL_DROPS.store(ledger_header.total_drops, Ordering::Relaxed);
                        crate::witness::landed(process_seq, ledger_header.ledger_hash);
                        if peer_wallet_delta != 0 {
                            hash_comp.adjust_wallet_count(peer_wallet_delta, process_seq);
                        }
                    }
                    // SECURITY(5.3): Use Release ordering so Acquire loads see this
                    last_synced.store(process_seq, Ordering::Release);
                } // end for process_seq

                // Watchdog: compare last_processed against the independently-polled
                // network live edge. The WebSocket subscription can silently lag
                // (TCP backpressure, rippled queueing). If we're far behind, force
                // a reconnect so the next subscribe lands at the real live edge
                // and the existing gap-fill code catches us up cleanly.
                let live = watchdog_live_edge.load(Ordering::Acquire);
                if live > 0 && last_processed > 0 && !peers {
                    let lag = live.saturating_sub(last_processed);
                    if lag > 50 {
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        if now_ms.saturating_sub(last_watchdog_reconnect_ms) > 30_000 {
                            watchdog_alarms.fetch_add(1, Ordering::Relaxed);
                            eprintln!(
                                "[ws-sync] WATCHDOG: lag={lag} (last_processed=#{last_processed}, live=#{live}) — forcing WebSocket reconnect"
                            );
                            last_watchdog_reconnect_ms = now_ms;
                            break; // exits the while-let, outer loop reconnects fresh
                        }
                    }
                }

                if rpc.ws_on_fallback() {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    if now_ms.saturating_sub(last_primary_probe_ms) >= 60_000 {
                        last_primary_probe_ms = now_ms;
                        if let Some(info) = rpc.primary_server_info(std::time::Duration::from_secs(3)).await {
                            if crate::rippled_client::primary_ready(&info, watchdog_live_edge.load(Ordering::Acquire)) {
                                eprintln!(
                                    "[ws-sync] Primary is serving the live edge again (validated #{}) — moving the WebSocket back to it",
                                    info["validated_ledger"]["seq"]
                                );
                                rpc.reset_ws();
                                break; // like the watchdog: the outer loop reconnects, now to the primary
                            }
                        }
                    }
                }

                first_ledger = false;
                acc_seq = closed_seq + 1;
            }
        }

        eprintln!("[ws-sync] Disconnected. Reconnecting in 3s...");
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

/// Independence Step 4 (peer source): our own quorum's newest ledger, said as .39's ledger stream says it, so
/// ws-sync's loop runs unchanged. The Err type is the WebSocket's, for the one stream type both sources share.
#[allow(clippy::result_large_err)]
fn ledger_closed(seq: u32) -> Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error> {
    Ok(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({"type": "ledgerClosed", "ledger_index": seq}).to_string(),
    ))
}

/// Independence Step 4 (peer source): the bytes to write for a ledger the engine could not vouch for, from peers:
/// [`fallback_keys`], each proven to the ledger's state root.
#[cfg(feature = "ffi")]
async fn peer_state_bytes(
    seq: u32,
    header: &LedgerHeader,
    account_hash: &str,
    modified: &HashSet<String>,
    deleted: &HashSet<String>,
) -> Result<crate::ffi_engine::LedgerOverlay, String> {
    let root: [u8; 32] = hex::decode(account_hash)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| format!("no state root for #{seq}"))?;
    let fetch = crate::peer_fetch::fetch_state_keys(header.ledger_hash, root, fallback_keys(seq, modified, deleted));
    // Inside the stop gate: a requested stop must not wait out the fetch's deadline.
    let stop = async {
        while !crate::sync_stop::SYNC_STOP.stop_requested() {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    };
    let got = tokio::select! {
        r = fetch => r?,
        _ = stop => return Err("a stop was requested".into()),
    };
    crate::ledger_source::stats().keyed_fallbacks.fetch_add(1, Ordering::Relaxed);
    Ok(got.into_iter().collect())
}

/// Independence Step 4 (peer source): the state objects to fetch from peers for a ledger the engine could not
/// vouch for: every object its records name, and the system objects (as ws-sync names them for `seq`). Sorted, no
/// repeats.
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
pub(crate) fn fallback_keys(seq: u32, modified: &HashSet<String>, deleted: &HashSet<String>) -> Vec<[u8; 32]> {
    let mut keys: Vec<[u8; 32]> = modified
        .iter()
        .chain(deleted.iter())
        .cloned()
        .chain(singleton_hex(seq))
        .filter_map(|h| hex::decode(h).ok().and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok()))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// The system objects ws-sync writes for `seq` besides the records' objects: the four static ones and the
/// 65,536-group hash list (upper-case hex).
fn singleton_hex(seq: u32) -> Vec<String> {
    use sha2::{Digest, Sha512};
    let mut v: Vec<String> = [
        "B4979A36CDC7F3D3D5C31A4EAE2AC7D7209DDA877588B9AFC66799692AB0D66B", // LedgerHashes
        "2E8A59AA9D3B5B186B0B9E0F62E6C02587CA74A4D778938E957B6357D364B244", // NegativeUNL
        "7DB0788C020F02780A673DC74757F23823FA3014C1866E72CC4CD8B226CD6EF4", // Amendments
        "4BC50C9B0D8515D3EAAE1E74B29A95804346C491EE1A95BF25E4AAB854A6A651", // FeeSettings
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut data = vec![0x00u8, 0x73];
    data.extend_from_slice(&(seq / 65536).to_be_bytes());
    v.push(hex::encode(&Sha512::digest(&data)[..32]).to_uppercase());
    v
}

/// Count AccountRoot creates minus deletes in one tx's metadata.
pub(crate) fn count_wallet_delta(body: &serde_json::Value) -> i64 {
    let meta = if body["meta"].is_object() { &body["meta"] }
        else if body["metaData"].is_object() { &body["metaData"] }
        else { return 0; };
    let mut delta: i64 = 0;
    if let Some(nodes) = meta["AffectedNodes"].as_array() {
        for node in nodes {
            if let Some(c) = node.get("CreatedNode") {
                if c["LedgerEntryType"].as_str() == Some("AccountRoot") {
                    delta += 1;
                }
            }
            if let Some(d) = node.get("DeletedNode") {
                if d["LedgerEntryType"].as_str() == Some("AccountRoot") {
                    delta -= 1;
                }
            }
        }
    }
    delta
}

pub(crate) fn extract_affected_nodes(body: &serde_json::Value, modified: &mut HashSet<String>, deleted: &mut HashSet<String>) {
    let meta = if body["meta"].is_object() { &body["meta"] }
        else if body["metaData"].is_object() { &body["metaData"] }
        else { return; };

    if let Some(nodes) = meta["AffectedNodes"].as_array() {
        for node in nodes {
            if let Some(c) = node.get("CreatedNode") {
                if let Some(i) = c["LedgerIndex"].as_str() {
                    modified.insert(i.to_string());
                    deleted.remove(i);
                }
            }
            if let Some(m) = node.get("ModifiedNode") {
                if let Some(i) = m["LedgerIndex"].as_str() {
                    // Guard: don't re-add if already marked deleted
                    if !deleted.contains(i) {
                        modified.insert(i.to_string());
                    }
                }
            }
            if let Some(d) = node.get("DeletedNode") {
                if let Some(i) = d["LedgerIndex"].as_str() {
                    deleted.insert(i.to_string());
                    modified.remove(i);
                }
            }
        }
    }
}

/// Build the shadow overlay from RPC-fetched post-state objects.
/// Uses rippled's canonical `node_binary` for ALL keys (same source as
/// process_ledger), not FFI mutation data (which may serialize differently).
/// FFI overlay is only used to confirm WHICH keys changed — the actual bytes
/// come from rippled for hash consistency.
///
/// `rpc_objects` is `(key_hex, classified)` where `Some(data_hex)` means the
/// RPC returned bytes and `None` means rippled said `entryNotFound` (treat as
/// deletion). Keys that hit a fetch error must NOT appear here — the caller is
/// responsible for skipping the shadow check entirely in that case.
#[cfg(feature = "ffi")]
fn build_shadow_overlay(
    rpc_objects: &[(String, Option<String>)],
    deleted: &HashSet<String>,
) -> crate::ffi_engine::LedgerOverlay {
    let mut overlay = crate::ffi_engine::LedgerOverlay::new();
    for (key_hex, classified) in rpc_objects {
        let Ok(key_bytes) = hex::decode(key_hex) else { continue; };
        if key_bytes.len() != 32 { continue; }
        let mut key = [0u8; 32];
        key.copy_from_slice(&key_bytes);
        if deleted.contains(key_hex) {
            overlay.insert(key, None);
        } else {
            match classified {
                Some(data_hex) if !data_hex.is_empty() => {
                    if let Ok(data) = hex::decode(data_hex) {
                        overlay.insert(key, Some(data));
                    }
                }
                Some(_) | None => {
                    // entryNotFound at this ledger → treat as deletion
                    overlay.insert(key, None);
                }
            }
        }
    }
    for key_hex in deleted {
        if let Ok(key_bytes) = hex::decode(key_hex) {
            if key_bytes.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&key_bytes);
                if !overlay.contains_key(&key) {
                    overlay.insert(key, None);
                }
            }
        }
    }
    overlay
}

/// Dump set-difference between FFI overlay and RPC-derived shadow overlay on
/// mismatch. Writes to logs/overlay_diff_{seq}.txt. Keys in FFI but not shadow
/// = AffectedNodes missed them. Keys in shadow but not FFI = FFI didn't
/// compute them (e.g. tx-engine bug or state_rocks staleness).
#[cfg(feature = "ffi")]
fn dump_overlay_diff(
    seq: u32,
    ffi_overlay: &crate::ffi_engine::LedgerOverlay,
    shadow_overlay: &crate::ffi_engine::LedgerOverlay,
) {
    use std::io::Write;
    let path = std::path::PathBuf::from(format!("logs/overlay_diff_{seq}.txt"));
    if let Some(p) = path.parent() { let _ = std::fs::create_dir_all(p); }
    let Ok(mut f) = std::fs::File::create(&path) else { return; };
    let ffi_keys: HashSet<[u8; 32]> = ffi_overlay.keys().copied().collect();
    let shadow_keys: HashSet<[u8; 32]> = shadow_overlay.keys().copied().collect();
    let only_ffi: Vec<&[u8; 32]> = ffi_keys.difference(&shadow_keys).collect();
    let only_shadow: Vec<&[u8; 32]> = shadow_keys.difference(&ffi_keys).collect();
    let _ = writeln!(f, "# Ledger #{seq} overlay diff");
    let _ = writeln!(f, "# FFI overlay: {} keys", ffi_keys.len());
    let _ = writeln!(f, "# Shadow overlay (AffectedNodes-derived): {} keys", shadow_keys.len());
    let _ = writeln!(f, "\n## Keys ONLY in FFI overlay ({}) — AffectedNodes missed these", only_ffi.len());
    for k in only_ffi {
        let ffi_val = ffi_overlay.get(k);
        let tag = match ffi_val { Some(Some(d)) => format!("PUT({}B)", d.len()), Some(None) => "DEL".into(), _ => "??".into() };
        let _ = writeln!(f, "{} {tag}", hex::encode_upper(k));
    }
    let _ = writeln!(f, "\n## Keys ONLY in shadow overlay ({}) — FFI didn't emit these", only_shadow.len());
    for k in only_shadow {
        let sh_val = shadow_overlay.get(k);
        let tag = match sh_val { Some(Some(d)) => format!("PUT({}B)", d.len()), Some(None) => "DEL".into(), _ => "??".into() };
        let _ = writeln!(f, "{} {tag}", hex::encode_upper(k));
    }
    let _ = f.flush();
    eprintln!("[ffi-shadow] wrote key diff to {}", path.display());
}

/// The network's word on each of a ledger's transactions, for the libxrpl leg to hold its own against: the
/// result, the objects each touched (0 created, 1 modified, 2 deleted), and each Batch inner's ParentBatchID.
/// None where there is none.
#[cfg(feature = "ffi")]
type Expected = (
    Option<std::collections::HashMap<String, String>>,
    Option<std::collections::HashMap<String, Vec<(String, u8)>>>,
    Option<std::collections::HashMap<String, String>>,
);

#[cfg(feature = "ffi")]
fn expected_from(sorted_txs: &[serde_json::Value]) -> Expected {
    let mut expected_outcomes: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut expected_mutations: std::collections::HashMap<String, Vec<(String, u8)>> =
        std::collections::HashMap::new();
    // Each Batch inner entry's ParentBatchID: the outer that
    // filed it, where several outers carry the same inner.
    let mut batch_parents: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for tx in sorted_txs {
        let hash = match tx["hash"].as_str() {
            Some(h) => h.to_uppercase(),
            None => continue,
        };
        if let Some(result) = tx["metaData"]["TransactionResult"].as_str() {
            expected_outcomes.insert(hash.clone(), result.to_string());
        }
        if let Some(parent) = tx["metaData"]["ParentBatchID"].as_str() {
            batch_parents.insert(hash.clone(), parent.to_uppercase());
        }
        if let Some(nodes) = tx["metaData"]["AffectedNodes"].as_array() {
            let mut entries: Vec<(String, u8)> = Vec::with_capacity(nodes.len());
            for node in nodes.iter() {
                let (kind_byte, inner) = if node.get("CreatedNode").is_some() {
                    (0u8, &node["CreatedNode"])
                } else if node.get("ModifiedNode").is_some() {
                    (1u8, &node["ModifiedNode"])
                } else if node.get("DeletedNode").is_some() {
                    (2u8, &node["DeletedNode"])
                } else {
                    continue;
                };
                if let Some(idx) = inner["LedgerIndex"].as_str() {
                    entries.push((idx.to_uppercase(), kind_byte));
                }
            }
            if !entries.is_empty() {
                expected_mutations.insert(hash, entries);
            }
        }
    }
    (
        if expected_outcomes.is_empty() { None } else { Some(expected_outcomes) },
        if expected_mutations.is_empty() { None } else { Some(expected_mutations) },
        if batch_parents.is_empty() { None } else { Some(batch_parents) },
    )
}

/// The shadow root check's reads: each changed object's bytes at `seq` from the endpoint, `(key, Some(hex))`, or
/// None where the ledger has no such entry. False when any could not be read: the check is then left out, never
/// run on an incomplete overlay.
#[cfg(feature = "ffi")]
async fn fetch_root_check_objects(rpc: &RippledClient, seq: u32, mut keys: Vec<String>) -> (Vec<(String, Option<String>)>, bool) {
    let mut shadow_fetch_ok = true;
    keys.retain(|k| k.len() == 64);

    let seq_for_fetch = seq;
    let fetched: Vec<(String, Option<Option<String>>)> =
        futures_util::stream::iter(keys.into_iter())
            .map(|key_hex| {
                let rpc = rpc.clone();
                async move {
                    let mut classified: Option<Option<String>> = None;
                    for attempt in 0..3u32 {
                        match rpc.call("ledger_entry", serde_json::json!({
                            "index": key_hex,
                            "ledger_index": seq_for_fetch,
                            "binary": true
                        })).await {
                            Ok(b) => {
                                // Never classify from a non-validated view
                                // (desynced upstream — 2026-08-26 halt).
                                if b["result"]["validated"].as_bool() == Some(true) {
                                    if let Some(s) = b["result"]["node_binary"].as_str() {
                                        classified = Some(Some(s.to_string()));
                                        break;
                                    } else if b["result"]["error"].as_str() == Some("entryNotFound") {
                                        classified = Some(None);
                                        break;
                                    }
                                }
                            }
                            Err(_) => {}
                        }
                        if attempt < 2 {
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                    }
                    (key_hex, classified)
                }
            })
            .buffer_unordered(16)
            .collect()
            .await;

    let mut results = Vec::with_capacity(fetched.len());
    for (key_hex, classified) in fetched {
        match classified {
            Some(c) => results.push((key_hex, c)),
            None => {
                if shadow_fetch_ok {
                    eprintln!("[ffi-shadow] #{seq}: fetch failed for {} — skipping shadow check", &key_hex[..16]);
                }
                shadow_fetch_ok = false;
            }
        }
    }
    (results, shadow_fetch_ok)
}

/// What the shadow root check needs, taken before the ledger lands: whether every changed object was read
/// (`ok`), the network's account hash, those objects as an overlay, and the hasher as it stood.
#[cfg(feature = "ffi")]
struct RootCheck {
    ok: bool,
    account_hash: String,
    overlay: crate::ffi_engine::LedgerOverlay,
    hasher: Option<Box<dyn std::any::Any + Send>>,
}

/// The libxrpl replay of ledger `seq` on `snap`, the pre-ledger state (None: every object over RPC), then the
/// shadow root check and the lockstep shadow when their inputs are complete. Blocking.
#[cfg(feature = "ffi")]
#[allow(clippy::too_many_arguments)]
fn ffi_replay(
    v: &crate::ffi_verifier::FfiVerifier,
    seq: u32,
    tx_blobs: &[Vec<u8>],
    hdr: &LedgerHeader,
    snap: Option<&crate::ffi_engine::OwnedSnapshot>,
    (expected, expected_mut, parents): &Expected,
    root: RootCheck,
    lockstep_shadow: bool,
) -> crate::ffi_engine::LedgerOverlay {
    let overlay = match snap {
        Some(snap) => v.verify_ledger_with_snapshot(
            seq, tx_blobs,
            hdr.parent_hash, hdr.parent_close_time, hdr.close_resolution, hdr.total_drops,
            Some(snap),
            expected.as_ref(),
            expected_mut.as_ref(),
            parents.as_ref(),
        ),
        None => v.verify_ledger(
            seq, tx_blobs,
            hdr.parent_hash, hdr.parent_close_time, hdr.close_resolution, hdr.total_drops,
            expected.as_ref(),
            expected_mut.as_ref(),
            parents.as_ref(),
        ),
    };
    let RootCheck { ok: shadow_ok, account_hash: shadow_ah, overlay: shadow_overlay, hasher: hasher_snap } = root;
    if shadow_ok && !shadow_ah.is_empty() && !shadow_overlay.is_empty() {
        if let Some(hs) = hasher_snap {
            let our_root = v.check_shadow_hash(hs, &shadow_overlay, &shadow_ah);
            let matched = our_root
                .map(hex::encode_upper)
                .is_some_and(|h| h.eq_ignore_ascii_case(&shadow_ah));
            if !matched {
                dump_overlay_diff(seq, &overlay, &shadow_overlay);
            }
            // VALAUDIT lockstep M1 (shadow-only): recompute the full
            // ledger_hash from our state root + header, compare to network.
            if lockstep_shadow {
                if let Some(our_acct) = our_root {
                    let out = crate::lockstep::evaluate_ledger(
                        seq, hdr.total_drops, &hdr.parent_hash, &hdr.transaction_hash,
                        &our_acct, hdr.parent_close_time, hdr.close_time,
                        hdr.close_resolution, hdr.close_flags, &hdr.ledger_hash,
                    );
                    lockstep_meter().record(out.matched);
                    if !out.matched {
                        eprintln!("[lockstep] #{seq} MISMATCH ours={} network={}",
                            hex::encode(&out.our_ledger_hash[..8]), hex::encode(&hdr.ledger_hash[..8]));
                    }
                }
            }
        }
    }
    overlay
}

/// Phase B (2026-12-04): one libxrpl compare, handed over by the ledger loop. All of it was taken before the
/// ledger landed: the snapshot and the hasher are the parent's.
#[cfg(feature = "ffi")]
struct LateJob {
    verifier: FfiVerifierHandle,
    seq: u32,
    hdr: LedgerHeader,
    /// From peers: the ledger's transactions, the pseudo-transactions left out.
    blobs: Option<Vec<Vec<u8>>>,
    /// From .39: their fetch, started beside the metadata's.
    fetching: Option<tokio::task::JoinHandle<Vec<Vec<u8>>>>,
    expected: Expected,
    snap: crate::ffi_engine::OwnedSnapshot,
    /// From .39 only, the shadow root check: the endpoint, the changed and deleted keys, the network's account
    /// hash and the hasher. From peers there is none (it reads .39).
    rpc: Option<RippledClient>,
    keys: Vec<String>,
    deleted: HashSet<String>,
    account_hash: String,
    hasher: Option<Box<dyn std::any::Any + Send>>,
    lockstep_shadow: bool,
}

/// Phase B (2026-12-04): run `job` beside the ledger loop. The reads (the blobs from .39 and the root check's
/// objects) answer to LATE_COMPARE_LIMIT; then the replay, and the entries its keys held before the ledger, for
/// the mirror's compare. A ledger with nothing to replay comes back with no overlay, uncompared, as it was in-line.
#[cfg(feature = "ffi")]
async fn run_late_compare(job: LateJob, slot: SlotGuard<Option<crate::native_shadow::LateOverlay>>) {
    let LateJob { verifier, seq, hdr, blobs, fetching, expected, snap, rpc, keys, deleted, account_hash, hasher, lockstep_shadow } = job;
    let t0 = std::time::Instant::now();
    let reads = async move {
        let tx_blobs = match (blobs, fetching, rpc.as_ref()) {
            (Some(b), _, _) => b,
            (None, Some(h), _) => h.await.unwrap_or_default(),
            (None, None, Some(rpc)) => fetch_ledger_tx_blobs(rpc, seq).await,
            (None, None, None) => Vec::new(),
        };
        let (objects, ok) = match rpc.as_ref() {
            Some(rpc) if !tx_blobs.is_empty() => fetch_root_check_objects(rpc, seq, keys).await,
            _ => (Vec::new(), false),
        };
        let root = RootCheck { ok, account_hash, overlay: build_shadow_overlay(&objects, &deleted), hasher };
        (tx_blobs, root)
    };
    compare_beside(seq, slot, LATE_COMPARE_LIMIT, reads, move |(tx_blobs, root): (Vec<Vec<u8>>, RootCheck)| {
        if tx_blobs.is_empty() {
            return Ok(None);
        }
        let overlay = ffi_replay(&verifier, seq, &tx_blobs, &hdr, Some(&snap), &expected, root, lockstep_shadow);
        let before = crate::native_shadow::entries_before(&snap, overlay.keys())
            .map_err(|e| format!("its pre-ledger entries could not be read ({e})"))?;
        let stats = verifier.shared_stats();
        let mut s = stats.lock();
        s.compare_last_seq = seq;
        s.compare_last_ms = t0.elapsed().as_millis() as u64;
        Ok(Some(crate::native_shadow::LateOverlay { seq, overlay, before }))
    })
    .await;
}

/// Ledger header fields needed by FFI apply.
#[derive(Debug, Clone, Default)]
pub struct LedgerHeader {
    pub parent_hash: [u8; 32],
    pub parent_close_time: u32,
    pub total_drops: u64,
    /// The ledger's transaction-tree root (Merkle commitment to the exact tx set).
    /// Used by the tx-set completeness gate to detect incomplete RPC pulls.
    pub transaction_hash: [u8; 32],
    /// VALAUDIT lockstep M1: remaining inputs to compute_ledger_hash.
    pub close_time: u32,
    pub close_resolution: u8,
    pub close_flags: u8,
    pub ledger_hash: [u8; 32],
}

async fn fetch_ledger_metadata(
    rpc: &RippledClient, seq: u32,
    modified: &mut HashSet<String>, deleted: &mut HashSet<String>,
    tx_count: &mut u32,
) -> Result<(Vec<serde_json::Value>, LedgerHeader, i64), String> {
    let body = rpc.call("ledger", serde_json::json!({"ledger_index": seq, "transactions": true, "expand": true, "binary": false})).await?;
    // Trust gate (2026-08-26 halt): a desynced upstream answers with
    // non-validated views; writing state from one costs a wipe+resync.
    // Err here lands in the existing retry/break-batch machinery, so ws-sync
    // HOLDS POSITION until the upstream is validated again.
    if body["result"]["validated"].as_bool() != Some(true) {
        return Err(format!("ledger {seq} response not validated (upstream desynced?)"));
    }
    let ledger = &body["result"]["ledger"];
    let txs = ledger["transactions"].as_array()
        .ok_or("no transactions")?;

    // Extract header fields needed for FFI apply
    let parent_hash = ledger["parent_hash"].as_str()
        .and_then(|s| hex::decode(s).ok())
        .and_then(|b| {
            if b.len() == 32 {
                let mut a = [0u8; 32];
                a.copy_from_slice(&b);
                Some(a)
            } else {
                None
            }
        })
        .unwrap_or([0u8; 32]);
    let parent_close_time = ledger["parent_close_time"].as_u64().unwrap_or(0) as u32;
    let total_drops = ledger["total_coins"].as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0u64);
    let transaction_hash = ledger["transaction_hash"].as_str()
        .and_then(|s| hex::decode(s).ok())
        .and_then(|b| {
            if b.len() == 32 {
                let mut a = [0u8; 32];
                a.copy_from_slice(&b);
                Some(a)
            } else {
                None
            }
        })
        .unwrap_or([0u8; 32]);
    let close_time = ledger["close_time"].as_u64().unwrap_or(0) as u32;
    let close_resolution = ledger["close_time_resolution"].as_u64().unwrap_or(0) as u8;
    let close_flags = ledger["close_flags"].as_u64().unwrap_or(0) as u8;
    let ledger_hash = ledger["ledger_hash"].as_str()
        .and_then(|s| hex::decode(s).ok())
        .and_then(|b| if b.len() == 32 { let mut a = [0u8; 32]; a.copy_from_slice(&b); Some(a) } else { None })
        .unwrap_or([0u8; 32]);
    let header = LedgerHeader { parent_hash, parent_close_time, total_drops, transaction_hash, close_time, close_resolution, close_flags, ledger_hash };

    // Sort by TransactionIndex (execution order) — array order can differ!
    let mut sorted_txs: Vec<serde_json::Value> = txs.iter().cloned().collect();
    sorted_txs.sort_by_key(|tx| {
        let meta = if tx["meta"].is_object() { &tx["meta"] }
            else if tx["metaData"].is_object() { &tx["metaData"] }
            else { return 0u64; };
        meta["TransactionIndex"].as_u64().unwrap_or(0)
    });

    let mut wallet_delta: i64 = 0;
    for tx in &sorted_txs {
        extract_affected_nodes(tx, modified, deleted);
        wallet_delta += count_wallet_delta(tx);
        *tx_count += 1;
    }
    Ok((sorted_txs, header, wallet_delta))
}

/// How many ledgers behind the newest one the libxrpl (FFI) compare still runs; further back it is skipped so the
/// loop can catch up.
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
fn ffi_catchup_budget(native_writer: bool, shadow_active: bool) -> u32 {
    // Under the native writer (Phase B) the compare decides nothing: the mirror follows what ws-sync writes. Its
    // 3 s wait sat inside the ledger loop, so past the edge it only held the loop back (2026-11-18). Since
    // 2026-12-04 it runs beside the loop, and only with nothing behind it (compare_at_tip).
    if native_writer { 0 } else if shadow_active { 200 } else { 25 }
}

/// Phase B (2026-12-04): whether ledger `seq` gets the libxrpl compare at all: only with nothing behind it. Not
/// with a backlog in this batch (`closed`, the newest ledger the batch runs to), and not once a newer ledger is
/// known validated (`live_edge`: .39's, or from peers our own quorum's; 0 while unknown): catching up wants every
/// core, and a compare taken mid-burst only lengthens the burst. And only once the parent has landed (`synced`):
/// the replay reads the pre-ledger state from a snapshot of state.rocks, and the late judge reads from that same
/// snapshot what the mirror held, so it must be the parent's exactly.
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
fn compare_at_tip(seq: u32, closed: u32, live_edge: u32, synced: u32) -> bool {
    closed <= seq && live_edge <= seq && synced.checked_add(1) == Some(seq)
}

/// Phase B (2026-12-04): how long a compare beside the loop may take. Its reads stop there (a stalled endpoint
/// costs that compare, nothing more); the replay cannot be stopped, and keeps the slot until it ends.
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
const LATE_COMPARE_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Phase B (2026-12-04): the one place a libxrpl compare runs beside the ledger loop. A ledger whose compare
/// would start while the last one still runs, or while its result waits for the loop, goes uncompared. The slot
/// frees only when the loop takes that result (`take_done`), so a compare is always judged before the next one's
/// apply is kept.
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
struct CompareSlot<T>(parking_lot::Mutex<SlotState<T>>);

#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
enum SlotState<T> {
    Free,
    Running,
    Done(u32, Result<T, String>),
}

#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
impl<T> CompareSlot<T> {
    fn new() -> Arc<Self> {
        Arc::new(Self(parking_lot::Mutex::new(SlotState::Free)))
    }

    /// The slot, for ledger `seq`'s compare; None while another runs or its result waits.
    fn try_begin(self: &Arc<Self>, seq: u32) -> Option<SlotGuard<T>> {
        let mut state = self.0.lock();
        if !matches!(*state, SlotState::Free) {
            return None;
        }
        *state = SlotState::Running;
        Some(SlotGuard { slot: Some(Arc::clone(self)), seq })
    }

    /// The compare that has ended: its ledger and result. The slot is free again.
    fn take_done(&self) -> Option<(u32, Result<T, String>)> {
        let mut state = self.0.lock();
        match std::mem::replace(&mut *state, SlotState::Free) {
            SlotState::Done(seq, result) => Some((seq, result)),
            running_or_free => {
                *state = running_or_free;
                None
            }
        }
    }
}

/// A running compare's hold on the slot. `finish` posts its result. Dropped without one (its replay panicked,
/// its task is gone), it posts why, so a compare that has ended never keeps the slot.
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
struct SlotGuard<T> {
    slot: Option<Arc<CompareSlot<T>>>,
    seq: u32,
}

#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
impl<T> SlotGuard<T> {
    fn finish(mut self, result: Result<T, String>) {
        if let Some(slot) = self.slot.take() {
            *slot.0.lock() = SlotState::Done(self.seq, result);
        }
    }
}

impl<T> Drop for SlotGuard<T> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            let why = if std::thread::panicking() { "its replay panicked" } else { "it ended with no result" };
            *slot.0.lock() = SlotState::Done(self.seq, Err(why.to_string()));
        }
    }
}

/// Phase B (2026-12-04): one compare, run beside the ledger loop (which spawns this and waits on none of it) on
/// the slot `slot` holds. `reads`, its fetches, can be stopped: they answer to `limit`, and past it the compare
/// ends there. `replay` runs on the blocking pool holding the slot, which it keeps until it really ends (a libxrpl
/// replay cannot be stopped); it is waited on only for what is left of `limit`, to say so.
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
async fn compare_beside<R, T>(
    seq: u32,
    slot: SlotGuard<T>,
    limit: std::time::Duration,
    reads: impl std::future::Future<Output = R>,
    replay: impl FnOnce(R) -> Result<T, String> + Send + 'static,
) where
    R: Send + 'static,
    T: Send + 'static,
{
    let t0 = std::time::Instant::now();
    let Ok(read) = tokio::time::timeout(limit, reads).await else {
        slot.finish(Err(format!("its reads took over {limit:?}")));
        return;
    };
    let task = tokio::task::spawn_blocking(move || {
        let result = replay(read);
        slot.finish(result);
    });
    match tokio::time::timeout(limit.saturating_sub(t0.elapsed()), task).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("[native-writer] FFI compare for #{seq}: the replay failed ({e})"),
        Err(_) => eprintln!("[native-writer] FFI compare for #{seq} still running after {limit:?} — the next waits until it ends"),
    }
}

/// Whether the tx-set gate reads this ledger's `(tx, meta)` pairs. Our own transaction tree (and so our own hash,
/// and under 5a our signature) is checked against these pairs, so a ledger without them goes unsigned.
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
fn gate_reads_pairs(from_peers: bool, lag: u32) -> bool {
    // From peers the pairs came with the ledger. Over RPC they cost a request, kept to the edge.
    from_peers || lag <= 25
}

/// A network-generated pseudo-tx (EnableAmendment, SetFee, UNLModify): no signature, and the FFI leg skips it. Its blob
/// opens with sfTransactionType (0x12) and the type as a u16.
#[cfg(feature = "ffi")]
fn is_pseudo_tx_blob(bytes: &[u8]) -> bool {
    const PSEUDO_TX_TYPES: [u16; 3] = [100, 101, 102]; // EnableAmendment, SetFee, UNLModify
    bytes.len() >= 3 && bytes[0] == 0x12 && PSEUDO_TX_TYPES.contains(&u16::from_be_bytes([bytes[1], bytes[2]]))
}

/// Whether a ledger's transactions (expanded JSON, pseudo-transactions included) hold an EnableAmendment: the one
/// transaction that rewrites the Amendments object (Change::applyAmendment). Its majority-gained and majority-lost
/// forms rewrite the object's Majorities and leave the enabled list alone; they count too, which costs the libxrpl
/// leg one spare read and never a missed change.
#[cfg(feature = "ffi")]
fn carries_amendment_change(sorted_txs: &[serde_json::Value]) -> bool {
    sorted_txs.iter().any(|tx| tx["TransactionType"].as_str() == Some("EnableAmendment"))
}

/// Fetch binary tx_blobs for every tx in the ledger, sorted by TransactionIndex.
/// Used only when FFI verification is enabled — adds one extra RPC per ledger.
/// Returns an empty Vec on error (FFI verification skipped for this ledger).
#[cfg(feature = "ffi")]
async fn fetch_ledger_tx_blobs(rpc: &RippledClient, seq: u32) -> Vec<Vec<u8>> {
    let body = match rpc.call(
        "ledger",
        serde_json::json!({"ledger_index": seq, "transactions": true, "expand": true, "binary": true}),
    ).await {
        Ok(b) => b,
        Err(_) => return Vec::new(),
    };
    // FOREIGN-RESPONSE GUARD (2026-08-26): the shadow-verify leg once applied a
    // neighboring ledger's whole tx set — the RPC (via lgrNotFound failover)
    // answered with a ledger other than the one requested, its metas didn't
    // parse, every sort key degraded to u32::MAX, and the blobs fed libxrpl in
    // txid order (739 phantom seq-divergences across 6 burst ledgers). The
    // contract now: the response must BE closed ledger `seq`, and every real
    // tx's meta must yield a TransactionIndex — otherwise the whole fetch is
    // discarded and the shadow check is skipped for this ledger (the
    // documented degraded mode; never feed libxrpl an unverified set).
    // NB: rippled puts ledger_index at result level (result.ledger.ledger_index
    // is absent in binary mode — the first cut of this guard read the wrong
    // location and discarded every fetch). Require BOTH the right sequence and
    // validated=true: a desynced upstream serves non-validated views.
    let res = &body["result"];
    let got_seq = res["ledger_index"]
        .as_u64()
        .or_else(|| res["ledger_index"].as_str().and_then(|s| s.parse().ok()))
        .or_else(|| res["ledger"]["ledger_index"].as_u64())
        .or_else(|| res["ledger"]["ledger_index"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0);
    if got_seq != seq as u64 || res["validated"].as_bool() != Some(true) {
        eprintln!(
            "[ws-sync] tx_blobs #{seq}: response is ledger {got_seq} (validated={}) — discarding foreign fetch",
            res["validated"]
        );
        return Vec::new();
    }
    let empty = Vec::new();
    let txs = body["result"]["ledger"]["transactions"].as_array().unwrap_or(&empty);
    // Pair each blob with its TransactionIndex extracted from the meta blob.
    // Meta prefix: sfTransactionIndex = 0x20 0x1C + u32 big-endian.
    let mut ordered: Vec<(u32, Vec<u8>)> = Vec::with_capacity(txs.len());
    for tx in txs.iter() {
        let tx_blob_hex = tx["tx_blob"].as_str().or_else(|| tx.as_str());
        let Some(hex_str) = tx_blob_hex else { continue; };
        let Ok(bytes) = hex::decode(hex_str) else { continue; };
        if is_pseudo_tx_blob(&bytes) { continue; }
        let meta_hex = tx["meta"].as_str().or_else(|| tx["metaData"].as_str()).unwrap_or("");
        let idx = if meta_hex.len() >= 12 {
            let meta_bytes = hex::decode(&meta_hex[..12]).unwrap_or_default();
            if meta_bytes.len() >= 6 && meta_bytes[0] == 0x20 && meta_bytes[1] == 0x1C {
                u32::from_be_bytes([meta_bytes[2], meta_bytes[3], meta_bytes[4], meta_bytes[5]])
            } else {
                u32::MAX
            }
        } else {
            u32::MAX
        };
        if idx == u32::MAX {
            // No parseable TransactionIndex ⇒ not a closed-ledger meta (open or
            // foreign ledger). One bad meta invalidates the whole set — the sort
            // would silently degrade to array order. Discard; shadow check skips.
            eprintln!("[ws-sync] tx_blobs #{seq}: meta without leading sfTransactionIndex — discarding fetch");
            return Vec::new();
        }
        ordered.push((idx, bytes));
    }
    ordered.sort_by_key(|(i, _)| *i);
    ordered.into_iter().map(|(_, b)| b).collect()
}

/// Tx-set completeness gate mode (env `XRPL_WSSYNC_TXGATE`, default shadow).
#[cfg(feature = "ffi")]
#[derive(PartialEq, Eq, Clone, Copy)]
enum TxGate {
    Off,
    Shadow,
    Enforce,
}

/// Read the gate mode fresh each ledger so shadow->enforce needs no restart.
#[cfg(feature = "ffi")]
fn txgate_mode() -> TxGate {
    match std::env::var("XRPL_WSSYNC_TXGATE").ok().as_deref() {
        Some("off") => TxGate::Off,
        Some("enforce") => TxGate::Enforce,
        _ => TxGate::Shadow,
    }
}

/// Ledgers whose pulled tx set verified complete vs. the header transaction_hash.
#[cfg(feature = "ffi")]
pub static TXGATE_VERIFIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Ledgers where the pulled tx set was detected incomplete (re-driven in enforce).
#[cfg(feature = "ffi")]
pub static TXGATE_INCOMPLETE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Fetch ALL `(tx_blob, meta_blob)` pairs for a ledger, unfiltered — including
/// pseudo-txs (SetFee / EnableAmendment / UNLModify), which ARE part of the
/// transaction tree and contribute to the header transaction_hash. Distinct from
/// `fetch_ledger_tx_blobs`, which drops pseudo-txs for FFI signature verification.
/// Empty Vec on error (gate skipped for this ledger). Order is irrelevant — the
/// transaction SHAMap is keyed by txid.
#[cfg(feature = "ffi")]
async fn fetch_ledger_tx_meta_all(rpc: &RippledClient, seq: u32) -> Vec<(Vec<u8>, Vec<u8>)> {
    let body = match rpc
        .call(
            "ledger",
            serde_json::json!({"ledger_index": seq, "transactions": true, "expand": true, "binary": true}),
        )
        .await
    {
        Ok(b) => b,
        Err(_) => return Vec::new(),
    };
    let empty = Vec::new();
    let txs = body["result"]["ledger"]["transactions"]
        .as_array()
        .unwrap_or(&empty);
    let mut out: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(txs.len());
    for tx in txs.iter() {
        let (Some(tx_hex), Some(meta_hex)) = (tx["tx_blob"].as_str(), tx["meta"].as_str()) else {
            continue;
        };
        let (Ok(tx_b), Ok(meta_b)) = (hex::decode(tx_hex), hex::decode(meta_hex)) else {
            continue;
        };
        out.push((tx_b, meta_b));
    }
    out
}

/// What `process_ledger` wrote, for the native writer's mirror (Stage 4 Phase B).
#[derive(Default)]
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
struct LedgerWrite {
    /// Collect `written` (off unless the native writer needs it).
    keep: bool,
    /// The overlay is our engine's proposal. A hash failure is then rolled back
    /// QUIETLY — no strike, no reset of the signing streak, no sync-log or history
    /// entry — and the caller redoes the same ledger from the network's bytes. The
    /// state stays verified for every ledger, so the signing gate stays honest.
    trial: bool,
    /// Every key the landed batch put (Some) or deleted (None).
    written: std::collections::HashMap<[u8; 32], Option<Vec<u8>>>,
    /// The batch was written, failed the state hash, and was rolled back.
    mismatched: bool,
}

async fn process_ledger(
    rpc: Option<&RippledClient>,
    db: &Arc<rocksdb::DB>,
    hash_comp: &Arc<crate::state_hash::StateHashComputer>,
    seq: u32,
    modified: &HashSet<String>,
    deleted: &HashSet<String>,
    account_hash: &str,
    tx_count: u32,
    compute_hash: bool,
    history: &Option<Arc<parking_lot::Mutex<crate::history::HistoryStore>>>,
    #[cfg(feature = "ffi")] ffi_overlay: Option<crate::ffi_engine::LedgerOverlay>,
    watchdog_live_edge: &Arc<AtomicU32>,
    landed: &mut LedgerWrite,
) -> bool {
    let ledger_start = std::time::Instant::now();
    // Lag breadcrumb: if the live-edge poller says we're already behind,
    // emit per-stage timings for THIS ledger. Captures the conditions
    // preceding a 51-ledger watchdog spike.
    let live_now = watchdog_live_edge.load(Ordering::Acquire);
    let lag_at_start = if live_now > seq { live_now - seq } else { 0 };
    let lag_breadcrumb = lag_at_start > LAG_BREADCRUMB_THRESHOLD;

    // 2026-07-15 #105612802: never write state we cannot verify. When the
    // caller's fetch_account_hash failed (empty), the old code committed the
    // batch anyway, skipped the whole verify block, and fell through to
    // `false` — so ws-sync held position with the write already in
    // state.rocks, and the re-drive replayed the ledger onto its own effects
    // (53 false tefPAST_SEQ/tefBAD_LEDGER entries in divergences.jsonl from
    // the FFI verify lane). Holding WITHOUT writing lets the next
    // ledgerClosed re-drive fetch the account_hash again and verify normally.
    if compute_hash && account_hash.is_empty() {
        eprintln!("[ws-sync] Ledger #{seq}: network account_hash unavailable — holding position, nothing written");
        return false;
    }

    // Stage 3: when ffi_overlay is supplied (caller has XRPL_FFI_STAGE3=1), the
    // FFI mutation overlay is the authoritative source for mutated SLEs. Only
    // keys NOT covered by libxrpl (the 5 protocol singletons mutated by
    // pseudo-txs, which apply_ledger_in_order filters out) fall back to RPC.
    // Stage 4 Phase B passes the native overlay here instead (same contract:
    // singletons left out, so they come from RPC).
    let mut fetched_data: Vec<([u8; 32], Vec<u8>)> = Vec::new();
    let mut failed = 0u32;
    let mut stage3_used = false;
    #[cfg(feature = "ffi")]
    let mut stage3_overlay_keys: HashSet<[u8; 32]> = HashSet::new();

    #[cfg(feature = "ffi")]
    if let Some(overlay) = ffi_overlay {
        stage3_used = true;
        fetched_data.reserve(overlay.len() + 8);
        for (key, val) in &overlay {
            stage3_overlay_keys.insert(*key);
            match val {
                Some(data) => fetched_data.push((*key, data.clone())),
                None => fetched_data.push((*key, Vec::new())),
            }
        }
        // Fetch keys in modified ∪ deleted that aren't in the overlay
        // (the 5 protocol singletons mutated by pseudo-txs).
        for index_hex in modified.iter().chain(deleted.iter()) {
            let kb = match hex::decode(index_hex) {
                Ok(b) if b.len() == 32 => b,
                _ => continue,
            };
            let mut k = [0u8; 32];
            k.copy_from_slice(&kb);
            if stage3_overlay_keys.contains(&k) { continue; }
            // From peers (no RPC): the overlay holds every object that changed. A system object it leaves out did
            // not change; anything else missing is a failure, and the ledger is held.
            let Some(rpc) = rpc else {
                if !singleton_hex(seq).contains(&index_hex.to_uppercase()) {
                    failed += 1;
                }
                continue;
            };
            let mut got = false;
            for attempt in 0..3u32 {
                let resp = rpc.client.post(rpc.rpc_url())
                    .json(&serde_json::json!({
                        "method": "ledger_entry",
                        "params": [{"index": index_hex, "binary": true, "ledger_index": seq}]
                    }))
                    .send().await;
                if let Ok(r) = resp {
                    if let Ok(body) = r.json::<serde_json::Value>().await {
                        // Trust gate: only validated views (2026-08-26 halt).
                        if body["result"]["validated"].as_bool() == Some(true) {
                            if let Some(data_hex) = body["result"]["node_binary"].as_str() {
                                if let Ok(data) = hex::decode(data_hex) {
                                    fetched_data.push((k, data));
                                    got = true;
                                    break;
                                }
                            }
                            if body["result"]["error"].as_str() == Some("entryNotFound") {
                                fetched_data.push((k, Vec::new()));
                                got = true;
                                break;
                            }
                        }
                    }
                }
                if attempt < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
            if !got { failed += 1; }
        }
    }

    if !stage3_used {
        let Some(rpc) = rpc else {
            eprintln!("[ws-sync] Ledger #{seq}: no bytes to write (peer source, no overlay) — holding position");
            return false;
        };
        // Fetch all modified objects in parallel — 64 concurrent requests max.
        // Previous sequential approach: 500 objs × 3ms = 1.5s
        // Parallel with 64 concurrent: ~50ms
        let semaphore = Arc::new(tokio::sync::Semaphore::new(64));
        let rpc_url = rpc.rpc_url().to_string();
        let client = rpc.client.clone();

        let fetch_futures: Vec<_> = modified.iter().map(|index_hex| {
            let sem = semaphore.clone();
            let client = client.clone();
            let url = rpc_url.clone();
            let index_hex = index_hex.clone();
            async move {
                let _permit = sem.acquire().await.ok()?;
                for attempt in 0..3u32 {
                    let resp = client.post(&url)
                        .json(&serde_json::json!({
                            "method": "ledger_entry",
                            "params": [{"index": &index_hex, "binary": true, "ledger_index": seq}]
                        }))
                        .send().await;

                    if let Ok(r) = resp {
                        if let Ok(body) = r.json::<serde_json::Value>().await {
                            let resp_seq = body["result"]["ledger_index"].as_u64().unwrap_or(0) as u32;
                            if (resp_seq != 0 && resp_seq != seq)
                                || body["result"]["validated"].as_bool() != Some(true)
                            {
                                // wrong ledger OR non-validated view (desynced
                                // upstream, 2026-08-26 halt) — retry, then fail
                                if attempt < 2 { continue; }
                                return None;
                            }
                            if let Some(data_hex) = body["result"]["node_binary"].as_str() {
                                if let Ok(data) = hex::decode(data_hex) {
                                    if let Ok(kb) = hex::decode(&index_hex) {
                                        if kb.len() == 32 {
                                            let mut key = [0u8; 32];
                                            key.copy_from_slice(&kb);
                                            return Some((key, data));
                                        }
                                    }
                                }
                            }
                            if body["result"]["error"].as_str() == Some("entryNotFound") {
                                if let Ok(kb) = hex::decode(&index_hex) {
                                    if kb.len() == 32 {
                                        let mut key = [0u8; 32];
                                        key.copy_from_slice(&kb);
                                        return Some((key, Vec::new()));
                                    }
                                }
                            }
                        }
                    }
                    if attempt < 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
                None
            }
        }).collect();

        let results = futures_util::future::join_all(fetch_futures).await;
        fetched_data.reserve(results.len());
        for r in results {
            match r {
                Some(pair) => fetched_data.push(pair),
                None => failed += 1,
            }
        }
    }

    if failed > 0 {
        eprintln!("[ws-sync] Ledger #{seq}: {failed} fetch failures — ABORTING write to prevent state corruption");
        hash_comp.invalidate_tree();
        return false;
    }
    let fetch_ms = ledger_start.elapsed().as_millis() as u64;

    // Atomic write to RocksDB
    let mut batch = rocksdb::WriteBatch::default();
    let mut keys: Vec<Hash256> = Vec::new();

    landed.written.clear();
    for (key, data) in &fetched_data {
        if data.is_empty() {
            // entryNotFound on both local + public — delete stale entry
            batch.delete(key);
        } else {
            batch.put(key, data);
        }
        keys.push(Hash256(*key));
        if landed.keep {
            landed.written.insert(*key, (!data.is_empty()).then(|| data.clone()));
        }
    }
    if !stage3_used {
        for index_hex in deleted {
            if let Ok(kb) = hex::decode(index_hex) {
                if kb.len() == 32 {
                    batch.delete(&kb);
                    let mut k = Hash256([0u8; 32]);
                    k.0.copy_from_slice(&kb);
                    keys.push(k);
                    if landed.keep {
                        landed.written.insert(k.0, None);
                    }
                }
            }
        }
    }

    // PART 2: Write-after-verify. Before committing the batch to state.rocks,
    // pre-read the OLD values for every touched key so we can roll back
    // atomically if the post-write hash doesn't match the network's
    // account_hash. Prevents state.rocks corruption from ever landing.
    // Cost: one snapshot.get() per touched key (~280 misses × 2.4μs = ~700μs
    // per ledger on the happy path, well under the 3.5s ledger interval).
    let pre_snapshot = db.snapshot();
    let mut undo_pairs: Vec<(Hash256, Option<Vec<u8>>)> = Vec::with_capacity(keys.len());
    for key in &keys {
        let old = pre_snapshot.get(&key.0).ok().flatten();
        undo_pairs.push((*key, old));
    }
    drop(pre_snapshot);

    let write_t0 = std::time::Instant::now();
    // Capture `keys.len()` here — `keys` itself is moved into the spawn_blocking
    // closure below and can't be borrowed afterwards.
    let n_keys = keys.len();
    // Hydration consistency stamp: travels in the SAME atomic batch as the
    // ledger's writes, so no snapshot can ever see state and stamp disagree.
    // The shadow's hydrate() trusts this over the caller's belief — the
    // #106666210 stale-birth (mirror Balance 75825203 vs meta 1200000) is the
    // class this kills. Non-32-byte key: invisible to the hasher and to the
    // hydrate scan by their len==32 filters.
    batch.put(b"meta:last_seq", seq.to_le_bytes());
    if let Err(e) = db.write(batch) {
        eprintln!("[ws-sync] Ledger #{seq}: DB write failed: {e}");
        return false;
    }
    let write_ms = write_t0.elapsed().as_millis() as u64;

    if compute_hash {
        // Run on blocking thread pool — keeps SSE feed + peers responsive during 2.5s hash
        let hc = hash_comp.clone();
        let d = db.clone();
        let hash_t0 = std::time::Instant::now();
        let hash_result = tokio::task::spawn_blocking(move || {
            hc.update_and_hash(&d, &keys)
        }).await.ok().flatten();
        let hash_ms_only = hash_t0.elapsed().as_millis() as u64;
        if let Some(root) = hash_result {
            let ours = hex::encode(root.0);
            if !account_hash.is_empty() {
                let matched = ours.to_uppercase() == account_hash.to_uppercase();
                if !matched && landed.trial {
                    // Our engine's bytes were wrong: undo them exactly as the mismatch path
                    // below does, then hand the ledger back for the network's bytes.
                    let undo_keys: Vec<Hash256> = undo_pairs.iter().map(|(k, _)| *k).collect();
                    let undo = undo_batch(&undo_pairs, seq);
                    if let Err(e) = db.write(undo) {
                        eprintln!("[ws-sync] #{seq}: FATAL — undo batch write failed: {e}. State.rocks is now in an unknown state. Halting.");
                        std::process::exit(1);
                    }
                    let hc_undo = hash_comp.clone();
                    let d_undo = db.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        hc_undo.update_only(&d_undo, &undo_keys);
                    }).await;
                    landed.mismatched = true;
                    eprintln!("[native-writer] #{seq}: our bytes hashed to {} vs the network's {} — ROLLED BACK ({} keys restored), redoing from the network's bytes",
                        &ours[..16], &account_hash[..16.min(account_hash.len())], undo_pairs.len());
                    return false;
                }
                hash_comp.set_network_hash(account_hash, seq);
                let round_time = ledger_start.elapsed().as_secs_f64();
                hash_comp.push_sync_log(crate::state_hash::SyncLogEntry {
                    seq, matched, txs: tx_count, objs: fetched_data.len() as u32,
                    time_secs: round_time, healed: false,
                });
                if let Some(ref hist) = history {
                    hist.lock().record(&crate::history::LedgerRound {
                        seq, matched, healed: false, txs: tx_count,
                        objs: fetched_data.len() as u32,
                        round_time_ms: (round_time * 1000.0) as u32,
                        compute_time_ms: 0, peers: 0,
                        timestamp: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
                    });
                }
                if matched {
                    let total_ms = ledger_start.elapsed().as_millis() as u64;
                    let hash_ms = total_ms.saturating_sub(fetch_ms);
                    // Reset mismatch streak on every clean ledger (Part 1).
                    MISMATCH_STREAK.store(0, Ordering::Relaxed);
                    // Warm restart: the ledger a clean stop can hand to the next process.
                    crate::sync_stop::SYNC_STOP.record_verified(seq, account_hash);
                    eprintln!("[ws-sync] #{seq}: MATCH ({tx_count} txs, {} objs) fetch={}ms hash+write={}ms total={}ms",
                        fetched_data.len(), fetch_ms, hash_ms, total_ms);
                    // Lag breadcrumb (Part 3): emit detailed per-stage timings
                    // when the live edge poller says we're already behind.
                    // Captures the conditions preceding a 51-ledger spike so
                    // we can root-cause drift instead of just detecting it.
                    if lag_breadcrumb {
                        eprintln!("[ws-sync] LAG_BREADCRUMB #{seq}: lag_at_start={lag_at_start} fetch={fetch_ms}ms write={write_ms}ms hash={hash_ms_only}ms total={total_ms}ms n_modified={} n_deleted={} n_keys={}",
                            modified.len(), deleted.len(), n_keys);
                    }
                } else {
                    // PART 2: roll back the batch we just wrote — restore the
                    // pre-write values via the undo_pairs we captured before
                    // db.write. Then re-update the hasher so its in-memory state
                    // matches the restored DB. State.rocks ends up exactly as it
                    // was before this ledger touched it.
                    let undo_keys: Vec<Hash256> = undo_pairs.iter().map(|(k, _)| *k).collect();
                    // The rollback returns the store to the pre-ledger state;
                    // the stamp travels back with it (`undo_batch`).
                    let undo = undo_batch(&undo_pairs, seq);
                    if let Err(e) = db.write(undo) {
                        eprintln!("[ws-sync] #{seq}: FATAL — undo batch write failed: {e}. State.rocks is now in an unknown state. Halting.");
                        std::process::exit(1);
                    }
                    // Re-update the hasher from the now-restored DB.
                    let hc_undo = hash_comp.clone();
                    let d_undo = db.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        hc_undo.update_only(&d_undo, &undo_keys);
                    }).await;
                    eprintln!("[ws-sync] #{seq}: MISMATCH ({tx_count} txs) ours={} network={} — ROLLED BACK ({} keys restored)",
                        &ours[..16], &account_hash[..16.min(account_hash.len())], undo_pairs.len());
                    // Lag breadcrumb on mismatch too — high signal.
                    if lag_breadcrumb {
                        eprintln!("[ws-sync] LAG_BREADCRUMB #{seq}: lag_at_start={lag_at_start} (MISMATCH) fetch={fetch_ms}ms write={write_ms}ms hash={hash_ms_only}ms n_modified={} n_deleted={} n_keys={}",
                            modified.len(), deleted.len(), n_keys);
                    }
                    landed.mismatched = true;
                    // PART 1: bump streak; hard-stop after MAX_MISMATCH_STREAK.
                    let streak = MISMATCH_STREAK.fetch_add(1, Ordering::Relaxed) + 1;
                    if streak >= MAX_MISMATCH_STREAK {
                        eprintln!("[ws-sync] FATAL: {streak} consecutive ws-sync MISMATCHes — refusing to continue. Operator must wipe state.rocks and resync. See feedback_wipe_resync_on_restart.");
                        // SEV-1 marker for log greppers + dashboards.
                        eprintln!("[SEV-1] ws-sync halt-on-mismatch tripped at #{seq}");
                        std::process::exit(1);
                    }
                    return false;
                    // --- unreachable retry+scan code below, kept for reference ---
                    #[allow(unreachable_code)]
                    let Some(rpc) = rpc else { return false };
                    #[allow(unreachable_code)]
                    let mut healed = false;
                    #[allow(unreachable_code)]
                    for retry in 0..2u32 {
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        let mut retry_batch = rocksdb::WriteBatch::default();
                        let mut retry_keys: Vec<Hash256> = Vec::new();
                        let mut retry_ok = true;

                        for index_hex in modified.iter().chain(deleted.iter()) {
                            let resp = rpc.client.post(rpc.rpc_url())
                                .json(&serde_json::json!({
                                    "method": "ledger_entry",
                                    "params": [{"index": index_hex, "binary": true, "ledger_index": seq}]
                                }))
                                .send().await;
                            if let Ok(r) = resp {
                                if let Ok(body) = r.json::<serde_json::Value>().await {
                                    // Trust gate: only validated views (2026-08-26 halt).
                                    if body["result"]["validated"].as_bool() != Some(true) {
                                        retry_ok = false;
                                        break;
                                    }
                                    if let Some(data_hex) = body["result"]["node_binary"].as_str() {
                                        if let (Ok(data), Ok(kb)) = (hex::decode(data_hex), hex::decode(index_hex)) {
                                            if kb.len() == 32 {
                                                let mut key = [0u8; 32];
                                                key.copy_from_slice(&kb);
                                                retry_batch.put(&key, &data);
                                                retry_keys.push(Hash256(key));
                                            }
                                        }
                                    } else if body["result"]["error"].as_str() == Some("entryNotFound") {
                                        if let Ok(kb) = hex::decode(index_hex) {
                                            if kb.len() == 32 {
                                                retry_batch.delete(&kb);
                                                let mut k = Hash256([0u8; 32]);
                                                k.0.copy_from_slice(&kb);
                                                retry_keys.push(k);
                                            }
                                        }
                                    } else {
                                        retry_ok = false;
                                        break;
                                    }
                                }
                            } else {
                                retry_ok = false;
                                break;
                            }
                        }

                        if !retry_ok || retry_keys.is_empty() { continue; }
                        if let Err(e) = db.write(retry_batch) {
                            eprintln!("[ws-sync] Retry DB write failed: {e}");
                        }

                        // Recompute hash with fresh data
                        let hc2 = hash_comp.clone(); let d2 = db.clone();
                        let root2 = tokio::task::spawn_blocking(move || {
                            hc2.update_and_hash(&d2, &retry_keys)
                        }).await.ok().flatten();
                        if let Some(root2) = root2 {
                            let ours2 = hex::encode(root2.0);
                            let matched2 = ours2.to_uppercase() == account_hash.to_uppercase();
                            hash_comp.set_network_hash(account_hash, seq);
                            if matched2 {
                                eprintln!("[ws-sync] #{seq}: HEALED on retry {} — re-fetch fixed it", retry + 1);
                                healed = true;
                                break;
                            } else {
                                eprintln!("[ws-sync] #{seq}: retry {} still mismatches ours={}", retry + 1, &ours2[..16]);
                            }
                        }
                    }

                    if !healed {
                        eprintln!("[ws-sync] #{seq}: MISMATCH persists — FULL SCAN starting...");
                        // Full scan: compare every key in ledger_data against our DB
                        let mut diag_marker: Option<String> = None;
                        let mut n_diff = 0u32;
                        let mut n_missing = 0u32;
                        let mut n_total = 0u64;
                        loop {
                            let mut p = serde_json::json!({"ledger_index":seq,"binary":true,"limit":2048});
                            if let Some(ref m) = diag_marker { p["marker"] = serde_json::Value::String(m.clone()); }
                            let Ok(r) = rpc.client.post(rpc.rpc_url())
                                .json(&serde_json::json!({"method":"ledger_data","params":[p]}))
                                .send().await else { break };
                            let Ok(body) = r.json::<serde_json::Value>().await else { break };
                            if let Some(objs) = body["result"]["state"].as_array() {
                                for obj in objs {
                                    if let (Some(idx), Some(net_data)) = (obj["index"].as_str(), obj["data"].as_str()) {
                                        if let Ok(kb) = hex::decode(idx) {
                                            if kb.len() == 32 {
                                                n_total += 1;
                                                match db.get(&kb) {
                                                    Ok(Some(ours)) => {
                                                        if let Ok(nd) = hex::decode(net_data) {
                                                            if ours.as_ref() as &[u8] != nd.as_slice() {
                                                                n_diff += 1;
                                                                if n_diff <= 5 {
                                                                    eprintln!("[ws-sync] DIFF {} ours={}b net={}b", idx, ours.len(), nd.len());
                                                                }
                                                            }
                                                        }
                                                    }
                                                    Ok(None) => {
                                                        n_missing += 1;
                                                        if n_missing <= 5 { eprintln!("[ws-sync] MISSING {}", idx); }
                                                    }
                                                    Err(_) => {}
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            diag_marker = body["result"]["marker"].as_str().map(String::from);
                            if diag_marker.is_none() { break; }
                            if n_total % 2_000_000 < 2048 {
                                eprintln!("[ws-sync] SCAN {n_total}... ({n_diff} diff, {n_missing} missing)");
                            }
                        }
                        // Also count extra keys in our DB
                        let snap = db.snapshot();
                        let our_count = snap.iterator(rocksdb::IteratorMode::Start)
                            .filter(|i| i.as_ref().map(|(k,_)| k.len() == 32).unwrap_or(false))
                            .count() as u64;
                        let extra = our_count.saturating_sub(n_total);
                        eprintln!("[ws-sync] SCAN DONE: net={n_total} ours={our_count} extra={extra} | {n_diff} diff, {n_missing} missing");
                        // Only run full scan once — subsequent mismatches just log
                        // (the scan takes ~5min and blocks sync)
                    }
                    if healed {
                        let heal_time = ledger_start.elapsed().as_secs_f64();
                        hash_comp.push_sync_log(crate::state_hash::SyncLogEntry {
                            seq, matched: true, txs: tx_count, objs: fetched_data.len() as u32,
                            time_secs: heal_time, healed: true,
                        });
                        if let Some(ref hist) = history {
                            hist.lock().record(&crate::history::LedgerRound {
                                seq, matched: true, healed: true, txs: tx_count,
                                objs: fetched_data.len() as u32,
                                round_time_ms: (heal_time * 1000.0) as u32,
                                compute_time_ms: 0, peers: 0,
                                timestamp: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
                            });
                        }
                    }
                    return healed;
                }
                return matched;
            }
        } else {
            // 2026-07-15 #105612802 family: the batch is already committed
            // but the hash task produced no root to verify it against (join
            // failure). Roll back exactly like the MISMATCH path so "hold"
            // always means "state untouched" — a kept-but-unverified write
            // makes the re-drive replay the ledger onto its own effects
            // (false tef* divergence burst from the FFI verify lane).
            let undo = undo_batch(&undo_pairs, seq);
            if let Err(e) = db.write(undo) {
                eprintln!("[ws-sync] #{seq}: FATAL — undo batch write failed: {e}. State.rocks is now in an unknown state. Halting.");
                std::process::exit(1);
            }
            // The hasher's relationship to the restored DB is unknown here —
            // invalidate and let the next round rebuild from RocksDB.
            hash_comp.invalidate_tree();
            eprintln!(
                "[ws-sync] #{seq}: no hash root after write — ROLLED BACK ({} keys restored), holding position",
                undo_pairs.len()
            );
        }
    } else {
        // Fast path: update the live hasher (so a later hash check in
        // steady-state finds it up-to-date) without recomputing the root.
        // Then merge into the persistent leaf_cache for restart caching.
        hash_comp.update_only(db, &keys);
        use xrpl_ledger::shamap::hash::{sha512_half_prefixed, HASH_PREFIX_LEAF_NODE};
        use xrpl_ledger::shamap::node::nibble_at;
        let mut cache = hash_comp.leaf_cache.lock();
        if !cache.is_empty() {
            let mut updates: Vec<(Hash256, Option<Hash256>)> = Vec::with_capacity(keys.len());
            for key in &keys {
                match db.get(&key.0) {
                    Ok(Some(data)) => {
                        let mut buf = Vec::with_capacity(data.len() + 32);
                        buf.extend_from_slice(&data);
                        buf.extend_from_slice(&key.0);
                        updates.push((*key, Some(sha512_half_prefixed(&HASH_PREFIX_LEAF_NODE, &buf))));
                    }
                    Ok(None) => updates.push((*key, None)),
                    Err(_) => {}
                }
            }
            updates.sort_unstable_by(|a, b| a.0 .0.cmp(&b.0 .0));
            let mut nc = Vec::with_capacity(cache.len() + updates.len());
            let (mut ci, mut ui) = (0, 0);
            while ci < cache.len() || ui < updates.len() {
                if ui >= updates.len() { nc.extend_from_slice(&cache[ci..]); break; }
                else if ci >= cache.len() { for u in &updates[ui..] { if let Some(h) = u.1 { nc.push((u.0, h)); } } break; }
                else if cache[ci].0 .0 < updates[ui].0 .0 { nc.push(cache[ci]); ci += 1; }
                else if cache[ci].0 .0 > updates[ui].0 .0 { if let Some(h) = updates[ui].1 { nc.push((updates[ui].0, h)); } ui += 1; }
                else { if let Some(h) = updates[ui].1 { nc.push((updates[ui].0, h)); } ci += 1; ui += 1; }
            }
            *cache = nc;
        }
        eprintln!("[ws-sync] #{seq}: synced ({tx_count} txs, {} objs)", fetched_data.len());
    }
    false
}

/// Undo batch for a rolled-back ledger: restore each touched key's pre-image and rewind the
/// `meta:last_seq` bookmark to the previous ledger, so the store and its bookmark always agree.
fn undo_batch(undo_pairs: &[(Hash256, Option<Vec<u8>>)], seq: u32) -> rocksdb::WriteBatch {
    let mut batch = rocksdb::WriteBatch::default();
    for (key, old_val) in undo_pairs {
        match old_val {
            Some(v) => batch.put(key.0, v),
            None => batch.delete(key.0),
        }
    }
    batch.put(b"meta:last_seq", seq.saturating_sub(1).to_le_bytes());
    batch
}

pub(crate) async fn fetch_account_hash(rpc: &RippledClient, seq: u32) -> Option<String> {
    let body = rpc.call("ledger", serde_json::json!({"ledger_index": seq})).await.ok()?;
    body["result"]["ledger"]["account_hash"].as_str().map(String::from)
}

#[cfg(all(test, feature = "ffi"))]
mod tests {
    use super::*;

    #[test]
    fn pseudo_tx_blobs_are_told_apart_by_their_type() {
        // UNLModify (102) from #108020224, EnableAmendment (100), SetFee (101): skipped.
        for tt in [100u16, 101, 102] {
            let mut blob = vec![0x12];
            blob.extend_from_slice(&tt.to_be_bytes());
            blob.extend_from_slice(&[0x24, 0, 0, 0, 0]);
            assert!(is_pseudo_tx_blob(&blob), "type {tt}");
        }
        // Payment (0), AMMCreate (35): verified.
        for tt in [0u16, 35] {
            let mut blob = vec![0x12];
            blob.extend_from_slice(&tt.to_be_bytes());
            assert!(!is_pseudo_tx_blob(&blob), "type {tt}");
        }
        assert!(!is_pseudo_tx_blob(&[0x12, 0x00]), "too short to name a type");
    }

    #[test]
    fn a_ledger_with_an_enable_amendment_is_reported_as_changing_the_amendments() {
        let payment = serde_json::json!({"TransactionType": "Payment", "hash": "AA", "metaData": {"TransactionResult": "tesSUCCESS"}});
        let set_fee = serde_json::json!({"TransactionType": "SetFee", "hash": "BB"});
        let enable = serde_json::json!({"TransactionType": "EnableAmendment", "hash": "CC", "Amendment": "DD".repeat(32)});
        let got_majority = serde_json::json!({"TransactionType": "EnableAmendment", "hash": "EE", "Flags": 65536, "Amendment": "DD".repeat(32)});
        assert!(!carries_amendment_change(&[]));
        assert!(!carries_amendment_change(&[payment.clone(), set_fee.clone()]), "a flag ledger's SetFee is no amendment change");
        assert!(carries_amendment_change(&[payment.clone(), enable]));
        assert!(carries_amendment_change(&[got_majority, payment]), "a majority change counts: one spare read, never a missed change");
    }

    fn key_hex_for(seed: u8) -> String {
        // 32 bytes = 64 hex chars; fill with the seed for deterministic test keys.
        let mut k = String::with_capacity(64);
        for _ in 0..32 {
            k.push_str(&format!("{seed:02X}"));
        }
        k
    }

    /// Modified key with present RPC bytes lands as `Some(data)` in the overlay.
    #[test]
    fn shadow_overlay_present_modified_key() {
        let key = key_hex_for(0xAA);
        let data_hex = "DEADBEEF".to_string();
        let rpc_objects = vec![(key.clone(), Some(data_hex.clone()))];
        let deleted: HashSet<String> = HashSet::new();

        let overlay = build_shadow_overlay(&rpc_objects, &deleted);

        assert_eq!(overlay.len(), 1);
        let key_bytes: [u8; 32] = hex::decode(&key).unwrap().try_into().unwrap();
        assert_eq!(overlay.get(&key_bytes).unwrap().as_ref().unwrap(), &hex::decode(&data_hex).unwrap());
    }

    /// Modified key that rippled reports as `entryNotFound` (`classified = None`)
    /// MUST appear as a tombstone (`Some(None)`) in the overlay, not be silently
    /// dropped. This is the bug we just fixed.
    #[test]
    fn shadow_overlay_modified_key_entry_not_found_becomes_tombstone() {
        let key = key_hex_for(0xBB);
        let rpc_objects = vec![(key.clone(), None)];
        let deleted: HashSet<String> = HashSet::new();

        let overlay = build_shadow_overlay(&rpc_objects, &deleted);

        let key_bytes: [u8; 32] = hex::decode(&key).unwrap().try_into().unwrap();
        assert_eq!(overlay.len(), 1, "modified+entryNotFound must NOT be dropped");
        assert!(overlay.get(&key_bytes).unwrap().is_none(), "must be tombstone");
    }

    /// A key that's in the deleted set always becomes a tombstone, even if its
    /// rpc_objects entry was somehow `Some(...)`.
    #[test]
    fn shadow_overlay_deleted_set_always_wins() {
        let key = key_hex_for(0xCC);
        let rpc_objects = vec![(key.clone(), Some("01020304".to_string()))];
        let mut deleted: HashSet<String> = HashSet::new();
        deleted.insert(key.clone());

        let overlay = build_shadow_overlay(&rpc_objects, &deleted);

        let key_bytes: [u8; 32] = hex::decode(&key).unwrap().try_into().unwrap();
        assert_eq!(overlay.len(), 1);
        assert!(overlay.get(&key_bytes).unwrap().is_none());
    }

    /// A key that's only in the deleted set (never appears in rpc_objects)
    /// must still land in the overlay as a tombstone.
    #[test]
    fn shadow_overlay_deleted_only_key_lands_as_tombstone() {
        let key = key_hex_for(0xDD);
        let rpc_objects: Vec<(String, Option<String>)> = vec![];
        let mut deleted: HashSet<String> = HashSet::new();
        deleted.insert(key.clone());

        let overlay = build_shadow_overlay(&rpc_objects, &deleted);

        let key_bytes: [u8; 32] = hex::decode(&key).unwrap().try_into().unwrap();
        assert_eq!(overlay.len(), 1);
        assert!(overlay.get(&key_bytes).unwrap().is_none());
    }

    /// Mixed case: 1 modified+present, 1 modified+notfound, 1 deleted-only.
    /// The pre-fix bug would have produced overlay.len() == 2 (silently
    /// dropping the modified+notfound key). Fixed code returns 3.
    #[test]
    fn shadow_overlay_mixed_modes_yields_complete_overlay() {
        let k_present = key_hex_for(0x11);
        let k_notfound = key_hex_for(0x22);
        let k_deleted = key_hex_for(0x33);

        let rpc_objects = vec![
            (k_present.clone(), Some("AABBCCDD".to_string())),
            (k_notfound.clone(), None),
            (k_deleted.clone(), None),
        ];
        let mut deleted: HashSet<String> = HashSet::new();
        deleted.insert(k_deleted.clone());

        let overlay = build_shadow_overlay(&rpc_objects, &deleted);

        assert_eq!(overlay.len(), 3, "no key may be silently dropped");

        let kp: [u8; 32] = hex::decode(&k_present).unwrap().try_into().unwrap();
        let kn: [u8; 32] = hex::decode(&k_notfound).unwrap().try_into().unwrap();
        let kd: [u8; 32] = hex::decode(&k_deleted).unwrap().try_into().unwrap();

        assert!(overlay.get(&kp).unwrap().is_some(), "present must carry bytes");
        assert!(overlay.get(&kn).unwrap().is_none(), "notfound must be tombstone");
        assert!(overlay.get(&kd).unwrap().is_none(), "deleted must be tombstone");
    }

    /// Malformed key entries (wrong hex length, bad hex) must be skipped
    /// without panicking and without polluting the overlay.
    #[test]
    fn shadow_overlay_skips_malformed_keys() {
        let rpc_objects = vec![
            ("not-hex".to_string(), Some("DEADBEEF".to_string())),
            ("AA".to_string(), Some("DEADBEEF".to_string())),
            (key_hex_for(0xEE), Some("CAFEBABE".to_string())),
        ];
        let deleted: HashSet<String> = HashSet::new();

        let overlay = build_shadow_overlay(&rpc_objects, &deleted);
        assert_eq!(overlay.len(), 1, "only the well-formed key survives");
    }
}

#[cfg(test)]
mod undo_tests {
    use super::*;

    /// Both rollbacks restore the ledger's pre-images AND rewind the bookmark, so a warm restart
    /// never trusts a `meta:last_seq` one ledger ahead of the state (the "no hash root" rollback
    /// used to leave it at `seq`).
    /// 2026-11-18, #108412660 on: mainnet closed ledgers of 450-1,200 transactions, libxrpl's compare ran past its
    /// 3 s wait on each, and the loop sat 25-42 ledgers behind for as long as the bursts lasted, because the
    /// compare was only left out more than 25 behind. Under the native writer the compare decides nothing, so it
    /// runs at the edge only (2 behind at most then; since 2026-12-04, beside the loop, with nothing behind it).
    #[test]
    fn under_the_native_writer_the_ffi_compare_runs_only_at_the_edge() {
        assert_eq!(ffi_catchup_budget(true, true), 0);
        assert_eq!(ffi_catchup_budget(true, false), 0);
        // Without the writer the mirror follows the FFI overlay: unchanged.
        assert_eq!(ffi_catchup_budget(false, true), 200);
        assert_eq!(ffi_catchup_budget(false, false), 25);
    }

    /// 2026-12-04: the compare runs beside the loop, and only with nothing behind it. 12-03 12:17 UTC the loop ran
    /// the batch #108737155-158 while the network had validated up to #108737169 (11 behind after #158): none of
    /// the four starts one now, where the three newest each held the loop 3 s then. At the tip again it does.
    #[test]
    fn the_compare_runs_only_with_nothing_behind_it() {
        let s = 108_737_158;
        assert!(compare_at_tip(s, s, s, s - 1), "at the tip, the parent landed");
        assert!(compare_at_tip(s, s, 0, s - 1), "the network's edge not known yet: the batch alone decides");
        assert!(!compare_at_tip(s - 3, s, s, s - 4), "a backlog in the batch");
        assert!(!compare_at_tip(s, s, s + 1, s - 1), "a newer ledger already validated");
        assert!(!compare_at_tip(s, s, s, s - 2), "the parent not landed: the snapshot would not be the parent's");
        assert!(!compare_at_tip(s, s, s, s), "this ledger already landed");
        assert!(!compare_at_tip(s, s, s, 0), "nothing landed yet");
        for seq in s - 3..=s {
            assert!(!compare_at_tip(seq, s, s + 11, seq - 1), "#{seq}: the 12-03 batch");
        }
        assert!(compare_at_tip(s + 13, s + 13, s + 13, s + 12), "caught up");
    }

    /// One compare at a time: the slot stays taken until the loop takes its result, and a ledger that finds it
    /// taken goes uncompared.
    #[test]
    fn one_compare_at_a_time_and_taking_its_result_frees_the_slot() {
        let slot = CompareSlot::<u32>::new();
        let running = slot.try_begin(10).expect("free at first");
        assert!(slot.try_begin(11).is_none(), "#10 runs: #11 goes uncompared");
        assert!(slot.take_done().is_none(), "nothing has ended");
        running.finish(Ok(7));
        assert!(slot.try_begin(12).is_none(), "#10 ended, its result not yet taken: #12 goes uncompared");
        assert!(matches!(slot.take_done(), Some((10, Ok(7)))));
        assert!(slot.take_done().is_none(), "a result is taken once");
        assert!(slot.try_begin(13).is_some(), "free again");
    }

    /// An error, or a hold dropped with no result (its task gone), frees the slot with the reason.
    #[test]
    fn a_compare_that_fails_or_vanishes_frees_the_slot() {
        let slot = CompareSlot::<u32>::new();
        slot.try_begin(20).unwrap().finish(Err("its reads took over 60s".into()));
        assert!(matches!(slot.take_done(), Some((20, Err(e))) if e.contains("60s")));
        drop(slot.try_begin(21).unwrap());
        assert!(matches!(slot.take_done(), Some((21, Err(e))) if e == "it ended with no result"));
        assert!(slot.try_begin(22).is_some());
    }

    /// The compare decides nothing under the writer, so it must hold nothing up. A replay of 10 s (12-03: libxrpl
    /// outran its 3 s on most ledgers of 450 transactions or more) is handed over, and the loop's next steps (the
    /// look at the slot, the skip, for three more ledgers) take no time. The slot stays taken until the replay
    /// really ends, and its result is there when it does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_ten_second_compare_does_not_delay_the_next_ledger() {
        let slot = CompareSlot::<u32>::new();
        let t0 = std::time::Instant::now();
        let running = slot.try_begin(1).unwrap();
        tokio::spawn(compare_beside(1, running, std::time::Duration::from_secs(60), async { 7u32 }, |r| {
            std::thread::sleep(std::time::Duration::from_secs(10));
            Ok(r)
        }));
        for seq in 2..=4 {
            assert!(slot.take_done().is_none());
            assert!(slot.try_begin(seq).is_none(), "#{seq} goes uncompared");
        }
        let held = t0.elapsed();
        assert!(held < std::time::Duration::from_millis(250), "the loop waited {held:?}");
        let done = loop {
            if let Some(d) = slot.take_done() {
                break d;
            }
            assert!(t0.elapsed() < std::time::Duration::from_secs(40), "the compare never came back");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        assert!(t0.elapsed() >= std::time::Duration::from_secs(10), "the slot was free before the replay ended");
        assert!(matches!(done, (1, Ok(7))));
        assert!(slot.try_begin(5).is_some());
    }

    /// Reads that never answer (a stalled endpoint) end the compare at its limit, freeing the slot; the replay is
    /// never started.
    #[tokio::test]
    async fn stalled_reads_end_the_compare_at_its_limit() {
        let slot = CompareSlot::<u32>::new();
        let t0 = std::time::Instant::now();
        let running = slot.try_begin(1).unwrap();
        let limit = std::time::Duration::from_millis(200);
        compare_beside(1, running, limit, std::future::pending::<u32>(), |_| -> Result<u32, String> {
            panic!("no replay without its reads")
        })
        .await;
        assert!(t0.elapsed() >= limit);
        assert!(matches!(slot.take_done(), Some((1, Err(e))) if e.starts_with("its reads took over")));
    }

    /// A replay past the limit cannot be stopped: the compare stops waiting on it, and the slot stays taken until
    /// it ends, with its result.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replay_past_the_limit_keeps_the_slot_until_it_ends() {
        let slot = CompareSlot::<u32>::new();
        let t0 = std::time::Instant::now();
        let running = slot.try_begin(1).unwrap();
        compare_beside(1, running, std::time::Duration::from_millis(200), async { 3u32 }, |r| {
            std::thread::sleep(std::time::Duration::from_secs(1));
            Ok(r)
        })
        .await;
        assert!(t0.elapsed() < std::time::Duration::from_millis(900), "stopped waiting at the limit");
        assert!(slot.take_done().is_none(), "the replay still runs");
        assert!(slot.try_begin(2).is_none(), "and holds the slot");
        let done = loop {
            if let Some(d) = slot.take_done() {
                break d;
            }
            assert!(t0.elapsed() < std::time::Duration::from_secs(20), "the replay never ended");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        assert!(matches!(done, (1, Ok(3))));
    }

    /// A replay that panics (libxrpl throwing) frees the slot, saying so.
    #[tokio::test]
    async fn a_replay_that_panics_frees_the_slot() {
        let slot = CompareSlot::<u32>::new();
        let running = slot.try_begin(1).unwrap();
        compare_beside(1, running, std::time::Duration::from_secs(5), async { 1u32 }, |_| -> Result<u32, String> {
            panic!("libxrpl threw")
        })
        .await;
        assert!(matches!(slot.take_done(), Some((1, Err(e))) if e == "its replay panicked"));
        assert!(slot.try_begin(2).is_some());
    }

    /// The same episode: every ledger processed more than 25 behind (#108412801-808, 835-848, 875-877, 904-909)
    /// went unsigned. The gate did not read its pairs, so our transaction tree had nothing to be held against and
    /// own_hash borrowed the transactions. From peers the pairs are already in hand at any distance; over RPC
    /// they are an extra request, still only near the edge.
    #[test]
    fn a_peer_ledger_has_its_pairs_read_however_far_behind() {
        assert!(gate_reads_pairs(true, 0));
        assert!(gate_reads_pairs(true, 26));
        assert!(gate_reads_pairs(true, 400));
        assert!(gate_reads_pairs(false, 25));
        assert!(!gate_reads_pairs(false, 26));
    }

    #[cfg(feature = "ffi")]
    #[test]
    fn fallback_keys_add_the_system_objects() {
        let seq = 107_937_280;
        let modified: HashSet<String> = ["AA".repeat(32), "BB".repeat(32)].into_iter().collect();
        let deleted: HashSet<String> = ["CC".repeat(32), "aa".repeat(32)].into_iter().collect();
        let keys = fallback_keys(seq, &modified, &deleted);
        assert_eq!(keys.len(), 3 + 5, "the records' three objects (one named twice) and the five system objects");
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "sorted, no repeats");
        for h in crate::stage3::singleton_keys_for(seq) {
            let k: [u8; 32] = hex::decode(&h).unwrap().try_into().unwrap();
            assert!(keys.contains(&k), "{h}");
        }
    }

    #[cfg(feature = "ffi")]
    #[test]
    fn ws_syncs_system_objects_are_stage3s() {
        for seq in [1, 65_535, 65_536, 107_937_280, 107_937_281] {
            let mut ours = singleton_hex(seq);
            let mut theirs: Vec<String> = crate::stage3::singleton_keys_for(seq).iter().map(|h| h.to_uppercase()).collect();
            ours.sort();
            theirs.sort();
            assert_eq!(ours, theirs, "#{seq}");
        }
    }

    #[test]
    fn undo_batch_restores_pre_images_and_rewinds_the_bookmark() {
        let dir = tempfile::tempdir().unwrap();
        let db = rocksdb::DB::open_default(dir.path()).unwrap();
        let a = Hash256([0xAA; 32]);
        let b = Hash256([0xBB; 32]);
        db.put(a.0, b"old").unwrap();
        db.put(b"meta:last_seq", 99u32.to_le_bytes()).unwrap();
        // Ledger #100 lands: modifies A, creates B, stamps the bookmark.
        let mut w = rocksdb::WriteBatch::default();
        w.put(a.0, b"new");
        w.put(b.0, b"created");
        w.put(b"meta:last_seq", 100u32.to_le_bytes());
        db.write(w).unwrap();
        // Roll it back.
        db.write(undo_batch(&[(a, Some(b"old".to_vec())), (b, None)], 100)).unwrap();
        assert_eq!(db.get(a.0).unwrap().as_deref(), Some(&b"old"[..]));
        assert_eq!(db.get(b.0).unwrap(), None);
        assert_eq!(db.get(b"meta:last_seq").unwrap().as_deref(), Some(&99u32.to_le_bytes()[..]));
    }
}
