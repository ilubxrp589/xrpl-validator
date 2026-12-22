//! FFI integration — delegates tx application to libxrpl (rippled's C++ engine).
//!
//! Only compiled with `--features ffi`. Provides:
//! - `RocksDbProvider`: implements xrpl_ffi::SleProvider over a RocksDB snapshot.
//! - `FfiStats`: counters + last-result tracking for the dashboard.
//! - `health_check`: runs a self-test on the hardcoded mainnet tx to verify FFI
//!   is working end-to-end. Returns a summary for the /api/ffi-status endpoint.

use std::sync::Arc;

use parking_lot::Mutex;
use xrpl_ffi::{
    apply_with_mutations, libxrpl_version, parse_tx, preflight, LedgerInfo,
    MemoryProvider, SleProvider,
};

/// Implements SleProvider over a RocksDB snapshot (for future production use).
pub struct RocksDbProvider<'a> {
    snapshot: rocksdb::Snapshot<'a>,
    /// Arena keeps bytes alive for the duration of apply().
    arena: parking_lot::Mutex<Vec<Vec<u8>>>,
}

impl<'a> RocksDbProvider<'a> {
    pub fn new(db: &'a rocksdb::DB) -> Self {
        Self {
            snapshot: db.snapshot(),
            arena: parking_lot::Mutex::new(Vec::with_capacity(16)),
        }
    }
}

impl<'a> SleProvider for RocksDbProvider<'a> {
    fn read(&self, key: &[u8; 32]) -> Option<&[u8]> {
        let data = self.snapshot.get(key).ok().flatten()?;
        let mut arena = self.arena.lock();
        arena.push(data);
        // SAFETY: the arena keeps the buffer alive; we just need to extend the
        // lifetime from the MutexGuard to &self. The arena is only appended to
        // during apply() (single-threaded from C++'s perspective).
        unsafe {
            let last = arena.last().unwrap();
            Some(std::slice::from_raw_parts(last.as_ptr(), last.len()))
        }
    }
}

/// Fetch currently-active mainnet amendments from rippled.
///
/// Returns a list of 32-byte feature IDs. Used to construct Rules for
/// preflight/apply — without these, amendment-gated txs fail with tefEXCEPTION.
///
/// Retries up to 10 times with exponential backoff to handle rippled overload
/// at startup — a ledger with 0 amendments would cause massive divergence.
/// The enabled amendments in our own state (the Amendments object in state.rocks), for the FFI leg when peers are
/// the ledger source. Empty when the object is absent or will not decode.
pub fn amendments_from_state(db: &rocksdb::DB) -> Vec<[u8; 32]> {
    let Some(bytes) = db.get(amendments_object_key()).ok().flatten() else { return Vec::new() };
    amendments_in_object(&bytes)
}

/// The Amendments singleton's key.
pub fn amendments_object_key() -> Vec<u8> {
    hex::decode("7DB0788C020F02780A673DC74757F23823FA3014C1866E72CC4CD8B226CD6EF4").unwrap_or_default()
}

/// The enabled amendments listed in a serialized Amendments object. Empty when it will not decode.
pub fn amendments_in_object(bytes: &[u8]) -> Vec<[u8; 32]> {
    let Ok(v) = xrpl_core::codec::decode::decode_transaction_binary(bytes) else { return Vec::new() };
    v["Amendments"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|h| h.as_str().and_then(|s| hex::decode(s).ok()).and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok()))
                .collect()
        })
        .unwrap_or_default()
}

pub fn fetch_mainnet_amendments(rpc_url: &str) -> Vec<[u8; 32]> {
    fetch_mainnet_amendments_at(rpc_url, "validated")
}

/// Fetch the amendments active AS OF a given ledger.
///
/// ⚠ Replaying a historical fixture under `"validated"` replays it under
/// TODAY'S rules, which is wrong on its own terms: a false oracle verdict is
/// worse than no verdict, since the whole workflow reads "parity CLEAN => our
/// engine is wrong, parity DIRTY => harness bug".
///
/// ⛔ CORRECTION. The commit that added this (`a191b79`) blamed #105663160's
/// `NFTokenAcceptOffer tecNO_PERMISSION` on `fixCleanup3_2_0` — the one
/// amendment activated since. THAT WAS WRONG, and so was the follow-on claim
/// that "the oracle is a different rippled version than the ledger". Fetching
/// amendments as-of the ledger did NOT change that divergence. The real cause
/// is ours: `prefetch_nft_pages_for_tx` derives owners from the TX BYTES, and
/// an NFTokenAcceptOffer names the offer by HASH — the seller appears only
/// inside the NFTokenOffer object — so the seller's NFTokenPages are never
/// prefetched and `nft::findToken` cannot locate a token that exists. See
/// `prefetch_nft_pages_for_tx`.
///
/// `fetch_mainnet_amendments` keeps `"validated"` because its production
/// caller (`ffi_verifier`) really does run at the live tip.
pub fn fetch_mainnet_amendments_at(rpc_url: &str, ledger_index: &str) -> Vec<[u8; 32]> {
    fetch_amendments_at(rpc_url, ledger_index, 10)
}

/// As [`fetch_mainnet_amendments_at`], giving up after `attempts` tries (empty then).
pub fn fetch_amendments_at(rpc_url: &str, ledger_index: &str, attempts: u32) -> Vec<[u8; 32]> {
    let client = match reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let mut backoff_ms: u64 = 250;
    for attempt in 0..attempts {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms * 2).min(8000);
        }
        // None: no usable reply (most likely rippled returned an error) — retry
        if let Some(out) = amendments_request(&client, rpc_url, ledger_index) {
            return out;
        }
    }
    Vec::new()
}

/// One try of [`fetch_amendments_at`] that returns within `budget` whatever the endpoint does (empty when it has
/// not answered by then). The request runs on a thread of its own and the caller waits on a channel: reqwest's
/// blocking timeout bounds the wait for the reply and each read of its body, not the whole exchange, so a reply
/// that trickles in could outlast it. A thread left behind ends on that same timeout.
pub fn fetch_amendments_within(rpc_url: &str, ledger_index: &str, budget: std::time::Duration) -> Vec<[u8; 32]> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (rpc_url, ledger_index) = (rpc_url.to_string(), ledger_index.to_string());
    let spawned = std::thread::Builder::new().name("ffi-amendments".into()).spawn(move || {
        let out = match reqwest::blocking::Client::builder().timeout(budget).build() {
            Ok(client) => amendments_request(&client, &rpc_url, &ledger_index).unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let _ = tx.send(out);
    });
    if spawned.is_err() {
        return Vec::new();
    }
    rx.recv_timeout(budget).unwrap_or_default()
}

/// One `ledger_entry` request for the Amendments object at `ledger_index`: the ids of its enabled list, or None
/// on any failure (no reply, an overloaded server, an error reply, no list or an empty one).
fn amendments_request(client: &reqwest::blocking::Client, rpc_url: &str, ledger_index: &str) -> Option<Vec<[u8; 32]>> {
    // Amendments singleton keylet
    let resp = match client
        .post(rpc_url)
        .json(&serde_json::json!({
            "method": "ledger_entry",
            "params": [{
                "index": "7DB0788C020F02780A673DC74757F23823FA3014C1866E72CC4CD8B226CD6EF4",
                "ledger_index": ledger_index,
                "binary": false
            }]
        }))
        .send()
    {
        Ok(r) => r,
        Err(_) => return None,
    };
    let body_text = match resp.text() {
        Ok(t) => t,
        Err(_) => return None,
    };
    let tt = body_text.trim();
    if tt.starts_with("Server is overloaded") || tt.starts_with("Server too busy") {
        return None;
    }
    let body: serde_json::Value = match serde_json::from_str(&body_text) {
        Ok(b) => b,
        Err(_) => return None,
    };
    let empty = Vec::new();
    let amendments = body["result"]["node"]["Amendments"]
        .as_array()
        .unwrap_or(&empty);
    if amendments.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(amendments.len());
    for a in amendments {
        if let Some(hex_str) = a.as_str() {
            if let Ok(bytes) = hex::decode(hex_str) {
                if bytes.len() == 32 {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&bytes);
                    out.push(arr);
                }
            }
        }
    }
    Some(out)
}

/// Result of an RpcProvider read with disambiguated miss reasons.
/// Lets callers (e.g. OverlayedDbProvider) bucket state.rocks misses by
/// what rippled thought about the key — "doesn't exist" vs "RPC errored".
pub enum RpcReadOutcome<'a> {
    /// rippled returned the SLE bytes — object exists on the ledger.
    Hit(&'a [u8]),
    /// rippled responded with `entryNotFound` — object does not exist.
    EntryNotFound,
    /// All retries exhausted (overload, network, etc.) — outcome unknown.
    Exhausted(String),
}

/// RPC-backed SleProvider: fetches SLEs synchronously from rippled via
/// `ledger_entry` RPC at a fixed pre-ledger index. Slow but works from anywhere.
///
/// Supports a list of RPC endpoints for failover. On "Server is overloaded"
/// or network errors, rotates to the next endpoint before retrying.
/// Reads that exhausted every retry on every endpoint — a NETWORK failure, not
/// a "this object does not exist". The two are indistinguishable downstream:
/// `SleProvider::read` collapses `EntryNotFound | Exhausted` to `None`, so a
/// dropped fetch silently becomes an absent object, the replay proceeds against
/// an incomplete pre-state, and the probe reports a perfectly plausible
/// DIVERGENT. Process-global because the providers are built deep inside the
/// apply path and the verdict is printed far outside it.
///
/// #106099077, 2026-08-06: the scout filed `tecPATH_DRY vs tesSUCCESS` on two
/// circular-arb Payments and a triage note blaming the offer-book directory
/// walk. Re-running the same fixture on the same binary — against .39 AND
/// against the same s2 the scout used — came back CLEAN both times. A dropped
/// fetch had emptied the book. Nothing was wrong with the engine.
pub static RPC_EXHAUSTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct RpcProvider {
    client: reqwest::blocking::Client,
    rpc_urls: Vec<String>,
    ledger_index: u32,
    arena: parking_lot::Mutex<Vec<Vec<u8>>>,
    pub hits: std::sync::atomic::AtomicU64,
    pub misses: std::sync::atomic::AtomicU64,
    pub miss_keys: parking_lot::Mutex<Vec<String>>,
    /// Next endpoint index to try first (round-robin on failover).
    next_url_idx: std::sync::atomic::AtomicUsize,
    /// Books prefetched via `book_offers` (pre-ledger view). succ() answers
    /// probes inside these quality ranges from here — a cold `ledger_data`
    /// walk cannot serve them against Clio endpoints (see offer_books docs).
    book_dirs: parking_lot::Mutex<Vec<crate::offer_books::BookDirs>>,
    /// NFTokenPage sets prefetched via `account_objects` (pre-ledger view),
    /// keyed by owner. succ() answers owner-prefixed page probes from here —
    /// a cold `ledger_data` walk cannot serve them (see nft_pages docs).
    nft_pages: parking_lot::Mutex<Vec<crate::nft_pages::OwnerNftPages>>,
}

/// Page size requested from `book_offers` during book prefetch.
const BOOK_OFFERS_PAGE_LIMIT: usize = 100;
/// Page size requested from `account_objects` during NFT-page prefetch. An
/// NFTokenPage holds up to 32 tokens, so this covers ~6400 tokens in one
/// round trip — every real owner lands in a single page.
const ACCOUNT_OBJECTS_PAGE_LIMIT: usize = 200;
/// Marker-resumption cap for the NFT-page prefetch (safety net against a
/// marker loop; see `collect_owner_pages`).
const NFT_PAGE_MAX_PAGES: usize = 8;
/// A book is only marked `complete` when the offer count is safely below
/// any plausible server-side clamp of our requested limit (Clio clamps
/// out-of-range limits instead of erroring, so `count < requested` alone
/// could mislabel a truncated page as complete).
const BOOK_OFFERS_COMPLETE_BELOW: usize = 50;

impl RpcProvider {
    /// Single-endpoint constructor (backwards compatible).
    pub fn new(rpc_url: String, ledger_index: u32) -> Self {
        Self::with_endpoints(vec![rpc_url], ledger_index)
    }

    /// Multi-endpoint constructor. Endpoints are tried in order, starting
    /// from the last-successful one (sticky), failing over on overload/error.
    pub fn with_endpoints(rpc_urls: Vec<String>, ledger_index: u32) -> Self {
        assert!(!rpc_urls.is_empty(), "at least one RPC endpoint required");
        Self {
            client: reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .expect("reqwest blocking client"),
            rpc_urls,
            ledger_index,
            arena: parking_lot::Mutex::new(Vec::with_capacity(16)),
            hits: std::sync::atomic::AtomicU64::new(0),
            misses: std::sync::atomic::AtomicU64::new(0),
            miss_keys: parking_lot::Mutex::new(Vec::new()),
            next_url_idx: std::sync::atomic::AtomicUsize::new(0),
            book_dirs: parking_lot::Mutex::new(Vec::new()),
            nft_pages: parking_lot::Mutex::new(Vec::new()),
        }
    }
}

impl RpcProvider {
    /// Read an SLE with explicit miss-reason disambiguation. Callers that
    /// only need the bytes (`SleProvider::read`) get a thin wrapper below.
    /// Callers that want to bucket misses by reason (e.g. state.rocks miss
    /// instrumentation in `OverlayedDbProvider`) use this directly.
    pub fn read_with_outcome(&self, key: &[u8; 32]) -> RpcReadOutcome<'_> {
        use std::sync::atomic::Ordering;
        let key_hex = hex::encode_upper(key);
        // Retry loop for transient "server overloaded" and network errors.
        // Up to 6 attempts, rotating endpoints after each failure with
        // exponential backoff (10ms, 20, 40, 80, 160, 320ms).
        let mut backoff_ms: u64 = 10;
        let mut last_err = String::from("no attempts");
        let mut url_idx = self.next_url_idx.load(Ordering::Relaxed) % self.rpc_urls.len();
        for attempt in 0..6 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                backoff_ms *= 2;
                url_idx = (url_idx + 1) % self.rpc_urls.len();
            }
            let rpc_url = &self.rpc_urls[url_idx];
            let resp = match self
                .client
                .post(rpc_url)
                .json(&serde_json::json!({
                    "method": "ledger_entry",
                    "params": [{
                        "index": key_hex,
                        "ledger_index": self.ledger_index,
                        "binary": true
                    }]
                }))
                .send()
            {
                Ok(r) => r,
                Err(e) => { last_err = format!("send_err: {e}"); continue; }
            };
            // Read raw text first so we can detect non-JSON overload responses
            let body_text = match resp.text() {
                Ok(t) => t,
                Err(e) => { last_err = format!("body_err: {e}"); continue; }
            };
            let tt = body_text.trim();
            if tt.starts_with("Server is overloaded")
                || tt.starts_with("Server too busy")
                || tt.contains("service unavailable")
            {
                last_err = "rippled_overloaded".into();
                continue;
            }
            let body: serde_json::Value = match serde_json::from_str(&body_text) {
                Ok(b) => b,
                Err(_) => { last_err = format!("non_json: {}", &tt[..tt.len().min(40)]); continue; }
            };
            // Check for error responses that mean we should retry
            if let Some(err_str) = body["result"]["error"].as_str() {
                // entryNotFound is a legit "this SLE doesn't exist" — don't retry.
                if err_str == "entryNotFound" {
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    let mut mk = self.miss_keys.lock();
                    if mk.len() < 20 {
                        mk.push(format!("{}@{}: entryNotFound", &key_hex[..16], self.ledger_index));
                    }
                    return RpcReadOutcome::EntryNotFound;
                }
                // Other errors (overloaded, invalidParams, etc.) — retry.
                last_err = err_str.to_string();
                continue;
            }
            let data_hex = match body["result"]["node_binary"].as_str() {
                Some(s) => s,
                None => {
                    last_err = "no_node_binary".into();
                    continue;
                }
            };
            let bytes = match hex::decode(data_hex) {
                Ok(b) => b,
                Err(_) => { last_err = "bad_hex".into(); continue; }
            };
            self.hits.fetch_add(1, Ordering::Relaxed);
            // Remember which endpoint worked (sticky) so the next call
            // doesn't pay the cost of re-discovering a healthy endpoint.
            self.next_url_idx.store(url_idx, Ordering::Relaxed);
            let mut arena = self.arena.lock();
            arena.push(bytes);
            unsafe {
                let last = arena.last().unwrap();
                return RpcReadOutcome::Hit(std::slice::from_raw_parts(last.as_ptr(), last.len()));
            }
        }
        // All retries exhausted
        RPC_EXHAUSTED.fetch_add(1, Ordering::Relaxed);
        self.misses.fetch_add(1, Ordering::Relaxed);
        let mut mk = self.miss_keys.lock();
        if mk.len() < 20 {
            mk.push(format!("{}@{}: EXHAUSTED {}", &key_hex[..16], self.ledger_index, last_err));
        }
        RpcReadOutcome::Exhausted(last_err)
    }

    /// Fetch + parse one `ledger_data` page at the provider's pinned
    /// PRE-ledger index (era pinning — never "validated"/"current").
    /// Same retry/rotation/backoff idiom as `read_with_outcome`: up to 6
    /// attempts, rotating endpoints, exponential backoff. Returns `None`
    /// only when all retries are exhausted — the walk treats that as
    /// "lookup failed", never as "no successor".
    fn fetch_ledger_data_page(
        &self,
        marker: &serde_json::Value,
    ) -> Option<crate::succ_walk::LedgerDataPage> {
        use std::sync::atomic::Ordering;
        let mut backoff_ms: u64 = 10;
        let mut url_idx = self.next_url_idx.load(Ordering::Relaxed) % self.rpc_urls.len();
        for attempt in 0..6 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                backoff_ms *= 2;
                url_idx = (url_idx + 1) % self.rpc_urls.len();
            }
            let rpc_url = &self.rpc_urls[url_idx];
            let resp = match self
                .client
                .post(rpc_url)
                .json(&serde_json::json!({
                    "method": "ledger_data",
                    "params": [{
                        "ledger_index": self.ledger_index,
                        "binary": true,
                        "limit": 32,
                        "marker": marker
                    }]
                }))
                .send()
            {
                Ok(r) => r,
                Err(_) => continue,
            };
            let body_text = match resp.text() {
                Ok(t) => t,
                Err(_) => continue,
            };
            let tt = body_text.trim();
            if tt.starts_with("Server is overloaded")
                || tt.starts_with("Server too busy")
                || tt.contains("service unavailable")
            {
                continue;
            }
            let body: serde_json::Value = match serde_json::from_str(&body_text) {
                Ok(b) => b,
                Err(_) => continue,
            };
            match crate::succ_walk::parse_ledger_data_page(&body) {
                Ok(page) => {
                    self.next_url_idx.store(url_idx, Ordering::Relaxed);
                    return Some(page);
                }
                // Body-level error (overloaded, lgrNotFound on a pruned
                // endpoint, malformed page) — rotate and retry.
                Err(_) => continue,
            }
        }
        None
    }

    /// Fetch one book's offers at the pinned PRE-ledger index and distill
    /// the set of BookDirectory keys. Same retry/rotation/backoff idiom as
    /// `read_with_outcome`. Returns (sorted deduped dirs, raw offer count),
    /// or `None` when all retries are exhausted.
    fn fetch_book_offers(
        &self,
        book_in: &crate::offer_books::Issue,
        book_out: &crate::offer_books::Issue,
    ) -> Option<(Vec<[u8; 32]>, usize)> {
        use std::sync::atomic::Ordering;
        let mut backoff_ms: u64 = 10;
        let mut url_idx = self.next_url_idx.load(Ordering::Relaxed) % self.rpc_urls.len();
        for attempt in 0..6 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                backoff_ms *= 2;
                url_idx = (url_idx + 1) % self.rpc_urls.len();
            }
            let rpc_url = &self.rpc_urls[url_idx];
            let resp = match self
                .client
                .post(rpc_url)
                .json(&serde_json::json!({
                    "method": "book_offers",
                    "params": [{
                        // Book {in, out}: its offers have TakerPays.issue ==
                        // in and TakerGets.issue == out, which is exactly
                        // how book_offers names its request sides.
                        "taker_pays": crate::offer_books::issue_to_params(book_in),
                        "taker_gets": crate::offer_books::issue_to_params(book_out),
                        "ledger_index": self.ledger_index,
                        "limit": BOOK_OFFERS_PAGE_LIMIT
                    }]
                }))
                .send()
            {
                Ok(r) => r,
                Err(_) => continue,
            };
            let body_text = match resp.text() {
                Ok(t) => t,
                Err(_) => continue,
            };
            let tt = body_text.trim();
            if tt.starts_with("Server is overloaded")
                || tt.starts_with("Server too busy")
                || tt.contains("service unavailable")
            {
                continue;
            }
            let body: serde_json::Value = match serde_json::from_str(&body_text) {
                Ok(b) => b,
                Err(_) => continue,
            };
            match crate::offer_books::parse_book_offers_dirs(&body) {
                Ok(res) => {
                    self.next_url_idx.store(url_idx, Ordering::Relaxed);
                    return Some(res);
                }
                Err(_) => continue,
            }
        }
        None
    }

    /// Seed the succ() book view for one tx: if it is an OfferCreate or a
    /// cross-currency Payment (SendMax issue ≠ Amount issue), fetch every
    /// book it can cross (both direct orientations plus XRP-bridged legs)
    /// at the pinned pre-ledger index; a pathed Payment additionally gets
    /// the books of every conversion hop along its Paths (a multi-step
    /// strand consumes offers in EACH hop's book, not just the direct
    /// SendMax→Amount pair). Idempotent per book base. A fetch failure
    /// stores nothing — succ() then falls back to the `ledger_data` walk,
    /// i.e. behaves exactly as before this feature.
    pub fn prefetch_offer_books_for_tx(&self, tx_bytes: &[u8]) {
        let mut pairs = Vec::new();
        if let Some(books) = crate::offer_books::parse_offer_create(tx_bytes)
            .or_else(|| crate::offer_books::parse_payment_books(tx_bytes))
        {
            pairs.extend(crate::offer_books::crossing_books(
                &books.taker_pays,
                &books.taker_gets,
            ));
        }
        pairs.extend(crate::offer_books::payment_path_books(tx_bytes));
        for (book_in, book_out) in pairs {
            let base = crate::offer_books::book_base(&book_in, &book_out);
            if self.book_dirs.lock().iter().any(|b| b.base == base) {
                continue;
            }
            if let Some((dirs, count)) = self.fetch_book_offers(&book_in, &book_out) {
                self.book_dirs.lock().push(crate::offer_books::BookDirs {
                    base,
                    dirs: dirs.into_iter().collect(),
                    complete: count < BOOK_OFFERS_COMPLETE_BELOW,
                });
            }
        }
    }

    /// Fetch one `account_objects` page of NFTokenPages for `owner` at the
    /// pinned PRE-ledger index (era pinning — never "validated"/"current").
    /// Same retry/rotation/backoff idiom as `read_with_outcome`. Returns
    /// `None` only when all retries are exhausted.
    fn fetch_account_nft_pages(
        &self,
        owner: &[u8; 20],
        marker: Option<&serde_json::Value>,
    ) -> Option<(Vec<[u8; 32]>, Option<serde_json::Value>)> {
        use std::sync::atomic::Ordering;
        let mut backoff_ms: u64 = 10;
        let mut url_idx = self.next_url_idx.load(Ordering::Relaxed) % self.rpc_urls.len();
        for attempt in 0..6 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                backoff_ms *= 2;
                url_idx = (url_idx + 1) % self.rpc_urls.len();
            }
            let mut params = serde_json::json!({
                "account": crate::offer_books::encode_account_id(owner),
                "type": "nft_page",
                "ledger_index": self.ledger_index,
                "limit": ACCOUNT_OBJECTS_PAGE_LIMIT,
            });
            if let Some(m) = marker {
                params["marker"] = m.clone();
            }
            let resp = match self
                .client
                .post(&self.rpc_urls[url_idx])
                .json(&serde_json::json!({
                    "method": "account_objects",
                    "params": [params]
                }))
                .send()
            {
                Ok(r) => r,
                Err(_) => continue,
            };
            let body_text = match resp.text() {
                Ok(t) => t,
                Err(_) => continue,
            };
            let tt = body_text.trim();
            if tt.starts_with("Server is overloaded")
                || tt.starts_with("Server too busy")
                || tt.contains("service unavailable")
            {
                continue;
            }
            let body: serde_json::Value = match serde_json::from_str(&body_text) {
                Ok(b) => b,
                Err(_) => continue,
            };
            match crate::nft_pages::parse_account_objects_pages(&body) {
                Ok(res) => {
                    self.next_url_idx.store(url_idx, Ordering::Relaxed);
                    return Some(res);
                }
                // Body-level error (overloaded, lgrNotFound on a pruned
                // endpoint, malformed page) — rotate and retry. `actNotFound`
                // also lands here: an account that does not exist at the
                // pinned ledger has no pages, but treating that as an
                // authoritative empty set on a possibly-pruned endpoint
                // risks a silently wrong succ, so we store nothing and let
                // the walk decide.
                Err(_) => continue,
            }
        }
        None
    }

    /// Seed the succ() NFT-page view for one tx: if it is an NFToken tx,
    /// fetch the NFTokenPage set of every account it names (see
    /// `nft_pages::parse_nft_page_owners`) at the pinned pre-ledger index.
    /// rippled locates a token's page with `succ(first, nftpage_max(owner)
    /// .next())`, whose start key is derived from the token ID and so is not
    /// a real ledger key — Clio rejects it as a `ledger_data` marker, and
    /// the book prefetch never sees NFT pages. Idempotent per owner. A fetch
    /// failure stores nothing — succ() then falls back to the `ledger_data`
    /// walk, i.e. behaves exactly as before this feature.
    ///
    /// ⚠ KNOWN GAP, specimen #105663160 `5CCAAE138F560F07`. Owners come from
    /// the TX BYTES only. An `NFTokenAcceptOffer` names its offer by HASH, so
    /// the SELLER — whose pages `nft::findToken` must search — never appears
    /// in the tx and is never prefetched. Verified: the blob carries the
    /// acceptor's AccountID and not the seller's. libxrpl then returns
    /// `tecNO_PERMISSION` ("the seller must own the token") on a token the
    /// seller demonstrably owns, while our native engine, which pre-hydrates
    /// in bulk, is 65/65 correct.
    /// FIXED below by resolving the offer hashes to their `sfOwner`.
    /// ⚠ The page BUDGET was never a contributing cause, despite first
    /// appearances: `NFT_PAGE_MAX_PAGES` counts RPC FETCHES, each returning up
    /// to `ACCOUNT_OBJECTS_PAGE_LIMIT` (200) page keys, so 8 covers 1600 pages
    /// ≈ 51k NFTs. This seller's ~420 pages need ~3 fetches. Counting pages as
    /// though they were fetches makes 8 look far too small; they are not the
    /// same unit.
    /// ⚠ `ffi_verifier` (the LIVE validator) uses this same prefetch, so this
    /// was a plausible source of the FFI shadow divergences treated as noise.
    pub fn prefetch_nft_pages_for_tx(&self, tx_bytes: &[u8]) {
        let mut owners = crate::nft_pages::parse_nft_page_owners(tx_bytes);
        // Resolve the counterparty. An NFTokenAcceptOffer names its offer by
        // HASH, so the offer's `sfOwner` — the account whose pages
        // `nft::findToken` searches — is reachable only by reading the
        // NFTokenOffer object. Without this the seller is never prefetched.
        for h in crate::nft_pages::parse_nft_offer_hashes(tx_bytes) {
            let owner = match self.read_with_outcome(&h) {
                RpcReadOutcome::Hit(bytes) => crate::nft_pages::parse_sle_owner(bytes),
                // A missing or undelivered offer is not our problem here: the
                // transactor will reach its own conclusion. Only skip the
                // prefetch.
                RpcReadOutcome::EntryNotFound | RpcReadOutcome::Exhausted(_) => None,
            };
            if let Some(id) = owner {
                if !owners.contains(&id) {
                    owners.push(id);
                }
            }
        }
        for owner in owners {
            if self.nft_pages.lock().iter().any(|p| p.owner == owner) {
                continue;
            }
            if let Some(set) = crate::nft_pages::collect_owner_pages(
                |marker| self.fetch_account_nft_pages(&owner, marker),
                &owner,
                NFT_PAGE_MAX_PAGES,
            ) {
                self.nft_pages.lock().push(set);
            }
        }
    }
}

impl SleProvider for RpcProvider {
    fn read(&self, key: &[u8; 32]) -> Option<&[u8]> {
        match self.read_with_outcome(key) {
            RpcReadOutcome::Hit(bytes) => Some(bytes),
            RpcReadOutcome::EntryNotFound | RpcReadOutcome::Exhausted(_) => None,
        }
    }

    fn succ(&self, key: &[u8; 32], last: Option<&[u8; 32]>) -> Option<[u8; 32]> {
        use std::sync::atomic::Ordering;
        // 1. Prefetched book_offers view. A book base never exists as a
        //    ledger object (its low 64 quality bits are zeroed), and Clio-
        //    backed endpoints reject any ledger_data marker that is not an
        //    existing key at the pinned ledger (markerDoesNotExist) — so the
        //    cold walk below can never serve the FIRST probe of an offer
        //    book. apply_ledger_in_order prefetches the books each
        //    OfferCreate can cross; those ranges are answered here.
        let mut walk_from: Option<[u8; 32]> = None;
        {
            let books = self.book_dirs.lock();
            if let Some(book) = books
                .iter()
                .find(|b| crate::offer_books::in_book_range(&b.base, key))
            {
                match crate::offer_books::succ_from_book(book, key, last) {
                    crate::offer_books::BookSuccAnswer::Found(k) => {
                        self.hits.fetch_add(1, Ordering::Relaxed);
                        return Some(k);
                    }
                    crate::offer_books::BookSuccAnswer::NoneAuthoritative => {
                        self.misses.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    crate::offer_books::BookSuccAnswer::Unknown => {
                        // Truncated prefetch and the probe is past every
                        // known dir. Resume the walk from the largest known
                        // dir <= key — an EXISTING key, which Clio accepts
                        // as a ledger_data marker.
                        walk_from = book.dirs.range(..=*key).next_back().copied();
                    }
                }
            }
        }
        // 1b. Prefetched NFTokenPage view. rippled probes an owner's pages
        //     with succ(nftpage(min(owner), tokenID), nftpage_max(owner)
        //     .next()) — the start key is derived from the token ID and so
        //     is almost never a real object, which Clio rejects as a
        //     ledger_data marker; and the book view above never holds NFT
        //     pages. Only probes provably confined to the owner's page range
        //     are answered here (see nft_pages::interval_within_owner) —
        //     anything wider falls through to the walk.
        {
            let owner = crate::nft_pages::owner_of_page_key(key);
            let sets = self.nft_pages.lock();
            if let Some(set) = sets.iter().find(|p| p.owner == owner) {
                match crate::nft_pages::succ_from_pages(set, key, last) {
                    crate::nft_pages::NftSuccAnswer::Found(k) => {
                        self.hits.fetch_add(1, Ordering::Relaxed);
                        return Some(k);
                    }
                    crate::nft_pages::NftSuccAnswer::NoneAuthoritative => {
                        self.misses.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    crate::nft_pages::NftSuccAnswer::Unknown => {}
                }
            }
        }
        // 2. RPC directory walk via `ledger_data`: marker resumption is
        //    ">= position". Start from the closest known-existing key when
        //    we have one (Clio-safe), else from `key` itself (accepted by
        //    plain rippled). The strictly-greater filter and the exclusive
        //    `last` bound (open interval, per rippled's ReadView::succ) are
        //    applied client-side in succ_walk, which is offline-unit-tested.
        let start = walk_from.unwrap_or(*key);
        let got = crate::succ_walk::walk_pages_for_succ(
            |marker| self.fetch_ledger_data_page(marker),
            key,
            last,
            8,
            serde_json::Value::String(hex::encode_upper(start)),
        );
        // Activity accounting mirrors read(): an answered walk is a hit, a
        // walk that ends without a successor (legit end-of-window or fetch
        // exhaustion) counts as a miss, like entryNotFound does for read().
        match got {
            Some(k) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(k)
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }
}

/// A rocksdb snapshot bundled with an Arc<DB> that keeps it alive. The
/// snapshot borrows from the DB, but we own the Arc, so the borrow is
/// safe for the lifetime of this struct. This makes the snapshot Send +
/// 'static so it can cross thread/task boundaries (e.g. into
/// spawn_blocking for FFI verify).
///
/// SAFETY invariant: `snapshot` is dropped before `_db`. Rust's struct
/// field drop order (declaration order) guarantees this. The 'static
/// lifetime on the snapshot is a managed lie — the snapshot is only valid
/// for as long as this struct (and its inner Arc<DB>) is alive.
pub struct OwnedSnapshot {
    // Field order matters: snapshot must drop before _db.
    snapshot: rocksdb::Snapshot<'static>,
    _db: std::sync::Arc<rocksdb::DB>,
}

// SAFETY: rocksdb::Snapshot is inherently Send once we control the DB
// lifetime ourselves (via the Arc).
unsafe impl Send for OwnedSnapshot {}
unsafe impl Sync for OwnedSnapshot {}

impl OwnedSnapshot {
    pub fn new(db: std::sync::Arc<rocksdb::DB>) -> Self {
        // Take snapshot against &DB dereferenced from Arc.
        let snapshot: rocksdb::Snapshot<'_> = db.snapshot();
        // SAFETY: we're about to store `db` inside the same struct as this
        // snapshot. The snapshot borrows from `*db`. Drop order ensures
        // snapshot is dropped before db. The 'static lifetime here is
        // upheld by struct invariant, not by the compiler.
        let snapshot: rocksdb::Snapshot<'static> =
            unsafe { std::mem::transmute(snapshot) };
        Self { snapshot, _db: db }
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, rocksdb::Error> {
        self.snapshot.get(key)
    }

    /// Iterator for succ() — find the next key after a given position.
    pub fn iterator(&self, mode: rocksdb::IteratorMode) -> rocksdb::DBIteratorWithThreadMode<'_, rocksdb::DB> {
        self.snapshot.iterator(mode)
    }
    /// Full-scan iterator with read options (the shadow hydrate's
    /// `fill_cache(false)` pass over the snapshot).
    pub fn iterator_opt(
        &self,
        mode: rocksdb::IteratorMode,
        readopts: rocksdb::ReadOptions,
    ) -> rocksdb::DBIteratorWithThreadMode<'_, rocksdb::DB> {
        self.snapshot.iterator_opt(mode, readopts)
    }
}

/// Three-tier SLE provider: overlay (in-ledger mutations) → OwnedSnapshot
/// of the validator's state at the PRE-ledger boundary → RpcProvider
/// fallback. Cuts RPC load by 90%+ once the DB is populated.
///
/// The snapshot must be taken BEFORE any concurrent writes to the DB that
/// would reflect post-ledger state. See ws_sync.rs for the ordering
/// contract.
pub struct OverlayedDbProvider<'a> {
    overlay: &'a parking_lot::Mutex<std::collections::HashMap<[u8; 32], Option<Vec<u8>>>>,
    snapshot: &'a OwnedSnapshot,
    rpc_fallback: &'a RpcProvider,
    arena: parking_lot::Mutex<Vec<Vec<u8>>>,
    pub db_hits: std::sync::atomic::AtomicU64,
    pub rpc_fallbacks: std::sync::atomic::AtomicU64,
    /// Per-LedgerEntryType counter for keys that fell through to RPC and
    /// rippled returned bytes for (i.e. should_exist misses). Tells us
    /// which SLE classes our state.rocks is missing — informs whether to
    /// widen bulk_sync coverage or add types to ws_sync's per-ledger fetch.
    /// Aggregated into FfiStats.db_fallback_by_le_type at end of
    /// apply_ledger_in_order. Only populated when RPC consult happens
    /// (legacy `rpc_fallback_enabled` flag or per-ledger consult budget).
    pub fallback_by_le_type: parking_lot::Mutex<std::collections::BTreeMap<String, u64>>,
    /// Last-N fallback samples for live dashboard visibility (legacy field;
    /// kept for backwards compat with existing /api/engine consumers).
    pub fallback_samples: parking_lot::Mutex<Vec<String>>,
    /// State.rocks miss bucketing — populated only when the miss is
    /// consulted against RPC (via legacy flag or consult budget).
    /// Counts state.rocks misses where rippled also said "doesn't exist".
    /// Big number here = candidate for a bloom filter on negative lookups.
    pub db_miss_legitimate: std::sync::atomic::AtomicU64,
    /// Counts state.rocks misses where rippled returned bytes — i.e. our
    /// state.rocks has a gap. Big number here = candidate for read-through
    /// caching and/or bulk_sync coverage widening.
    pub db_miss_should_exist: std::sync::atomic::AtomicU64,
    /// Counts state.rocks misses where the RPC consult exhausted retries.
    /// Big number here = rippled connectivity or capacity problem,
    /// independent of state.rocks completeness.
    pub db_miss_rpc_error: std::sync::atomic::AtomicU64,
    /// Last-100 should_exist samples — high-signal data for root-cause
    /// investigation. Format: "{le_type}: {key_prefix}…".
    pub should_exist_samples: parking_lot::Mutex<Vec<String>>,
    /// Latency diagnostic: total nanoseconds spent in `snapshot.get()` calls
    /// that returned `Ok(Some(_))` (hit). Pair with `db_hits` for mean cost.
    pub db_hit_total_ns: std::sync::atomic::AtomicU64,
    /// Latency diagnostic: total nanoseconds spent in `snapshot.get()` calls
    /// that returned `Ok(None)` or `Err(_)` (miss). Pair with `rpc_fallbacks`
    /// for mean cost of a state.rocks miss — the number that determines
    /// whether an app-layer bloom filter is worth building on top of
    /// RocksDB's SST-level bloom.
    pub db_miss_total_ns: std::sync::atomic::AtomicU64,
    /// Per-ns-decade histograms (counts) for hit/miss latency.
    /// Buckets: ≤1μs, ≤10μs, ≤100μs, ≤1ms, ≤10ms, >10ms.
    /// Tells us whether the distribution is uniform or bimodal (e.g. cheap
    /// bloom-cached "no" vs full disk lookup).
    pub db_hit_latency_buckets: [std::sync::atomic::AtomicU64; 6],
    pub db_miss_latency_buckets: [std::sync::atomic::AtomicU64; 6],
    /// When false (the default), snapshot misses return None directly
    /// instead of round-tripping to rippled. Empirically rpc_sle_hits=0
    /// across 15k+ probes in steady-state operation — state.rocks is
    /// complete and every RPC fallback was entryNotFound, costing ~50ms
    /// per probe for a guaranteed-None answer.
    /// Set XRPL_FFI_RPC_FALLBACK=1 to re-enable the RPC path (useful for
    /// catchup investigation where state.rocks may have transient gaps).
    rpc_fallback_enabled: bool,
    /// Optional shared per-ledger budget for RPC consults used to bucket
    /// misses. Created by the caller (e.g. apply_ledger_in_order) once per
    /// ledger and passed to every OverlayedDbProvider in that ledger via
    /// `with_rpc_consult_budget`. Decremented on each consult; consults
    /// skipped when 0. Bounds latency impact regardless of miss spike size.
    /// When `None`, fall back to the legacy `rpc_fallback_enabled` flag.
    rpc_consult_budget: Option<&'a std::sync::atomic::AtomicU32>,
}

impl<'a> OverlayedDbProvider<'a> {
    pub fn new(
        overlay: &'a parking_lot::Mutex<std::collections::HashMap<[u8; 32], Option<Vec<u8>>>>,
        snapshot: &'a OwnedSnapshot,
        rpc_fallback: &'a RpcProvider,
    ) -> Self {
        Self {
            overlay,
            snapshot,
            rpc_fallback,
            arena: parking_lot::Mutex::new(Vec::with_capacity(16)),
            db_hits: std::sync::atomic::AtomicU64::new(0),
            rpc_fallbacks: std::sync::atomic::AtomicU64::new(0),
            fallback_by_le_type: parking_lot::Mutex::new(std::collections::BTreeMap::new()),
            fallback_samples: parking_lot::Mutex::new(Vec::with_capacity(50)),
            db_miss_legitimate: std::sync::atomic::AtomicU64::new(0),
            db_miss_should_exist: std::sync::atomic::AtomicU64::new(0),
            db_miss_rpc_error: std::sync::atomic::AtomicU64::new(0),
            should_exist_samples: parking_lot::Mutex::new(Vec::with_capacity(100)),
            db_hit_total_ns: std::sync::atomic::AtomicU64::new(0),
            db_miss_total_ns: std::sync::atomic::AtomicU64::new(0),
            db_hit_latency_buckets: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            db_miss_latency_buckets: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            rpc_fallback_enabled: std::env::var_os("XRPL_FFI_RPC_FALLBACK").is_some(),
            rpc_consult_budget: None,
        }
    }

    /// Attach a per-ledger RPC consult budget. The caller owns the atomic
    /// and shares it across every OverlayedDbProvider in the same ledger so
    /// the budget is global per ledger, not per transaction.
    pub fn with_rpc_consult_budget(
        mut self,
        budget: &'a std::sync::atomic::AtomicU32,
    ) -> Self {
        self.rpc_consult_budget = Some(budget);
        self
    }
}

/// Map a nanosecond duration to one of 6 log10-ish buckets used by the
/// state.rocks miss-cost diagnostic. Buckets:
/// 0: ≤ 1μs, 1: ≤ 10μs, 2: ≤ 100μs, 3: ≤ 1ms, 4: ≤ 10ms, 5: > 10ms.
#[inline]
fn latency_bucket(ns: u64) -> usize {
    if ns <= 1_000 { 0 }
    else if ns <= 10_000 { 1 }
    else if ns <= 100_000 { 2 }
    else if ns <= 1_000_000 { 3 }
    else if ns <= 10_000_000 { 4 }
    else { 5 }
}

/// Decode an SLE's LedgerEntryType from its binary form.
/// SLE format starts with `0x11 [type_u16_be]` (sfLedgerEntryType field).
/// Returns a human name for known types, or "Type:0xXXXX" for unknown.
fn parse_le_type_name(bytes: &[u8]) -> String {
    if bytes.len() < 3 || bytes[0] != 0x11 {
        return "Unknown".to_string();
    }
    let t = u16::from_be_bytes([bytes[1], bytes[2]]);
    match t {
        0x0061 => "AccountRoot".to_string(),
        0x0064 => "DirectoryNode".to_string(),
        0x0066 => "Amendments".to_string(),
        0x0068 => "FeeSettings".to_string(),
        0x006C => "LedgerHashes".to_string(),
        0x006E => "Escrow".to_string(),
        0x006F => "Offer".to_string(),
        0x0070 => "PayChannel".to_string(),
        0x0072 => "RippleState".to_string(),
        0x0073 => "SignerList".to_string(),
        0x0074 => "Ticket".to_string(),
        0x0076 => "Check".to_string(),
        0x0077 => "DepositPreauth".to_string(),
        0x0078 => "NegativeUNL".to_string(),
        0x0037 => "NFTokenOffer".to_string(),
        0x0050 => "NFTokenPage".to_string(),
        0x0079 => "AMM".to_string(),
        0x007E => "Oracle".to_string(),
        0x007F => "MPTokenIssuance".to_string(),
        0x007C => "MPToken".to_string(),
        _ => format!("Type:0x{:04X}", t),
    }
}

impl<'a> SleProvider for OverlayedDbProvider<'a> {
    fn read(&self, key: &[u8; 32]) -> Option<&[u8]> {
        use std::sync::atomic::Ordering;
        // 1. Overlay (mutations from prior txs in this ledger)
        {
            let ov = self.overlay.lock();
            if let Some(entry) = ov.get(key) {
                match entry {
                    None => return None, // tombstone
                    Some(bytes) => {
                        let mut arena = self.arena.lock();
                        arena.push(bytes.clone());
                        unsafe {
                            let last = arena.last().unwrap();
                            return Some(std::slice::from_raw_parts(last.as_ptr(), last.len()));
                        }
                    }
                }
            }
        }
        // 2. Owned snapshot (validator's own state, pre-ledger).
        // Time this call: it's the RocksDB Get cost we're trying to
        // characterize for the bloom-filter decision. Hit and miss go to
        // separate counters + 6-bucket histograms so we can compute mean
        // and spot bimodal distributions (e.g. SST-bloom-cached "no" vs
        // full disk lookup).
        let t_db = std::time::Instant::now();
        let snap_result = self.snapshot.get(key);
        let elapsed_ns = t_db.elapsed().as_nanos() as u64;
        let bucket = latency_bucket(elapsed_ns);
        if let Ok(Some(data)) = snap_result {
            self.db_hits.fetch_add(1, Ordering::Relaxed);
            self.db_hit_total_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
            self.db_hit_latency_buckets[bucket].fetch_add(1, Ordering::Relaxed);
            let mut arena = self.arena.lock();
            arena.push(data);
            unsafe {
                let last = arena.last().unwrap();
                return Some(std::slice::from_raw_parts(last.as_ptr(), last.len()));
            }
        }
        // Falls through to miss path — record the miss latency too.
        self.db_miss_total_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
        self.db_miss_latency_buckets[bucket].fetch_add(1, Ordering::Relaxed);
        // 3. State.rocks miss. We always increment the total miss counter.
        // Whether we consult RPC (to bucket the miss as legitimate /
        // should_exist / rpc_error) depends on:
        //   a. Per-ledger consult budget — if attached, decrement-and-consult
        //      while > 0. Bounds latency impact under miss spikes.
        //   b. Legacy XRPL_FFI_RPC_FALLBACK env var — pre-budget behavior,
        //      consults on every miss (~50ms each).
        //   c. Neither — return None, no bucketing data collected.
        // Note: bucketing is best-effort. If neither (a) nor (b) is on,
        // rpc_fallbacks still counts the miss, but db_miss_* breakdowns
        // sum to less than rpc_fallbacks (the gap = unbucketed misses).
        self.rpc_fallbacks.fetch_add(1, Ordering::Relaxed);
        let should_consult = match self.rpc_consult_budget {
            Some(budget) => {
                let mut current = budget.load(Ordering::Relaxed);
                loop {
                    if current == 0 {
                        break false;
                    }
                    match budget.compare_exchange_weak(
                        current,
                        current - 1,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break true,
                        Err(c) => current = c,
                    }
                }
            }
            None => self.rpc_fallback_enabled,
        };
        if !should_consult {
            return None;
        }
        let outcome = self.rpc_fallback.read_with_outcome(key);
        match outcome {
            RpcReadOutcome::Hit(bytes) => {
                self.db_miss_should_exist.fetch_add(1, Ordering::Relaxed);
                let type_name = parse_le_type_name(bytes);
                let key_short = &hex::encode_upper(key)[..16];
                *self.fallback_by_le_type.lock().entry(type_name.clone()).or_insert(0) += 1;
                // High-signal ring: cap at 100, drop newest if full to avoid unbounded growth.
                let mut hi = self.should_exist_samples.lock();
                if hi.len() < 100 {
                    hi.push(format!("{type_name}: {key_short}…"));
                }
                // Legacy ring for backwards-compat with existing dashboards.
                let mut samples = self.fallback_samples.lock();
                if samples.len() < 50 {
                    samples.push(format!("{type_name}: {key_short}…"));
                }
                // Plumb the bytes back through the arena so the caller gets
                // a borrow with the provider's lifetime, matching the trait
                // contract. read_with_outcome returned a slice into the
                // RpcProvider's arena, which won't survive its next call.
                let mut arena = self.arena.lock();
                arena.push(bytes.to_vec());
                unsafe {
                    let last = arena.last().unwrap();
                    Some(std::slice::from_raw_parts(last.as_ptr(), last.len()))
                }
            }
            RpcReadOutcome::EntryNotFound => {
                self.db_miss_legitimate.fetch_add(1, Ordering::Relaxed);
                None
            }
            RpcReadOutcome::Exhausted(_) => {
                self.db_miss_rpc_error.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    fn succ(&self, key: &[u8; 32], last: Option<&[u8; 32]>) -> Option<[u8; 32]> {
        // Returns the smallest key strictly greater than `key` (and strictly < `last` if set — exclusive, per rippled's open interval)
        // that exists in the EFFECTIVE post-overlay state. Considers both:
        //   1. snapshot keys (pre-ledger), unless overlay-tombstoned
        //   2. overlay-inserted/-modified keys (this-ledger mutations)
        //
        // The pre-fix version iterated only the snapshot, so when an earlier
        // tx in the same ledger modified or deleted an SLE in a directory the
        // current tx walks (Offer book traversal in particular), libxrpl saw
        // a stale RocksDB neighbor and crossed wrong offers. See
        // diagnostics from ledger 103,679,277 (3 cascade divergences).
        let overlay = self.overlay.lock();

        // Snapshot candidate: first snapshot key strictly > `key`, in bounds,
        // and NOT overlay-tombstoned.
        let mut snapshot_cand: Option<[u8; 32]> = None;
        let iter = self.snapshot.iterator(
            rocksdb::IteratorMode::From(key, rocksdb::Direction::Forward),
        );
        for item in iter {
            let (k, _) = match item {
                Ok(kv) => kv,
                Err(_) => continue,
            };
            if k.len() != 32 { continue; }
            if k.as_ref() <= key.as_slice() { continue; }
            if let Some(last_key) = last {
                // Open interval (key, last): a key == last must NOT be returned, so
                // break as soon as we reach it (not just once we pass it). Matches
                // rippled's ReadView::succ contract (NFTokenHelpers locates a mint's
                // page via succ(first, nftpageMax(owner).next())).
                if k.as_ref() >= last_key.as_slice() { break; }
            }
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&k);
            // Skip if the overlay deleted this SLE in the current ledger.
            if matches!(overlay.get(&arr), Some(None)) { continue; }
            snapshot_cand = Some(arr);
            break;
        }

        // Overlay candidate: smallest overlay key with Some(_) value that is
        // strictly > `key` (and strictly < `last` if set — exclusive, per rippled's open interval). This catches SLEs inserted
        // or modified in the current ledger that are NOT in the snapshot.
        let overlay_cand: Option<[u8; 32]> = overlay
            .iter()
            .filter(|(_, v)| v.is_some())
            .map(|(k, _)| *k)
            .filter(|k| k.as_slice() > key.as_slice())
            .filter(|k| last.map_or(true, |lk| k.as_slice() < lk.as_slice()))
            .min();

        match (snapshot_cand, overlay_cand) {
            (None, None) => None,
            (Some(s), None) => Some(s),
            (None, Some(o)) => Some(o),
            (Some(s), Some(o)) => Some(if o < s { o } else { s }),
        }
    }
}

/// Provider that checks an in-memory overlay first (for cross-tx state within
/// a single ledger), then falls back to RPC. Used by apply_ledger_in_order.
///
/// Overlay values: `Some(bytes)` = modified SLE, `None` = tombstone (deleted
/// this ledger — RPC must NOT be queried for it, since rippled still has the
/// pre-ledger version which is now stale).
pub struct LayeredProvider<'a> {
    overlay: &'a parking_lot::Mutex<std::collections::HashMap<[u8; 32], Option<Vec<u8>>>>,
    fallback: &'a RpcProvider,
    arena: parking_lot::Mutex<Vec<Vec<u8>>>,
}

impl<'a> LayeredProvider<'a> {
    pub fn new(
        overlay: &'a parking_lot::Mutex<std::collections::HashMap<[u8; 32], Option<Vec<u8>>>>,
        fallback: &'a RpcProvider,
    ) -> Self {
        Self {
            overlay,
            fallback,
            arena: parking_lot::Mutex::new(Vec::with_capacity(16)),
        }
    }
}

impl<'a> SleProvider for LayeredProvider<'a> {
    fn read(&self, key: &[u8; 32]) -> Option<&[u8]> {
        // Check overlay first (mutations from prior txs in this ledger)
        {
            let overlay = self.overlay.lock();
            if let Some(entry) = overlay.get(key) {
                match entry {
                    None => return None, // tombstone — do NOT fall back to RPC
                    Some(bytes) => {
                        let mut arena = self.arena.lock();
                        arena.push(bytes.clone());
                        unsafe {
                            let last = arena.last().unwrap();
                            return Some(std::slice::from_raw_parts(last.as_ptr(), last.len()));
                        }
                    }
                }
            }
        }
        // Fallback to RPC
        self.fallback.read(key)
    }

    fn succ(&self, key: &[u8; 32], last: Option<&[u8; 32]>) -> Option<[u8; 32]> {
        // Two candidate streams, exactly like OverlayedDbProvider::succ does
        // with snapshot+overlay. Snapshot the overlay's view up front so the
        // RPC walk below runs without holding the lock:
        //   - tombstoned keys: deleted this ledger, must NOT be resurrected
        //     by the RPC view (which still has the pre-ledger version);
        //   - overlay candidate: smallest live overlay key strictly inside
        //     the open interval (key, last).
        let (tombstones, overlay_cand) = {
            let overlay = self.overlay.lock();
            let tombstones: std::collections::HashSet<[u8; 32]> = overlay
                .iter()
                .filter(|(_, v)| v.is_none())
                .map(|(k, _)| *k)
                .collect();
            let overlay_cand = crate::succ_walk::overlay_succ_candidate(
                overlay.iter().filter(|(_, v)| v.is_some()).map(|(k, _)| k),
                key,
                last,
            );
            (tombstones, overlay_cand)
        };
        crate::succ_walk::layered_succ(
            |probe, l| self.fallback.succ(probe, l),
            |c| tombstones.contains(c),
            overlay_cand,
            key,
            last,
        )
    }
}

/// Live FFI stats for the dashboard.
#[derive(Clone, Default, serde::Serialize)]
pub struct FfiStats {
    pub libxrpl_version: String,
    // Self-test (same hardcoded tx in a loop)
    pub health_checks: u64,
    pub health_passed: u64,
    pub last_ter: i32,
    pub last_ter_name: String,
    pub last_applied: bool,
    pub last_mutations: usize,
    pub last_check_ms: u64,
    // Live mainnet tx processing (parse + preflight)
    pub live_txs_parsed: u64,
    pub live_txs_preflight_ok: u64,
    pub live_txs_preflight_fail: u64,
    pub live_last_type: String,
    pub live_last_hash: String,
    pub live_last_ter: String,
    pub live_ledger_seq: u32,
    pub live_types_seen: std::collections::BTreeMap<String, u64>,
    // Full apply on live mainnet tx (with RPC-fetched state)
    pub live_apply_attempted: u64,
    /// Inner Batch entries skipped by the feed — applied inside their outer Batch.
    pub live_apply_batch_inner_skipped: u64,
    pub live_apply_ok: u64,        // tesSUCCESS
    pub live_apply_claimed: u64,   // tec* (legit claimed failures — rippled also returned these)
    pub live_apply_diverged: u64,  // terPRE_SEQ / tef* / tem* / tel* (our processing issues)
    pub live_apply_failed: u64,    // deprecated — use diverged
    pub live_apply_last_ter: String,
    pub live_apply_last_mutations: usize,
    pub live_apply_last_ms: u64,
    pub live_apply_ter_counts: std::collections::BTreeMap<String, u64>,
    /// Divergence breakdown: "{tx_type}/{ter_name}" → count
    pub live_diverged_by_type: std::collections::BTreeMap<String, u64>,
    /// Whole-ledger verifies skipped by the pre-state era sentinel: the state
    /// we were about to verify against already contained this ledger's
    /// effects (held/re-driven ledger whose earlier write survived — the
    /// 2026-07-15 #105612802 incident) or was missing prior ledgers.
    /// Replaying would produce a meaningless tef*/ter* storm recorded as
    /// false divergences, so the verify is skipped and counted here instead.
    pub verify_skipped_era: u64,
    /// Last era-skip detail: "L{seq} acct_seq={a} tx_seq={t} ({direction})".
    pub verify_skipped_era_last: String,
    /// Silent divergences: our shim returned tesSUCCESS or tec*, but the
    /// network's recorded TransactionResult differed. Total across all
    /// tx_type/our_ter/net_ter combos.
    pub live_apply_silent_diverged: u64,
    /// Silent divergence breakdown: "{tx_type}/{our_ter}->{net_ter}" → count.
    /// Mirrors live_diverged_by_type but for cases the regular divergence
    /// log skips because outcome is "agreement-shaped" (tesSUCCESS / tec*).
    pub silent_diverged_by_pair: std::collections::BTreeMap<String, u64>,
    /// Last-N silent divergences for live dashboard visibility.
    pub silent_diverged_samples: Vec<String>,
    /// Mutation-list divergences: our shim and the network agree on the TER
    /// (both tesSUCCESS or both same tec*) but produced different sets of
    /// state mutations. The BF6C928F class — same outcome, different state
    /// effects (cross-account offer paths, ticket creation count, etc).
    pub live_apply_mutation_diverged: u64,
    /// Mutation divergence breakdown: "{tx_type}/{ter}" → count.
    pub mutation_diverged_by_type: std::collections::BTreeMap<String, u64>,
    /// Last-N mutation divergences. Format:
    /// "L{seq} {tx_type}/{ter} ours={N_keys} net={N_keys} hash"
    pub mutation_diverged_samples: Vec<String>,
    /// Total RPC SLE lookups (hit = found in rippled, miss = not found/error)
    pub rpc_sle_hits: u64,
    pub rpc_sle_misses: u64,
    /// RocksDB-backed SLE lookups (validator's own state, when configured).
    /// db_hits = served from local DB; db_rpc_fallbacks = fell through to RPC.
    pub db_hits: u64,
    pub db_rpc_fallbacks: u64,
    /// State.rocks miss bucketing (populated by OverlayedDbProvider when an
    /// RPC consult budget is attached or XRPL_FFI_RPC_FALLBACK is set).
    /// Sum of these three is `<=` db_rpc_fallbacks; the difference is the
    /// portion of misses that hit the consult-budget cap and were not bucketed.
    /// `legitimate_miss` = rippled also said the object doesn't exist (bloom
    /// filter candidate). `should_exist_miss` = rippled returned bytes,
    /// state.rocks has a gap (read-through cache candidate). `rpc_error` =
    /// retries exhausted, outcome unknown.
    pub db_miss_legitimate: u64,
    pub db_miss_should_exist: u64,
    pub db_miss_rpc_error: u64,
    /// Per-LedgerEntryType breakdown of which SLEs fell through to RPC.
    /// Tells us which classes are missing from state.rocks so we can target
    /// bulk_sync coverage / per-ledger fetch. Currently scoped to the
    /// should_exist bucket (the only bucket where RPC returned bytes).
    pub db_fallback_by_le_type: std::collections::BTreeMap<String, u64>,
    /// Last-50 fallback samples ("AccountRoot: 587E2897…") for the dashboard.
    pub db_fallback_samples: Vec<String>,
    /// Last-100 high-signal should_exist samples for root-cause investigation.
    pub db_miss_should_exist_samples: Vec<String>,
    /// State.rocks lookup cost diagnostic (ns). Pair with db_hits /
    /// db_rpc_fallbacks to compute mean latency. Used to decide whether
    /// an app-layer bloom filter would actually win against RocksDB's
    /// built-in SST bloom (which already serves cheap "no" answers for
    /// most non-existent keys).
    pub db_hit_total_ns: u64,
    pub db_miss_total_ns: u64,
    /// Per-decade ns histograms (≤1μs, ≤10μs, ≤100μs, ≤1ms, ≤10ms, >10ms).
    /// If the miss distribution is concentrated in the ≤1μs bucket, the
    /// SST bloom is already doing the work and adding our own bloom
    /// would be redundant.
    pub db_hit_latency_buckets: [u64; 6],
    pub db_miss_latency_buckets: [u64; 6],
    /// Sample of up to 20 miss keys from the last ledger applied
    pub rpc_sle_miss_samples: Vec<String>,
    /// Sample of up to 10 diverged tx hashes (tx_type/TER/hash) for mainnet lookup
    pub diverged_tx_samples: Vec<String>,
    /// Rolling buffer of the last 50 txs applied by the FFI engine, regardless
    /// of outcome. Format: "L{seq} {tx_type}/{ter_name} {short_hash} {ms}ms mut={N}"
    /// where short_hash is the first 16 chars. Lets dashboards + watch_engine.py
    /// show live per-tx activity without polling a separate endpoint.
    pub recent_tx_samples: Vec<String>,
    /// True when `XRPL_FFI_STAGE3=1` was read at `start_ws_sync` entry. Exposed
    /// via `/api/engine` so dashboards and watch_engine.py can show a big
    /// "STAGE 3: ACTIVE" banner without having to grep the log.
    pub stage3_enabled: bool,
    /// Apply-latency histogram buckets (milliseconds). Cumulative counts
    /// (Prometheus-style: bucket[i] = count of observations ≤ bucket_bound[i]).
    /// Bounds: 1, 2, 5, 10, 25, 50, 100, 250, 500, 1000, +Inf
    pub apply_duration_buckets_ms: [u64; 11],
    pub apply_duration_count: u64,
    pub apply_duration_sum_ms: u64,
    /// Per-tx-type apply counts (independent of TER)
    pub apply_by_type: std::collections::BTreeMap<String, u64>,
    /// Number of ledgers fully applied (for throughput metrics)
    pub ledgers_applied: u64,
    /// Per-round (current ledger) tx type counts — resets each ledger.
    pub round_tx_types: std::collections::BTreeMap<String, u64>,
    pub round_tx_count: u64,
    pub round_ledger_seq: u32,
    /// Sum of fees (in drops) burned across all txs in the current ledger.
    /// Resets each ledger alongside `round_tx_count`. Cumulative across the
    /// process lifetime is in `total_fees_burned_drops`.
    pub round_fees_drops: u64,
    /// Lifetime sum of fees burned by every tx the FFI engine has processed
    /// in this process. Authoritative counterpart to the gossip-inflated
    /// `round_fees` exposed by the peer-relay tracker at the engine level.
    pub total_fees_burned_drops: u64,
    /// Shadow state hash — FFI-derived state vs rippled's account_hash.
    pub shadow_hash_attempted: u64,
    pub shadow_hash_matched: u64,
    pub shadow_hash_mismatched: u64,
    pub shadow_hash_last: String,
    pub shadow_hash_last_network: String,
    pub shadow_hash_last_matched: bool,
    /// Phase B (2026-12-04): under the native writer this compare runs beside the ledger loop, one at a time and
    /// only at the tip. Compares started; ledgers left uncompared because the loop had a backlog (`_behind`) or
    /// the last compare still ran (`_busy`); compares that ended with no overlay (`compare_failed`: their reads
    /// over the limit, a failed replay or pre-ledger read); and the newest finished one's ledger and time, from
    /// its start to its overlay.
    pub compare_started: u64,
    pub compare_skipped_behind: u64,
    pub compare_skipped_busy: u64,
    pub compare_failed: u64,
    pub compare_last_seq: u32,
    pub compare_last_ms: u64,
}

/// Histogram bucket bounds (in milliseconds) for apply latency.
pub const APPLY_LATENCY_BUCKETS_MS: [u64; 10] = [1, 2, 5, 10, 25, 50, 100, 250, 500, 1000];

/// Render FfiStats as a Prometheus OpenMetrics exposition.
///
/// Exposes counters, gauges and one histogram. Labels follow Prometheus
/// conventions (snake_case metric names, value-typed labels).
pub fn render_prometheus(s: &FfiStats) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(4096);

    // libxrpl build info (gauge-as-label trick)
    let _ = writeln!(out, "# HELP xrpl_ffi_build_info libxrpl version info");
    let _ = writeln!(out, "# TYPE xrpl_ffi_build_info gauge");
    let _ = writeln!(
        out,
        "xrpl_ffi_build_info{{libxrpl_version=\"{}\"}} 1",
        escape_label(&s.libxrpl_version)
    );

    // Self-test health (gauge)
    let _ = writeln!(out, "# HELP xrpl_ffi_health_checks_total Self-test runs");
    let _ = writeln!(out, "# TYPE xrpl_ffi_health_checks_total counter");
    let _ = writeln!(out, "xrpl_ffi_health_checks_total {}", s.health_checks);
    let _ = writeln!(out, "# HELP xrpl_ffi_health_passed_total Self-test runs that passed");
    let _ = writeln!(out, "# TYPE xrpl_ffi_health_passed_total counter");
    let _ = writeln!(out, "xrpl_ffi_health_passed_total {}", s.health_passed);

    // Live feed — preflight
    let _ = writeln!(out, "# HELP xrpl_ffi_preflight_total Live mainnet txs run through parse+preflight");
    let _ = writeln!(out, "# TYPE xrpl_ffi_preflight_total counter");
    let _ = writeln!(out, "xrpl_ffi_preflight_total{{result=\"ok\"}} {}", s.live_txs_preflight_ok);
    let _ = writeln!(out, "xrpl_ffi_preflight_total{{result=\"fail\"}} {}", s.live_txs_preflight_fail);
    let _ = writeln!(out, "# HELP xrpl_ffi_parsed_total Live mainnet txs successfully parsed");
    let _ = writeln!(out, "# TYPE xrpl_ffi_parsed_total counter");
    let _ = writeln!(out, "xrpl_ffi_parsed_total {}", s.live_txs_parsed);

    // Live feed — full apply
    let _ = writeln!(out, "# HELP xrpl_ffi_apply_total Apply() calls by result class");
    let _ = writeln!(out, "# TYPE xrpl_ffi_apply_total counter");
    let _ = writeln!(out, "xrpl_ffi_apply_total{{result=\"tesSUCCESS\"}} {}", s.live_apply_ok);
    let _ = writeln!(out, "xrpl_ffi_apply_total{{result=\"tec_claimed\"}} {}", s.live_apply_claimed);
    let _ = writeln!(out, "xrpl_ffi_apply_total{{result=\"diverged\"}} {}", s.live_apply_diverged);
    let _ = writeln!(out, "xrpl_ffi_apply_attempted_total {}", s.live_apply_attempted);
    let _ = writeln!(out, "xrpl_ffi_apply_batch_inner_skipped_total {}", s.live_apply_batch_inner_skipped);

    // Mainnet agreement ratio (gauge)
    let agreed = s.live_apply_ok + s.live_apply_claimed;
    let ratio: f64 = if s.live_apply_attempted > 0 {
        agreed as f64 / s.live_apply_attempted as f64
    } else {
        1.0
    };
    let _ = writeln!(out, "# HELP xrpl_ffi_mainnet_agreement_ratio Fraction of apply() results that matched mainnet (tesSUCCESS + tec*)");
    let _ = writeln!(out, "# TYPE xrpl_ffi_mainnet_agreement_ratio gauge");
    let _ = writeln!(out, "xrpl_ffi_mainnet_agreement_ratio {ratio:.6}");

    // Per-TER counts
    let _ = writeln!(out, "# HELP xrpl_ffi_apply_ter_total Apply() calls by TER code");
    let _ = writeln!(out, "# TYPE xrpl_ffi_apply_ter_total counter");
    for (ter, count) in &s.live_apply_ter_counts {
        let _ = writeln!(out, "xrpl_ffi_apply_ter_total{{ter=\"{}\"}} {}", escape_label(ter), count);
    }

    // Per-tx-type counts
    let _ = writeln!(out, "# HELP xrpl_ffi_apply_by_type_total Apply() calls by tx_type");
    let _ = writeln!(out, "# TYPE xrpl_ffi_apply_by_type_total counter");
    for (ty, count) in &s.apply_by_type {
        let _ = writeln!(out, "xrpl_ffi_apply_by_type_total{{tx_type=\"{}\"}} {}", escape_label(ty), count);
    }

    // Divergence breakdown (tx_type × TER)
    let _ = writeln!(out, "# HELP xrpl_ffi_diverged_total Diverged apply results by tx_type and TER");
    let _ = writeln!(out, "# TYPE xrpl_ffi_diverged_total counter");
    for (combo, count) in &s.live_diverged_by_type {
        if let Some((ty, ter)) = combo.split_once('/') {
            let _ = writeln!(
                out,
                "xrpl_ffi_diverged_total{{tx_type=\"{}\",ter=\"{}\"}} {}",
                escape_label(ty), escape_label(ter), count
            );
        }
    }

    // Silent divergences (our tesSUCCESS/tec* vs network's different result)
    let _ = writeln!(out, "# HELP xrpl_ffi_silent_diverged_total Apply() outcomes that disagreed with network's recorded TransactionResult while still being tesSUCCESS or tec* on our side");
    let _ = writeln!(out, "# TYPE xrpl_ffi_silent_diverged_total counter");
    let _ = writeln!(out, "xrpl_ffi_silent_diverged_total {}", s.live_apply_silent_diverged);
    let _ = writeln!(out, "# HELP xrpl_ffi_silent_diverged_by_pair_total Silent divergences by tx_type, our_ter, net_ter");
    let _ = writeln!(out, "# TYPE xrpl_ffi_silent_diverged_by_pair_total counter");
    for (combo, count) in &s.silent_diverged_by_pair {
        // combo format: "{tx_type}/{our_ter}->{net_ter}"
        if let Some((ty, rest)) = combo.split_once('/') {
            if let Some((ours, net)) = rest.split_once("->") {
                let _ = writeln!(
                    out,
                    "xrpl_ffi_silent_diverged_by_pair_total{{tx_type=\"{}\",our_ter=\"{}\",net_ter=\"{}\"}} {}",
                    escape_label(ty), escape_label(ours), escape_label(net), count
                );
            }
        }
    }

    // Mutation-list divergences (TER agrees but mutation set differs)
    let _ = writeln!(out, "# HELP xrpl_ffi_mutation_diverged_total Apply() results where TER matched network but mutation set differed (BF6C928F class)");
    let _ = writeln!(out, "# TYPE xrpl_ffi_mutation_diverged_total counter");
    let _ = writeln!(out, "xrpl_ffi_mutation_diverged_total {}", s.live_apply_mutation_diverged);
    let _ = writeln!(out, "# HELP xrpl_ffi_mutation_diverged_by_type_total Mutation divergences by tx_type, ter");
    let _ = writeln!(out, "# TYPE xrpl_ffi_mutation_diverged_by_type_total counter");
    for (combo, count) in &s.mutation_diverged_by_type {
        if let Some((ty, ter)) = combo.split_once('/') {
            let _ = writeln!(
                out,
                "xrpl_ffi_mutation_diverged_by_type_total{{tx_type=\"{}\",ter=\"{}\"}} {}",
                escape_label(ty), escape_label(ter), count
            );
        }
    }

    // Apply-latency histogram (convert ms → seconds for Prometheus convention)
    let _ = writeln!(out, "# HELP xrpl_ffi_apply_duration_seconds Apply() latency in seconds");
    let _ = writeln!(out, "# TYPE xrpl_ffi_apply_duration_seconds histogram");
    for (i, bound_ms) in APPLY_LATENCY_BUCKETS_MS.iter().enumerate() {
        let le = *bound_ms as f64 / 1000.0;
        let _ = writeln!(
            out,
            "xrpl_ffi_apply_duration_seconds_bucket{{le=\"{le}\"}} {}",
            s.apply_duration_buckets_ms[i]
        );
    }
    let _ = writeln!(
        out,
        "xrpl_ffi_apply_duration_seconds_bucket{{le=\"+Inf\"}} {}",
        s.apply_duration_buckets_ms[10]
    );
    let _ = writeln!(
        out,
        "xrpl_ffi_apply_duration_seconds_sum {:.3}",
        s.apply_duration_sum_ms as f64 / 1000.0
    );
    let _ = writeln!(out, "xrpl_ffi_apply_duration_seconds_count {}", s.apply_duration_count);

    // RPC provider
    let _ = writeln!(out, "# HELP xrpl_ffi_rpc_sle_lookups_total SLE lookups via rippled RPC");
    let _ = writeln!(out, "# TYPE xrpl_ffi_rpc_sle_lookups_total counter");
    let _ = writeln!(out, "xrpl_ffi_rpc_sle_lookups_total{{result=\"hit\"}} {}", s.rpc_sle_hits);
    let _ = writeln!(out, "xrpl_ffi_rpc_sle_lookups_total{{result=\"miss\"}} {}", s.rpc_sle_misses);

    // RocksDB provider (if validator has local state available)
    let _ = writeln!(out, "# HELP xrpl_ffi_db_sle_lookups_total SLE lookups via local RocksDB snapshot");
    let _ = writeln!(out, "# TYPE xrpl_ffi_db_sle_lookups_total counter");
    let _ = writeln!(out, "xrpl_ffi_db_sle_lookups_total{{result=\"hit\"}} {}", s.db_hits);
    let _ = writeln!(out, "xrpl_ffi_db_sle_lookups_total{{result=\"rpc_fallback\"}} {}", s.db_rpc_fallbacks);
    let _ = writeln!(out, "xrpl_ffi_db_sle_lookups_total{{result=\"legitimate_miss\"}} {}", s.db_miss_legitimate);
    let _ = writeln!(out, "xrpl_ffi_db_sle_lookups_total{{result=\"should_exist_miss\"}} {}", s.db_miss_should_exist);
    let _ = writeln!(out, "xrpl_ffi_db_sle_lookups_total{{result=\"rpc_error\"}} {}", s.db_miss_rpc_error);

    // Ledger progress
    let _ = writeln!(out, "# HELP xrpl_ffi_ledgers_applied_total Ledgers fully applied via FFI");
    let _ = writeln!(out, "# TYPE xrpl_ffi_ledgers_applied_total counter");
    let _ = writeln!(out, "xrpl_ffi_ledgers_applied_total {}", s.ledgers_applied);
    let _ = writeln!(out, "# HELP xrpl_ffi_live_ledger_seq Most recent ledger sequence fed through FFI");
    let _ = writeln!(out, "# TYPE xrpl_ffi_live_ledger_seq gauge");
    let _ = writeln!(out, "xrpl_ffi_live_ledger_seq {}", s.live_ledger_seq);

    out
}

/// Escape a Prometheus label value per OpenMetrics rules.
fn escape_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out
}

/// Append-only JSONL log for every diverged tx. Survives restarts.
///
/// One record per divergence. Opening the file is lazy + per-line flushed
/// so readers can tail it live. Path defaults to logs/divergences.jsonl
/// under the cwd; override via XRPL_FFI_DIVERGENCE_LOG env var.
pub struct DivergenceLog {
    path: std::path::PathBuf,
    file: parking_lot::Mutex<Option<std::fs::File>>,
}

impl DivergenceLog {
    pub fn new() -> Self {
        let path = std::env::var("XRPL_FFI_DIVERGENCE_LOG")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("logs/divergences.jsonl"));
        Self { path, file: parking_lot::Mutex::new(None) }
    }

    /// Construct a log writing to an explicit path. Used for the silent
    /// divergence log (`logs/silent_divergences.jsonl`) so it's separate
    /// from the main ter*/tef* divergence log.
    pub fn with_path(path: std::path::PathBuf) -> Self {
        Self { path, file: parking_lot::Mutex::new(None) }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Append `line` (a serde_json::Value) to the log file. Swallows I/O
    /// errors — divergence recording must never crash the apply loop.
    fn write_line(&self, line: &serde_json::Value) {
        use std::io::Write;
        let mut guard = self.file.lock();
        if guard.is_none() {
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let opened = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path);
            if let Ok(f) = opened {
                *guard = Some(f);
            } else {
                return;
            }
        }
        if let Some(f) = guard.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }

    /// Record one ter*/tef*/etc divergence (our outcome wasn't tesSUCCESS
    /// or tec*).
    pub fn record(
        &self,
        ledger_seq: u32,
        tx_hash: &str,
        tx_type: &str,
        our_ter: &str,
        duration_ms: u64,
        fatal: &str,
    ) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.write_line(&serde_json::json!({
            "ts": ts,
            "ledger_seq": ledger_seq,
            "tx_hash": tx_hash,
            "tx_type": tx_type,
            "our_ter": our_ter,
            "duration_ms": duration_ms,
            "fatal": fatal,
        }));
    }

    /// Record a silent divergence: our shim returned a tesSUCCESS or tec*
    /// (so the existing record() didn't fire), but the network's recorded
    /// TransactionResult was different. The interesting case is our `tec*`
    /// vs network's `tesSUCCESS` — see ffi_engine.rs apply_ledger_in_order
    /// docs and the Apr 2026 ticket-threading investigation.
    pub fn record_silent(
        &self,
        ledger_seq: u32,
        tx_hash: &str,
        tx_type: &str,
        our_ter: &str,
        net_ter: &str,
        duration_ms: u64,
        fatal: &str,
    ) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.write_line(&serde_json::json!({
            "ts": ts,
            "ledger_seq": ledger_seq,
            "tx_hash": tx_hash,
            "tx_type": tx_type,
            "our_ter": our_ter,
            "net_ter": net_ter,
            "duration_ms": duration_ms,
            "fatal": fatal,
        }));
    }

    /// Record a mutation-list divergence: same TER on both sides but
    /// different sets of state mutations.
    /// `missing_in_ours` = network had it but we didn't.
    /// `extra_in_ours`   = we produced it but network didn't.
    /// Each entry is "{kind}:{key_hex}" where kind ∈ {C, M, D}.
    pub fn record_mutation_diff(
        &self,
        ledger_seq: u32,
        tx_hash: &str,
        tx_type: &str,
        ter: &str,
        ours_count: usize,
        net_count: usize,
        missing_in_ours: &[String],
        extra_in_ours: &[String],
    ) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.write_line(&serde_json::json!({
            "ts": ts,
            "ledger_seq": ledger_seq,
            "tx_hash": tx_hash,
            "tx_type": tx_type,
            "ter": ter,
            "ours_count": ours_count,
            "net_count": net_count,
            "missing_in_ours": missing_in_ours,
            "extra_in_ours": extra_in_ours,
        }));
    }
}

impl Default for DivergenceLog {
    fn default() -> Self {
        Self::new()
    }
}

/// Extract the fee (in drops) from a serialized XRPL transaction.
///
/// In canonical XRPL binary form, sfFee (type 6, field 8) is encoded as
/// field code 0x68 followed by an 8-byte STAmount in native-XRP form. The
/// high byte of that 8-byte block has the layout:
///
/// ```text
/// bit 7 (0x80) = 0 → native XRP (clear) / 1 → IOU
/// bit 6 (0x40) = 1 → positive       / 0 → negative
/// bits 5..0    = top 6 bits of the 62-bit drops value
/// ```
///
/// Fees are always native and positive, so the high byte is `0x40 | (top6)`.
/// The 2-byte pattern `[0x68, 0x4_]` (where the second byte's top two bits
/// are exactly `01`) is far more selective than scanning for `0x68` alone —
/// random `0x68` bytes inside SigningPubKey or TxnSignature blobs almost
/// never have the matching native-positive flag in the next byte.
///
/// Canonical field order also puts sfFee BEFORE sfSigningPubKey and
/// sfTxnSignature in the binary tx, so the first hit when scanning forward
/// is overwhelmingly the real fee. Returns the fee in drops, or `None` if
/// no plausible match is found.
/// Scan a serialized AccountRoot SLE for the `Sequence` field (UInt32 field 4,
/// `0x24` then 4 big-endian bytes) without a full SLE parse. Walks the
/// canonical field prefix — LedgerEntryType (0x11), then the UInt32 fields
/// before it (Flags, 0x22) — exactly as `scan_sequence_in_tx` walks a
/// transaction's, and returns None on any other field or truncation. A byte
/// search for 0x24 read the Flags instead whenever they carry that byte
/// (2026-09-29, #107314806: Flags 0x24000000 read as Sequence 36, a false era
/// mismatch). Used by the era sentinel and the ffi-diag sequence lines.
pub fn scan_sequence_in_account_root(data: &[u8]) -> Option<u32> {
    let mut i = 0usize;
    while i < data.len() {
        match data[i] {
            0x11 => i += 3,               // LedgerEntryType: u16
            0x21 | 0x22 | 0x23 => i += 5, // UInt32 fields 1-3 (Flags): u32
            0x24 => return Some(u32::from_be_bytes(data.get(i + 1..i + 5)?.try_into().ok()?)),
            _ => return None, // unexpected field before Sequence — inconclusive
        }
    }
    None
}

/// Extract the Sequence field from a serialized transaction blob.
/// Walks the canonical UInt-field prefix — TransactionType (0x12), then any
/// of NetworkID (0x21) / Flags (0x22) / SourceTag (0x23) — until sfSequence
/// (0x24). Returns None on any unexpected field or truncation; callers treat
/// that as "sentinel unavailable", never as an error. Ticket-based txs carry
/// Sequence == 0 (present but zero) — callers skip those for era checks.
pub fn scan_sequence_in_tx(tx: &[u8]) -> Option<u32> {
    let mut i = 0usize;
    while i < tx.len() {
        match tx[i] {
            0x12 => i += 3,               // TransactionType: u16
            0x21 | 0x22 | 0x23 => i += 5, // NetworkID / Flags / SourceTag: u32
            0x24 => {
                if i + 5 > tx.len() {
                    return None;
                }
                return Some(u32::from_be_bytes([
                    tx[i + 1],
                    tx[i + 2],
                    tx[i + 3],
                    tx[i + 4],
                ]));
            }
            _ => return None, // unexpected field before Sequence — inconclusive
        }
    }
    None
}

/// Parse the missing-SLE key out of a `tefBAD_LEDGER` fatal message from
/// libxrpl's `DeleteAccount` path. Looks for the literal
/// `"has index to object that is missing: "` marker followed by 64 hex chars.
///
/// Used by the tefBAD_LEDGER recovery path in `apply_ledger_in_order` to
/// close state.rocks completeness gaps on demand.
pub fn parse_missing_index_from_fatal(fatal: &str) -> Option<[u8; 32]> {
    const MARKER: &str = "has index to object that is missing: ";
    let pos = fatal.find(MARKER)?;
    let hex_start = pos + MARKER.len();
    let hex_str = fatal.get(hex_start..hex_start + 64)?;
    let bytes = hex::decode(hex_str).ok()?;
    if bytes.len() != 32 { return None; }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    Some(arr)
}

pub fn extract_fee_drops(tx_bytes: &[u8]) -> Option<u64> {
    if tx_bytes.len() < 9 {
        return None;
    }
    let end = tx_bytes.len() - 9;
    for i in 0..=end {
        if tx_bytes[i] == 0x68 && (tx_bytes[i + 1] & 0xC0) == 0x40 {
            let mut val: u64 = ((tx_bytes[i + 1] & 0x3F) as u64) << 56;
            val |= (tx_bytes[i + 2] as u64) << 48;
            val |= (tx_bytes[i + 3] as u64) << 40;
            val |= (tx_bytes[i + 4] as u64) << 32;
            val |= (tx_bytes[i + 5] as u64) << 24;
            val |= (tx_bytes[i + 6] as u64) << 16;
            val |= (tx_bytes[i + 7] as u64) << 8;
            val |= tx_bytes[i + 8] as u64;
            return Some(val);
        }
    }
    None
}

/// Extract the sender's AccountRoot keylet from a serialized XRPL transaction.
///
/// In canonical XRPL binary form, sfAccount is encoded as:
///     [0x81] [0x14] [20 bytes of AccountID]
///
/// where 0x81 is the field code (type 8 / field 1) and 0x14 (20) is the
/// VL-encoded length. We scan for this 2-byte pattern rather than just 0x81
/// because random 0x81 bytes commonly appear inside SigningPubKey (33 bytes)
/// and TxnSignature (~70 bytes), which canonically come BEFORE sfAccount in
/// the serialized tx.
///
/// Returns the AccountRoot SLE keylet (`sha512_half(0x0061 || account_id)[..32]`),
/// ready for direct use with the SLE provider.
pub fn extract_sender_account_root_key(tx_bytes: &[u8]) -> Option<[u8; 32]> {
    if tx_bytes.len() < 22 {
        return None;
    }
    let end = tx_bytes.len() - 22;
    for i in 0..=end {
        if tx_bytes[i] == 0x81 && tx_bytes[i + 1] == 0x14 {
            use sha2::{Digest, Sha512};
            let mut h = Sha512::new();
            h.update([0x00u8, 0x61]); // account root keylet prefix
            h.update(&tx_bytes[i + 2..i + 22]);
            let hash = h.finalize();
            let mut key = [0u8; 32];
            key.copy_from_slice(&hash[..32]);
            return Some(key);
        }
    }
    None
}

pub type SharedFfiStats = Arc<Mutex<FfiStats>>;

pub fn new_stats() -> SharedFfiStats {
    Arc::new(Mutex::new(FfiStats {
        libxrpl_version: libxrpl_version(),
        ..Default::default()
    }))
}

/// Hardcoded mainnet Payment tx for self-test (matches Rust integration test).
/// Hash: 39077702C3FCE0DDC5693065FC0DA35576E4D0112FDEA08D6CAD099074033ABA
const HEALTH_TX_HEX: &str = concat!(
    "12000022800000002404E59B6E61400000000000000A68400000000000000F",
    "732103ECD7DE6564273713EE4EA28A1F4522B3B480F66DC903EB4E5309D32F",
    "633A6DAC74463044022074B318BE47C213C5B9A57341A454033D3CDF97FBB6",
    "998FDA654B4F879A9C1C6502204F520B978C98C8F857B8111FD5E00E94EE16",
    "A2C503EF522FDFA7B0131201051A8114E5A5902FEBDA49C3BDE5B7E4522C62",
    "F3D49E4666831492BD9E89265D9F5853BF1AAB400766CDDBDAEC3CF9EA7D1D",
    "526566657272616C207265776172642066726F6D204D61676E65746963E1F1"
);
const HEALTH_SENDER_KEY: &str =
    "CED60F22A245F8DE393F2351C5097A81836153584DC3C24B803FA1B9906A506A";
const HEALTH_SENDER_SLE: &str = concat!(
    "11006122000000002404E59B6E25062910882D0000000055B8E0C782ADB99C",
    "79445A6C72A3553C6FFD6E7BC529A906DF6FEEE09F439EADFA62400000000776FE378",
    "114E5A5902FEBDA49C3BDE5B7E4522C62F3D49E4666"
);
const HEALTH_DEST_KEY: &str =
    "5180078F1F6E062E4F01B17D6D05E734DF5976F0EDB187ED9EBF652A6F47D28D";
const HEALTH_DEST_SLE: &str = concat!(
    "1100612200000000240432660C2506290E532D00000012553059070AA6AB0E",
    "4DEAC9CEE66914270E0FAD957168D465B657C359132498A644",
    "62400000000C234F9F8",
    "11492BD9E89265D9F5853BF1AAB400766CDDBDAEC3C"
);

fn hex_to_array32(s: &str) -> [u8; 32] {
    let v = hex::decode(s).unwrap();
    let mut a = [0u8; 32];
    a.copy_from_slice(&v);
    a
}

/// Run a full FFI self-test: parse → preflight → apply with mutations.
/// Returns true if all 3 stages succeed with the expected results.
pub fn health_check(stats: &SharedFfiStats) -> bool {
    let t0 = std::time::Instant::now();

    let tx = match hex::decode(HEALTH_TX_HEX) {
        Ok(v) => v,
        Err(_) => return false,
    };

    // Parse
    let parsed = match parse_tx(&tx) {
        Some(p) => p,
        None => {
            let mut s = stats.lock();
            s.health_checks += 1;
            s.last_ter_name = "parse_failed".into();
            return false;
        }
    };
    if parsed.tx_type != "Payment" {
        return false;
    }

    // Preflight
    let pf = preflight(&tx, &[], 0, 0);
    if !pf.is_success() {
        let mut s = stats.lock();
        s.health_checks += 1;
        s.last_ter = pf.ter;
        s.last_ter_name = pf.ter_name;
        return false;
    }

    // Apply with in-memory provider (production would use RocksDbProvider)
    let mut provider = MemoryProvider::new();
    provider.insert(
        hex_to_array32(HEALTH_SENDER_KEY),
        hex::decode(HEALTH_SENDER_SLE).unwrap(),
    );
    provider.insert(
        hex_to_array32(HEALTH_DEST_KEY),
        hex::decode(HEALTH_DEST_SLE).unwrap(),
    );

    let ledger = LedgerInfo {
        seq: 103354511,
        parent_close_time: 797193960,
        close_time_resolution: 10,
        total_drops: 99985687626634189,
        parent_hash: [0u8; 32],
        base_fee_drops: 10,
        reserve_drops: 10_000_000,
        increment_drops: 2_000_000,
    };

    let outcome = match apply_with_mutations(&tx, &[], &ledger, &provider, 0, 0) {
        Some(o) => o,
        None => return false,
    };

    let elapsed_ms = t0.elapsed().as_micros() as u64 / 1000;
    let passed = outcome.is_success() && outcome.applied && outcome.mutations.len() == 2;

    let mut s = stats.lock();
    s.health_checks += 1;
    if passed {
        s.health_passed += 1;
    }
    s.last_ter = outcome.ter;
    s.last_ter_name = outcome.ter_name;
    s.last_applied = outcome.applied;
    s.last_mutations = outcome.mutations.len();
    s.last_check_ms = elapsed_ms;
    passed
}

/// Process a single live mainnet tx: parse + preflight via FFI, update stats.
/// Does NOT call apply (no state access). Just validates signature + format
/// against libxrpl's canonical rules.
pub fn process_live_tx(stats: &SharedFfiStats, tx_bytes: &[u8], ledger_seq: u32) {
    let parsed = match parse_tx(tx_bytes) {
        Some(p) => p,
        None => return,
    };
    let pf = preflight(tx_bytes, &[], 0, 0);

    let mut s = stats.lock();
    s.live_txs_parsed += 1;
    if pf.is_success() {
        s.live_txs_preflight_ok += 1;
    } else {
        s.live_txs_preflight_fail += 1;
    }
    s.live_last_type = parsed.tx_type.clone();
    s.live_last_hash = hex::encode_upper(parsed.hash);
    s.live_last_ter = pf.ter_name.clone();
    s.live_ledger_seq = ledger_seq;
    *s.live_types_seen.entry(parsed.tx_type).or_insert(0) += 1;
}

/// Apply an entire ledger's worth of txs IN ORDER through libxrpl via FFI.
///
/// Each tx sees the state left by prior txs in the same ledger (sender's
/// sequence is bumped between applications, etc). This eliminates spurious
/// terPRE_SEQ failures that occur when applying txs in isolation.
///
/// - `txs_in_order`: binary tx blobs sorted by TransactionIndex
/// - `ledger_seq`: sequence of the ledger these txs close
/// - `rpc_url`: rippled RPC for pre-state lookups
/// - `amendments`: active amendment feature IDs
/// Accumulated mutations from a full ledger apply. Keys map to `Some(data)`
/// for created/modified SLEs, `None` for deleted (tombstoned) SLEs.
pub type LedgerOverlay = std::collections::HashMap<[u8; 32], Option<Vec<u8>>>;


/// Resolve the pre-apply bytes for each Modified mutation through the SAME
/// layered chain the apply used: the overlay slot first (a tombstone means
/// the entry was deleted earlier in this ledger — never fall through past
/// it), then the pre-ledger base via `base_lookup` (RocksDB snapshot on the
/// DB path, era-pinned RPC fallback on the standalone path). Keys whose
/// pre-state can't be resolved are absent from the result — the comparison
/// then keeps the node (a false-positive divergence beats a silently wrong
/// filter). Created/Deleted mutations are never captured: they cannot be
/// no-ops.
pub fn capture_pre_state_for_modified(
    mutations: &[xrpl_ffi::SleMutation],
    overlay: &std::collections::HashMap<[u8; 32], Option<Vec<u8>>>,
    base_lookup: impl Fn(&[u8; 32]) -> Option<Vec<u8>>,
) -> std::collections::HashMap<[u8; 32], Vec<u8>> {
    let mut pre_state: std::collections::HashMap<[u8; 32], Vec<u8>> =
        std::collections::HashMap::new();
    for m in mutations {
        if !matches!(m.kind, xrpl_ffi::MutationKind::Modified)
            || pre_state.contains_key(&m.key)
        {
            continue;
        }
        let pre = match overlay.get(&m.key) {
            // Overlay slot exists: use it verbatim. A tombstone (None) means
            // the entry was deleted earlier this ledger — the base still has
            // the stale pre-ledger version, so it must NOT be consulted.
            Some(slot) => slot.clone(),
            None => base_lookup(&m.key),
        };
        if let Some(bytes) = pre {
            pre_state.insert(m.key, bytes);
        }
    }
    pre_state
}

pub fn mutation_kind_byte(k: &xrpl_ffi::MutationKind) -> u8 {
    match k {
        xrpl_ffi::MutationKind::Created => 0,
        xrpl_ffi::MutationKind::Modified => 1,
        xrpl_ffi::MutationKind::Deleted => 2,
    }
}

/// Build the comparison set of (key-hex, kind-byte) from our mutations,
/// dropping no-op Modifieds: rippled's meta-build skips entries whose post
/// bytes equal the pre bytes (ApplyStateTable.cpp:155 — `*curNode ==
/// *origNode`) while libxrpl still emits them via rawReplace. Only this
/// diagnostic set is filtered — `outcome.mutations` and overlay threading
/// are untouched. A Modified with no captured pre-state is kept.
/// One serialized AMOUNT field body as a signed decimal.
///
/// XRP is 8 bytes, bit 63 clear, bit 62 the sign. An IOU is 48 bytes: bit 63
/// set, bit 62 the sign, bits 54-61 the exponent offset by 97, bits 0-53 the
/// mantissa. Zero is the canonical 0x8000000000000000 and falls out as 0.0.
fn amount_value(b: &[u8]) -> Option<f64> {
    match b.len() {
        8 => {
            let raw = u64::from_be_bytes(b.try_into().ok()?);
            let drops = (raw & 0x3FFF_FFFF_FFFF_FFFF) as f64;
            Some(if raw & 0x4000_0000_0000_0000 != 0 { drops } else { -drops })
        }
        48 => {
            let raw = u64::from_be_bytes(b[..8].try_into().ok()?);
            if raw & 0x8000_0000_0000_0000 == 0 {
                return None;
            }
            let mant = (raw & 0x003F_FFFF_FFFF_FFFF) as f64;
            if mant == 0.0 {
                return Some(0.0);
            }
            let exp = ((raw >> 54) & 0xFF) as i32 - 97;
            let sign = if raw & 0x4000_0000_0000_0000 != 0 { 1.0 } else { -1.0 };
            Some(sign * mant * 10f64.powi(exp))
        }
        _ => None,
    }
}

/// Every AMOUNT field in a serialized SLE, as (field code, value).
///
/// Canonical field order sorts by type code, so every type-6 field precedes
/// the first VL-encoded one (type >= 7) — which means a walk that skips only
/// the fixed-width types ahead of it reads ALL of them and can stop dead at
/// the first VL field. `offer_books::scan_two_amounts` leans on the same
/// property. Field codes that matter here: 2 Balance, 4 TakerPays, 5 TakerGets.
fn sle_amounts(sle: &[u8]) -> Vec<(u8, f64)> {
    use crate::offer_books::read_field_header;
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < sle.len() {
        let Some((ty, field, hl)) = read_field_header(sle, pos) else { break };
        pos += hl;
        match ty {
            1 => pos += 2,
            2 => pos += 4,
            3 => pos += 8,
            4 => pos += 16,
            5 => pos += 32,
            6 => {
                let len = if pos < sle.len() && sle[pos] & 0x80 == 0 { 8 } else { 48 };
                if pos + len > sle.len() {
                    break;
                }
                if let Some(v) = amount_value(&sle[pos..pos + len]) {
                    out.push((field, v));
                }
                pos += len;
            }
            // type >= 7 is VL-encoded and every amount is already behind us.
            _ => break,
        }
    }
    out
}

pub fn build_ours_mutation_set(
    mutations: &[xrpl_ffi::SleMutation],
    pre_state_for_modified: &std::collections::HashMap<[u8; 32], Vec<u8>>,
) -> std::collections::HashSet<(String, u8)> {
    mutations
        .iter()
        .filter(|m| {
            if !matches!(m.kind, xrpl_ffi::MutationKind::Modified) {
                return true;
            }
            match pre_state_for_modified.get(&m.key) {
                Some(pre_bytes) => pre_bytes != &m.data, // keep iff actually changed
                None => true, // no pre-state captured → can't tell, keep it
            }
        })
        .map(|m| (hex::encode_upper(m.key), mutation_kind_byte(&m.kind)))
        .collect()
}

/// Network-specific apply parameters. Defaults are mainnet; testnet/devnet
/// fixtures carry their own values (captured by fetch_ledger_fixture.py from
/// `server_state`) so parity probes replay under the right rules — built for
/// pre-training the replay lane on amendment traffic (e.g. LendingProtocol)
/// before mainnet activation.
pub struct NetParams {
    pub network_id: u32,
    pub base_fee_drops: u64,
    pub reserve_drops: u64,
    pub increment_drops: u64,
}

impl Default for NetParams {
    fn default() -> Self {
        Self {
            network_id: 0,
            base_fee_drops: 10,
            reserve_drops: 1_000_000,  // Mainnet: 1 XRP
            increment_drops: 200_000,  // Mainnet: 0.2 XRP
        }
    }
}

/// Mainnet-parameter wrapper — every existing caller keeps this signature.
/// It has no inner entries' ParentBatchIDs to pass, so a Batch's filed inners
/// are attributed by ledger order (`native_apply::batch_inner_owners`).
#[allow(clippy::too_many_arguments)]
pub fn apply_ledger_in_order(
    stats: &SharedFfiStats,
    txs_in_order: &[Vec<u8>],
    ledger_seq: u32,
    rpc_urls: &[String],
    amendments: &[[u8; 32]],
    parent_hash: [u8; 32],
    parent_close_time: u32,
    close_resolution: u8,
    total_drops: u64,
    divergence_log: Option<&DivergenceLog>,
    db_snapshot: Option<&OwnedSnapshot>,
    silent_divergence_log: Option<&DivergenceLog>,
    expected_outcomes: Option<&std::collections::HashMap<String, String>>,
    mutation_divergence_log: Option<&DivergenceLog>,
    expected_mutations: Option<&std::collections::HashMap<String, Vec<(String, u8)>>>,
) -> LedgerOverlay {
    apply_ledger_in_order_with_net(
        stats, txs_in_order, ledger_seq, rpc_urls, amendments, parent_hash,
        parent_close_time, close_resolution, total_drops, divergence_log, db_snapshot,
        silent_divergence_log, expected_outcomes, mutation_divergence_log,
        expected_mutations, None, None, &NetParams::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn apply_ledger_in_order_with_net(
    stats: &SharedFfiStats,
    txs_in_order: &[Vec<u8>],
    ledger_seq: u32,
    rpc_urls: &[String],
    amendments: &[[u8; 32]],
    parent_hash: [u8; 32],
    parent_close_time: u32,
    // Ledger `ledger_seq`'s OWN close-time resolution (its header's): libxrpl applies the ledger's transactions
    // with header().closeTime = parent close + this (Ledger.cpp:262-278; read by OracleSet and LoanSet).
    close_resolution: u8,
    total_drops: u64,
    divergence_log: Option<&DivergenceLog>,
    db_snapshot: Option<&OwnedSnapshot>,
    silent_divergence_log: Option<&DivergenceLog>,
    expected_outcomes: Option<&std::collections::HashMap<String, String>>,
    mutation_divergence_log: Option<&DivergenceLog>,
    expected_mutations: Option<&std::collections::HashMap<String, Vec<(String, u8)>>>,
    // Each Batch inner entry's ParentBatchID (inner hash -> outer hash, upper-case
    // hex), from the same metadata as `expected_mutations`: which outer FILED the
    // inner, where several outers carry it. `None` falls back to ledger order.
    batch_parents: Option<&std::collections::HashMap<String, String>>,
    // DX_VALCHECK for the ORACLE leg: tx hash -> node key -> mainnet FinalFields.
    // Lets the value comparison run against what libxrpl itself produced, which
    // is the only way to tell an engine defect from a pre-state one at value
    // level. `None` everywhere except parity_probe.
    expected_fields: Option<&std::collections::HashMap<String, std::collections::HashMap<String, serde_json::Value>>>,
    net: &NetParams,
) -> LedgerOverlay {
    let fallback = RpcProvider::with_endpoints(rpc_urls.to_vec(), ledger_seq.saturating_sub(1));

    // Era sentinel (2026-07-15, #105612802): if the pre-state we're about to
    // verify against already contains this ledger's effects (a held/re-driven
    // ledger whose earlier write survived) — or is missing prior ledgers —
    // replaying produces a meaningless tef*/ter* storm that lands in the
    // divergence log as false positives. Check the first Sequence-bearing tx:
    // at a true pre-ledger boundary its sender's AccountRoot.Sequence equals
    // the tx's Sequence (a ledger never includes a seq-based tx otherwise).
    // On mismatch: skip the whole verify, log ONE loud line, count it in
    // stats — and write nothing to the divergence logs.
    for tx_bytes in txs_in_order {
        let Some(tx_seq) = scan_sequence_in_tx(tx_bytes) else { continue };
        if tx_seq == 0 {
            continue; // ticket-based tx: carries no era signal
        }
        let Some(sender_key) = extract_sender_account_root_key(tx_bytes) else { continue };
        let acct_bytes: Option<Vec<u8>> = match db_snapshot {
            Some(snap) => snap.get(&sender_key).ok().flatten(),
            None => fallback.read(&sender_key).map(|b| b.to_vec()),
        };
        let Some(acct_seq) = acct_bytes.as_deref().and_then(scan_sequence_in_account_root) else {
            break; // sender unreadable — sentinel inconclusive, proceed unguarded
        };
        if acct_seq != tx_seq {
            let dir = if acct_seq > tx_seq {
                "state already past this ledger"
            } else {
                "state behind this ledger"
            };
            eprintln!(
                "[ffi] #{ledger_seq}: PRE-STATE ERA MISMATCH (sender seq={acct_seq} vs tx seq={tx_seq}) — {dir}; verify skipped, no divergences logged"
            );
            let mut s = stats.lock();
            s.verify_skipped_era += 1;
            s.verify_skipped_era_last =
                format!("L{ledger_seq} acct_seq={acct_seq} tx_seq={tx_seq} ({dir})");
            return LedgerOverlay::new();
        }
        break; // first seq-bearing tx checked clean — era OK, proceed
    }

    let overlay: parking_lot::Mutex<std::collections::HashMap<[u8; 32], Option<Vec<u8>>>> =
        parking_lot::Mutex::new(std::collections::HashMap::new());
    // A header that carried no resolution (0 is none) gets the usual 10, as the native leg does (`apply_ledger`).
    let close_time_resolution = if close_resolution == 0 {
        eprintln!("[ffi] #{ledger_seq}: the header carries no close-time resolution — using 10");
        10
    } else {
        u32::from(close_resolution)
    };
    let ledger = LedgerInfo {
        seq: ledger_seq,
        parent_close_time,
        close_time_resolution,
        total_drops,
        parent_hash,
        base_fee_drops: net.base_fee_drops,
        reserve_drops: net.reserve_drops,
        increment_drops: net.increment_drops,
    };

    // Reset per-round stats for this ledger
    {
        let mut s = stats.lock();
        s.round_tx_types.clear();
        s.round_tx_count = 0;
        s.round_fees_drops = 0;
        s.round_ledger_seq = ledger_seq;
    }
    let mut tx_num = 0u32;
    let mut overlay_hits = 0u32;
    // Per-ledger RPC consult budget for state.rocks miss bucketing. Shared
    // across every OverlayedDbProvider created during this ledger. Acts as
    // a permanent canary for state.rocks rot — every consulted miss that
    // rippled answers with bytes (db_miss_should_exist) is a state.rocks
    // gap, the same failure mode that caused the 2026-05-15 incident.
    // 500 covers ~100% of misses in typical ledgers (~280 misses/ledger
    // observed) and bounds worst-case latency: a single `ledger_entry`
    // The consult is a HOLE DETECTOR, not a data source: across 15k+ probes
    // (doc above) and the 108k consults of 2026-09-01 every answer was
    // entryNotFound (db_miss_should_exist stayed 0) — state.rocks is
    // complete. It is also the one cost inside the serialized ws-sync loop
    // that scales with .39's load: a 500-per-ledger budget was spent in
    // full (~290 consults per ledger) at ~9 ms each — 2.6 s of a ~3.8 s
    // ledger interval — which is why the backlog left by a hydrate never
    // drained (memory: project_validator_wssync_lag_2026_09_01). Eight
    // keeps the detector sampling; raise XRPL_STATE_ROCKS_CONSULT_BUDGET
    // for a catch-up investigation where the store may have gaps.
    // From peers (independence Step 4) there is no RPC to consult: a miss is read as absent, which every
    // consult so far has confirmed.
    let ledger_rpc_budget = std::sync::atomic::AtomicU32::new(if crate::ledger_source::peers() {
        0
    } else {
        std::env::var("XRPL_STATE_ROCKS_CONSULT_BUDGET")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(8)
    });
    // Batch (BatchV1_1): rippled records each inner transaction as its own
    // ledger entry — own hash, own meta with ParentBatchID, the indices right
    // after the outer — and applies them INSIDE the outer's application. The
    // shim now does the same (apply_batch_if_needed), so the inner entries are
    // skipped here exactly as rippled's OpenLedger skips tfInnerBatchTxn
    // entries; their expected mutation sets fold into their outer's, which is
    // where our collector reports them.
    //
    // Every id an outer carries is skipped below (`inner_ids`). Which outer a
    // FILED inner's expected mutations fold into is `inner_of`: the outer its
    // ParentBatchID names (F417's rule, `native_apply::batch_inner_owners`).
    // Several outers can carry the same inner and only one files it; this map
    // used to be filled in ledger order, crediting the inner to the LAST
    // carrier (mainnet #107541023's discarded fourth outer).
    let carried: Vec<Vec<String>> = txs_in_order
        .iter()
        .map(|blob| xrpl_ffi::batch_inner_ids(blob).into_iter().map(hex::encode_upper).collect())
        .collect();
    let inner_ids: std::collections::HashSet<String> = carried.iter().flatten().cloned().collect();
    let inner_of: std::collections::HashMap<String, String> = if inner_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        let ledger: Vec<(String, Vec<String>)> = txs_in_order
            .iter()
            .zip(carried)
            .map(|(blob, ids)| (xrpl_ffi::parse_tx(blob).map(|p| hex::encode_upper(p.hash)).unwrap_or_default(), ids))
            .collect();
        crate::native_apply::batch_inner_owners(&ledger, batch_parents)
    };
    let merged_expected: Option<std::collections::HashMap<String, Vec<(String, u8)>>> =
        match (expected_mutations, inner_of.is_empty()) {
            (Some(m), false) => {
                let mut mm = m.clone();
                // Each outer's filed inners, in ledger (TransactionIndex) order: the outer's own nodes come first,
                // then its inners', and the fold is order-aware (a key one inner deleted and a later one created
                // again is a Modified, not nothing — `native_apply::fold_batch_mutset`).
                let pos: std::collections::HashMap<String, usize> = txs_in_order
                    .iter()
                    .enumerate()
                    .filter_map(|(i, blob)| xrpl_ffi::parse_tx(blob).map(|p| (hex::encode_upper(p.hash), i)))
                    .collect();
                let mut by_outer: std::collections::HashMap<&String, Vec<&String>> = std::collections::HashMap::new();
                for (inner, outer) in &inner_of {
                    if m.contains_key(inner) {
                        by_outer.entry(outer).or_default().push(inner);
                    }
                }
                for (outer, mut inners) in by_outer {
                    inners.sort_by_key(|h| pos.get(*h).copied().unwrap_or(usize::MAX));
                    let mut nodes: Vec<(String, u8)> = m.get(outer).cloned().unwrap_or_default();
                    for inner in inners {
                        nodes.extend(m[inner].iter().cloned());
                    }
                    mm.insert(outer.clone(), crate::native_apply::fold_batch_mutset(&nodes).into_iter().collect());
                }
                Some(mm)
            }
            _ => None,
        };
    let expected_mutations = merged_expected.as_ref().or(expected_mutations);
    let mut skipped_inner = 0u32;
    for tx_bytes in txs_in_order {
        tx_num += 1;
        // No-snapshot (standalone RPC) path: seed succ()'s book view before
        // applying. OfferCreate crossing and cross-currency Payment flow
        // both probe the book's quality range via succ(bookBase, bookEnd),
        // which the RPC provider can only answer from a book_offers prefetch
        // (see RpcProvider::succ). The snapshot path answers succ from
        // RocksDB and needs none of this.
        if db_snapshot.is_none() {
            fallback.prefetch_offer_books_for_tx(tx_bytes);
            // Same story for NFToken txs: the page walk's probe key is
            // derived from the token ID and is not a real ledger object, so
            // the cold walk cannot start (see RpcProvider::succ).
            fallback.prefetch_nft_pages_for_tx(tx_bytes);
        }
        // Parse to get tx_type + hash (for diagnostic buckets)
        let (tx_type, tx_hash) = xrpl_ffi::parse_tx(tx_bytes)
            .map(|p| (p.tx_type, hex::encode_upper(p.hash)))
            .unwrap_or_else(|| ("Unknown".to_string(), String::new()));
        if inner_ids.contains(&tx_hash) {
            skipped_inner += 1;
            stats.lock().live_apply_batch_inner_skipped += 1;
            continue;
        }
        let t0 = std::time::Instant::now();
        // Use DB-first provider when a pre-ledger OwnedSnapshot is supplied.
        // The snapshot is stable (rocksdb MVCC) — safe against concurrent writes.
        let outcome_opt = if let Some(snap) = db_snapshot {
            let provider = OverlayedDbProvider::new(&overlay, snap, &fallback)
                .with_rpc_consult_budget(&ledger_rpc_budget);
            let r = xrpl_ffi::apply_with_mutations(tx_bytes, amendments, &ledger, &provider, 0, net.network_id);
            // Accumulate provider counters into stats
            use std::sync::atomic::Ordering;
            let h = provider.db_hits.load(Ordering::Relaxed);
            let f = provider.rpc_fallbacks.load(Ordering::Relaxed);
            let m_leg = provider.db_miss_legitimate.load(Ordering::Relaxed);
            let m_sx = provider.db_miss_should_exist.load(Ordering::Relaxed);
            let m_err = provider.db_miss_rpc_error.load(Ordering::Relaxed);
            let hit_ns = provider.db_hit_total_ns.load(Ordering::Relaxed);
            let miss_ns = provider.db_miss_total_ns.load(Ordering::Relaxed);
            if h > 0 || f > 0 {
                let mut s = stats.lock();
                s.db_hits += h;
                s.db_rpc_fallbacks += f;
                s.db_miss_legitimate += m_leg;
                s.db_miss_should_exist += m_sx;
                s.db_miss_rpc_error += m_err;
                s.db_hit_total_ns += hit_ns;
                s.db_miss_total_ns += miss_ns;
                for i in 0..6 {
                    s.db_hit_latency_buckets[i] +=
                        provider.db_hit_latency_buckets[i].load(Ordering::Relaxed);
                    s.db_miss_latency_buckets[i] +=
                        provider.db_miss_latency_buckets[i].load(Ordering::Relaxed);
                }
                // Per-type fallback aggregation (should_exist bucket only).
                let by_type = provider.fallback_by_le_type.lock();
                for (k, v) in by_type.iter() {
                    *s.db_fallback_by_le_type.entry(k.clone()).or_insert(0) += v;
                }
                drop(by_type);
                let new_samples = provider.fallback_samples.lock();
                for sample in new_samples.iter() {
                    s.db_fallback_samples.push(sample.clone());
                    if s.db_fallback_samples.len() > 50 {
                        s.db_fallback_samples.remove(0);
                    }
                }
                drop(new_samples);
                // High-signal should_exist ring (last 100, drop oldest on overflow).
                let hi_samples = provider.should_exist_samples.lock();
                for sample in hi_samples.iter() {
                    s.db_miss_should_exist_samples.push(sample.clone());
                    if s.db_miss_should_exist_samples.len() > 100 {
                        s.db_miss_should_exist_samples.remove(0);
                    }
                }
            }
            r
        } else {
            let provider = LayeredProvider::new(&overlay, &fallback);
            xrpl_ffi::apply_with_mutations(tx_bytes, amendments, &ledger, &provider, 0, net.network_id)
        };
        let mut outcome = match outcome_opt {
            Some(o) => o,
            None => {
                let mut s = stats.lock();
                s.live_apply_attempted += 1;
                s.live_apply_diverged += 1;
                s.live_apply_failed += 1;
                *s.live_apply_ter_counts.entry("FFI_NULL".into()).or_insert(0) += 1;
                *s.live_diverged_by_type.entry(format!("{tx_type}/FFI_NULL")).or_insert(0) += 1;
                continue;
            }
        };
        let elapsed_ms = t0.elapsed().as_micros() as u64 / 1000;

        // Thread mutations into overlay for subsequent txs — ONLY for tesSUCCESS
        // or tec* (claimed). ter*/tef*/tem*/tel* return no state changes in
        // rippled, so threading partial/empty mutations corrupts the overlay.
        let should_thread = outcome.ter_name == "tesSUCCESS"
            || outcome.ter_name.starts_with("tec");
        // Capture pre-threading state for each Modified key BEFORE threading,
        // so the mutation-divergence check below can detect no-op modifies
        // (rippled's meta-build skips them at ApplyStateTable.cpp:155-156 but
        // libxrpl still calls rawReplace, so our MutationCollector records
        // them as Modified with bytes == pre-state). See option C in the
        // ticket-thread for the design rationale.
        let mut pre_state_for_modified: std::collections::HashMap<[u8; 32], Vec<u8>> =
            std::collections::HashMap::new();
        if expected_mutations.is_some() && should_thread {
            let ov = overlay.lock();
            pre_state_for_modified = capture_pre_state_for_modified(
                &outcome.mutations,
                &ov,
                |k| match db_snapshot {
                    Some(snap) => snap.get(k).ok().flatten(),
                    // Standalone RPC path: era-pinned pre-ledger read through
                    // the same fallback the apply's LayeredProvider used. A
                    // key first touched by THIS tx has no overlay slot, and
                    // without this read its no-op Modified can't be detected
                    // — the exact "+1 ModifiedNode" phantom (F1).
                    None => fallback.read(k).map(|b| b.to_vec()),
                },
            );
        }
        let prior_overlay_size;
        let mut post_overlay_size;
        {
            let mut ov = overlay.lock();
            prior_overlay_size = ov.len();
            if should_thread {
                for m in &outcome.mutations {
                    match m.kind {
                        xrpl_ffi::MutationKind::Deleted => {
                            // Insert tombstone so fallback RPC won't serve stale pre-state
                            ov.insert(m.key, None);
                        }
                        _ => {
                            ov.insert(m.key, Some(m.data.clone()));
                        }
                    }
                }
            }
            post_overlay_size = ov.len();
        }
        // tefBAD_LEDGER recovery: AccountDelete walks the deleted account's
        // owner directory and hits an SLE key that's missing from state.rocks
        // (bulk_sync/ws_sync completeness gap). Loop: parse missing key, RPC-
        // fetch at ledger_seq-1, inject into overlay, retry. Keep looping as
        // long as retry returns tefBAD_LEDGER with a NEW missing key — an
        // AccountDelete can reference several missing SLEs (NFTokenOffer, Offer,
        // RippleState). Bounded by MAX_ITERATIONS and same-key detection.
        //
        // 100% of observed Payment terPRE_SEQ divergences correlated with an
        // AccountDelete tefBAD_LEDGER in the same ledger — see m3060 log
        // analysis 2026-04-21. The single-try version (69bc726) dropped the
        // rate ~80x but left multi-missing-SLE AccountDeletes unrecovered.
        // From peers (independence Step 4) there is no RPC to repair from: the FFI leg is a comparison only, and the
        // result stands as libxrpl gave it.
        if outcome.ter_name == "tefBAD_LEDGER" && !crate::ledger_source::peers() {
            const MAX_ITERATIONS: u32 = 20;
            let mut iter_count = 0u32;
            let mut last_missing_key: Option<[u8; 32]> = None;
            let mut injected_count = 0u32;

            while iter_count < MAX_ITERATIONS {
                iter_count += 1;

                let missing_key = match parse_missing_index_from_fatal(&outcome.last_fatal) {
                    Some(k) => k,
                    None => break, // unparseable fatal (different error shape)
                };

                // Detect stuck loop — if the SAME missing key comes back, the
                // prior fetch+inject didn't help (RPC may have returned bad bytes
                // or libxrpl is complaining about something else). Give up.
                if Some(missing_key) == last_missing_key {
                    eprintln!(
                        "[ffi] tefBAD_LEDGER recovery: loop stuck on same missing key {}… (iter {}); giving up",
                        &hex::encode_upper(&missing_key)[..16],
                        iter_count,
                    );
                    break;
                }
                last_missing_key = Some(missing_key);

                let repair = RpcProvider::with_endpoints(
                    rpc_urls.to_vec(),
                    ledger_seq.saturating_sub(1),
                );
                let data = match repair.read(&missing_key) {
                    Some(d) => d.to_vec(),
                    None => {
                        eprintln!(
                            "[ffi] tefBAD_LEDGER recovery: RPC fetch of {}… returned nothing (iter {})",
                            &hex::encode_upper(&missing_key)[..16],
                            iter_count,
                        );
                        break;
                    }
                };

                overlay.lock().insert(missing_key, Some(data));
                injected_count += 1;

                let retry_opt = if let Some(snap) = db_snapshot {
                    let provider = OverlayedDbProvider::new(&overlay, snap, &fallback)
                        .with_rpc_consult_budget(&ledger_rpc_budget);
                    xrpl_ffi::apply_with_mutations(tx_bytes, amendments, &ledger, &provider, 0, net.network_id)
                } else {
                    let provider = LayeredProvider::new(&overlay, &fallback);
                    xrpl_ffi::apply_with_mutations(tx_bytes, amendments, &ledger, &provider, 0, net.network_id)
                };
                let retry = match retry_opt {
                    Some(r) => r,
                    None => break, // null outcome, give up
                };

                let upgraded = retry.ter_name == "tesSUCCESS"
                    || retry.ter_name.starts_with("tec");
                if upgraded {
                    // Thread retry mutations (the original apply was tefBAD_LEDGER
                    // so should_thread was false and nothing threaded yet).
                    let mut ov = overlay.lock();
                    for m in &retry.mutations {
                        match m.kind {
                            xrpl_ffi::MutationKind::Deleted => { ov.insert(m.key, None); }
                            _ => { ov.insert(m.key, Some(m.data.clone())); }
                        }
                    }
                    post_overlay_size = ov.len();
                    drop(ov);
                    eprintln!(
                        "[ffi] tefBAD_LEDGER recovery SUCCESS after {} iter(s), {} SLEs injected: {} -> {} ({} mutations)",
                        iter_count, injected_count, outcome.ter_name, retry.ter_name, retry.mutations.len(),
                    );
                    outcome = retry;
                    break;
                }

                if retry.ter_name == "tefBAD_LEDGER" {
                    // Same TER but potentially a DIFFERENT missing key. Update
                    // outcome so next iter's parse sees the new fatal, loop.
                    outcome = retry;
                    continue;
                }

                // Some other TER — stop, don't keep poking.
                eprintln!(
                    "[ffi] tefBAD_LEDGER recovery: retry returned unexpected {} (iter {}) — stopping",
                    retry.ter_name, iter_count,
                );
                outcome = retry;
                break;
            }

            if iter_count >= MAX_ITERATIONS && outcome.ter_name == "tefBAD_LEDGER" {
                eprintln!(
                    "[ffi] tefBAD_LEDGER recovery: hit max {} iterations ({} SLEs injected), owner dir still incomplete",
                    MAX_ITERATIONS, injected_count,
                );
            }
        }
        // terPRE_SEQ recovery: sender's sequence in overlay is stale because
        // a prior tx from the same sender had a failure path that didn't
        // thread mutations correctly. Fetch their AccountRoot at the CURRENT
        // ledger (post-state) from a fresh RPC call and inject into overlay.
        // This prevents cascading terPRE_SEQ for all subsequent txs from
        // this sender in this ledger.
        if outcome.ter_name == "terPRE_SEQ" && !crate::ledger_source::peers() {
            let sender_key = extract_sender_account_root_key(tx_bytes);
            if let Some(key) = sender_key {
                // DIAGNOSTIC: dump sender state from overlay+snapshot+RPC at moment of failure
                let ov_seq = {
                    let ov = overlay.lock();
                    ov.get(&key).and_then(|v| v.as_ref()).and_then(|d| scan_sequence_in_account_root(d))
                };
                let snap_seq = db_snapshot.and_then(|s| s.get(&key).ok().flatten()).and_then(|d| scan_sequence_in_account_root(&d));
                let rpc_seq = {
                    let r = RpcProvider::with_endpoints(rpc_urls.to_vec(), ledger_seq);
                    r.read(&key).and_then(|d| scan_sequence_in_account_root(d))
                };
                eprintln!(
                    "[ffi-diag] terPRE_SEQ #{ledger_seq} tx{tx_num} {tx_type} mutations={} overlay_seq={:?} snapshot_seq={:?} rpc_seq={:?}",
                    outcome.mutations.len(), ov_seq, snap_seq, rpc_seq
                );
                // Try current ledger first, then ledger-1
                let mut recovered = false;
                let repair = RpcProvider::with_endpoints(rpc_urls.to_vec(), ledger_seq);
                if let Some(data) = repair.read(&key) {
                    overlay.lock().insert(key, Some(data.to_vec()));
                    eprintln!("[ffi] terPRE_SEQ recovery: injected sender AccountRoot ({} bytes) at #{ledger_seq}", data.len());
                    recovered = true;
                }
                if !recovered {
                    let repair2 = RpcProvider::with_endpoints(rpc_urls.to_vec(), ledger_seq.saturating_sub(1));
                    if let Some(data) = repair2.read(&key) {
                        overlay.lock().insert(key, Some(data.to_vec()));
                        eprintln!("[ffi] terPRE_SEQ recovery: injected sender AccountRoot ({} bytes) at #{} (fallback)", data.len(), ledger_seq - 1);
                        recovered = true;
                    }
                }
                if !recovered {
                    eprintln!("[ffi] terPRE_SEQ recovery FAILED at #{ledger_seq}");
                }
            }
        }
        // DIAGNOSTIC: log mutation flow for tesSUCCESS to verify threading
        if outcome.ter_name == "tesSUCCESS" {
            let sender_key_opt = extract_sender_account_root_key(tx_bytes);
            if let Some(key) = sender_key_opt {
                let mut sender_in_mutations: Option<u32> = None;
                for m in &outcome.mutations {
                    if m.key == key {
                        sender_in_mutations = scan_sequence_in_account_root(&m.data);
                        break;
                    }
                }
                let ov_seq_after = {
                    let ov = overlay.lock();
                    ov.get(&key).and_then(|v| v.as_ref()).and_then(|d| scan_sequence_in_account_root(d))
                };
                if sender_in_mutations.is_none() && ov_seq_after.is_some() {
                    eprintln!(
                        "[ffi-diag] tesSUCCESS #{ledger_seq} tx{tx_num} {tx_type} sender_in_mutations=None ov_after={:?} (sender not in mutations!)",
                        ov_seq_after
                    );
                }
            }
        }
        // Trace-level structured event for non-success — so we can correlate
        // with divergence log entries without spamming at info level.
        if !outcome.is_success() {
            tracing::trace!(
                tx_num,
                ter = %outcome.ter_name,
                mutations = outcome.mutations.len(),
                overlay_size = post_overlay_size,
                "apply non-success"
            );
        }
        let _ = (overlay_hits, prior_overlay_size);

        // XRPL_FFI_TRACE_TX=<hash prefix>, with XRPL_FFI_TRACE set on the shim,
        // dumps everything libxrpl narrated while applying that transaction:
        // which strands it built, which offers its stream stepped past, what
        // each AMM offer was anchored on, and which gate rejected what. That is
        // the ground truth for the crossing-path divergences — the source says
        // what rippled CAN do, this says what it DID.
        if let Ok(want) = std::env::var("XRPL_FFI_TRACE_TX") {
            if !want.is_empty() && tx_hash.starts_with(&want) {
                eprintln!(
                    "=== FFI_TRACE {tx_hash} {tx_type}/{} ({} mutations) ===\n{}",
                    outcome.ter_name,
                    outcome.mutations.len(),
                    outcome.last_fatal.replace(" | ", "\n"),
                );
            }
        }

        let mut s = stats.lock();
        s.live_apply_attempted += 1;
        // Categorize: tesSUCCESS → ok, tec* → claimed (rippled agreed), else → diverged
        if outcome.ter_name == "tesSUCCESS" {
            s.live_apply_ok += 1;
        } else if outcome.ter_name.starts_with("tec") {
            s.live_apply_claimed += 1;
        } else {
            s.live_apply_diverged += 1;
            s.live_apply_failed += 1; // keep deprecated field in sync
            *s.live_diverged_by_type.entry(format!("{}/{}", tx_type, outcome.ter_name)).or_insert(0) += 1;
            if !tx_hash.is_empty() {
                let tail = if outcome.last_fatal.is_empty() {
                    String::new()
                } else {
                    let f = &outcome.last_fatal;
                    let trimmed = if f.len() > 140 { &f[..140] } else { f.as_str() };
                    format!(" :: {trimmed}")
                };
                s.diverged_tx_samples.push(format!("L{} {}/{} {}{}", ledger_seq, tx_type, outcome.ter_name, tx_hash, tail));
                if s.diverged_tx_samples.len() > 50 {
                    s.diverged_tx_samples.remove(0);
                }
            }
            drop(s);
            if let Some(log) = divergence_log {
                log.record(ledger_seq, &tx_hash, &tx_type, &outcome.ter_name, elapsed_ms, &outcome.last_fatal);
            }
            // Re-acquire — remaining fields updated below
            s = stats.lock();
        }
        // Silent-divergence check: our shim returned tesSUCCESS or tec* (so
        // the regular divergence log above didn't fire), but the network's
        // recorded TransactionResult was something else. Most-interesting
        // case: our `tec*` (claimed) vs network's `tesSUCCESS` (full apply).
        // tec* mutations advance Sequence by 1 only; missed TicketCreate or
        // similar effects cause sender-seq drift cascading into downstream
        // tefPAST_SEQ failures from the same sender within the same ledger.
        if let Some(net_map) = expected_outcomes {
            if outcome.ter_name == "tesSUCCESS" || outcome.ter_name.starts_with("tec") {
                if let Some(net_ter) = net_map.get(&tx_hash) {
                    if net_ter != &outcome.ter_name {
                        // Counter + sample buffer for /api/engine + watch_engine.py
                        s.live_apply_silent_diverged += 1;
                        let pair = format!("{}/{}->{}", tx_type, outcome.ter_name, net_ter);
                        *s.silent_diverged_by_pair.entry(pair).or_insert(0) += 1;
                        if !tx_hash.is_empty() {
                            let short_hash = if tx_hash.len() >= 16 { &tx_hash[..16] } else { tx_hash.as_str() };
                            s.silent_diverged_samples.push(format!(
                                "L{} {} ours={} net={} {}",
                                ledger_seq, tx_type, outcome.ter_name, net_ter, short_hash,
                            ));
                            if s.silent_diverged_samples.len() > 50 {
                                s.silent_diverged_samples.remove(0);
                            }
                        }
                        // File log (separate from in-memory stats)
                        if let Some(slog) = silent_divergence_log {
                            drop(s);
                            slog.record_silent(
                                ledger_seq, &tx_hash, &tx_type,
                                &outcome.ter_name, net_ter,
                                elapsed_ms, &outcome.last_fatal,
                            );
                            s = stats.lock();
                        }
                    }
                }
            }
        }
        // Mutation-list divergence check: TERs match, but the set of state
        // mutations differs. Catches the BF6C928F class — same outcome, different
        // affected nodes (cross-account paths, ticket count, etc.). Only run
        // when our outcome was tesSUCCESS or tec* AND network's TER matches
        // ours (otherwise the silent/regular checks above already flagged it).
        // DX_VALCHECK ON THE ORACLE. The mutation check below compares KEYS,
        // and so does the whole parity verdict — a `PROBE: CLEAN` says libxrpl
        // touched the same objects mainnet did, never that it wrote the same
        // NUMBERS. #105945386 7EF34E79F13A is 36/36 CLEAN with its rested offer
        // 0.025 ShearPepe off, and the native probe's own DX_VALCHECK could not
        // say whose fault that was, because it had nothing to compare libxrpl
        // against.
        //
        // This closes that: it reads the AMOUNTS out of the SLEs libxrpl
        // ACTUALLY PRODUCED and diffs them against mainnet's FinalFields. The
        // oracle rule finally works at value level —
        //   libxrpl == mainnet, we differ  ⇒ OUR ENGINE
        //   libxrpl != mainnet             ⇒ pre-state / harness / version
        // which is the verdict every one of the 175 value hits is waiting on.
        if let (Ok(spec), Some(fmap)) = (std::env::var("DX_VALCHECK"), expected_fields) {
            let tol: f64 = if spec == "1" { 1e-12 } else { spec.parse().unwrap_or(1e-12) };
            if let Some(nodes) = fmap.get(&tx_hash) {
                let amt = |v: &serde_json::Value| -> Option<f64> {
                    match v {
                        serde_json::Value::String(t) => t.parse::<f64>().ok(),
                        serde_json::Value::Object(_) => {
                            v["value"].as_str().and_then(|t| t.parse::<f64>().ok())
                        }
                        _ => None,
                    }
                };
                for m in outcome.mutations.iter() {
                    if matches!(m.kind, xrpl_ffi::MutationKind::Deleted) {
                        continue;
                    }
                    let key = hex::encode_upper(m.key);
                    let Some(nf) = nodes.get(&key) else { continue };
                    for (code, ours) in sle_amounts(&m.data) {
                        let name = match code {
                            2 => "Balance",
                            4 => "TakerPays",
                            5 => "TakerGets",
                            _ => continue,
                        };
                        let Some(net_v) = amt(&nf[name]) else { continue };
                        let scale = ours.abs().max(net_v.abs()).max(1e-30);
                        if (ours - net_v).abs() / scale > tol {
                            eprintln!(
                                "FFI_VALCHECK {} {} {} {} libxrpl={} net={}",
                                tx_hash, tx_type, key, name, ours, net_v
                            );
                        }
                    }
                }
            }
        }
        if let Some(mut_map) = expected_mutations {
            let same_ter = expected_outcomes
                .and_then(|m| m.get(&tx_hash))
                .map(|nt| nt == &outcome.ter_name)
                .unwrap_or(false);
            if same_ter && (outcome.ter_name == "tesSUCCESS" || outcome.ter_name.starts_with("tec")) {
                if let Some(net_muts) = mut_map.get(&tx_hash) {
                    use std::collections::HashSet;
                    // No-op Modifieds are dropped from the compared set (see
                    // build_ours_mutation_set) — rippled's meta-build skips
                    // them, libxrpl still emits them via rawReplace. Honesty
                    // preserved because outcome.mutations itself is unchanged
                    // — only the diagnostic set is filtered.
                    let ours_set: HashSet<(String, u8)> =
                        build_ours_mutation_set(&outcome.mutations, &pre_state_for_modified);
                    let net_set: HashSet<(String, u8)> = net_muts.iter().cloned().collect();
                    if ours_set != net_set {
                        let kind_label = |b: u8| match b { 0 => "C", 1 => "M", 2 => "D", _ => "?" };
                        let fmt_entry = |(k, b): &(String, u8)| -> String {
                            let short = if k.len() >= 16 { &k[..16] } else { k.as_str() };
                            format!("{}:{}", kind_label(*b), short)
                        };
                        let missing_in_ours: Vec<String> =
                            net_set.difference(&ours_set).map(fmt_entry).take(20).collect();
                        let extra_in_ours: Vec<String> =
                            ours_set.difference(&net_set).map(fmt_entry).take(20).collect();
                        s.live_apply_mutation_diverged += 1;
                        let key_combo = format!("{}/{}", tx_type, outcome.ter_name);
                        *s.mutation_diverged_by_type.entry(key_combo).or_insert(0) += 1;
                        if !tx_hash.is_empty() {
                            let short_hash = if tx_hash.len() >= 16 { &tx_hash[..16] } else { tx_hash.as_str() };
                            s.mutation_diverged_samples.push(format!(
                                "L{} {}/{} ours={} net={} {}",
                                ledger_seq, tx_type, outcome.ter_name,
                                ours_set.len(), net_set.len(), short_hash,
                            ));
                            if s.mutation_diverged_samples.len() > 50 {
                                s.mutation_diverged_samples.remove(0);
                            }
                        }
                        if let Some(mlog) = mutation_divergence_log {
                            drop(s);
                            mlog.record_mutation_diff(
                                ledger_seq, &tx_hash, &tx_type, &outcome.ter_name,
                                ours_set.len(), net_set.len(),
                                &missing_in_ours, &extra_in_ours,
                            );
                            s = stats.lock();
                        }
                    }
                }
            }
        }
        s.live_apply_last_ter = outcome.ter_name.clone();
        s.live_apply_last_mutations = outcome.mutations.len();
        s.live_apply_last_ms = elapsed_ms;
        // Rolling buffer of last 50 txs — powers live per-tx visibility on the
        // dashboard + watch_engine.py via /api/engine. Regardless of outcome.
        {
            let short_hash = if tx_hash.len() >= 16 { &tx_hash[..16] } else { tx_hash.as_str() };
            s.recent_tx_samples.push(format!(
                "L{} {}/{} {} {}ms mut={}",
                ledger_seq, tx_type, outcome.ter_name, short_hash, elapsed_ms, outcome.mutations.len()
            ));
            if s.recent_tx_samples.len() > 50 {
                s.recent_tx_samples.remove(0);
            }
        }
        *s.live_apply_ter_counts.entry(outcome.ter_name).or_insert(0) += 1;
        *s.apply_by_type.entry(tx_type.clone()).or_insert(0) += 1;
        *s.round_tx_types.entry(tx_type.clone()).or_insert(0) += 1;
        s.round_tx_count += 1;
        // Per-tx fee burn from the FFI result (drops_destroyed). This is
        // authoritative — the byte-pattern scanner (extract_fee_drops) was
        // hitting false positives inside tx signatures, producing absurd values.
        if outcome.drops_destroyed > 0 {
            let fee = outcome.drops_destroyed as u64;
            s.round_fees_drops = s.round_fees_drops.saturating_add(fee);
            s.total_fees_burned_drops = s.total_fees_burned_drops.saturating_add(fee);
        }
        // Histogram: find the first bucket bound >= elapsed_ms, increment it
        // and every bucket after (Prometheus cumulative convention).
        s.apply_duration_count += 1;
        s.apply_duration_sum_ms += elapsed_ms;
        let mut found = false;
        for (i, bound) in APPLY_LATENCY_BUCKETS_MS.iter().enumerate() {
            if elapsed_ms <= *bound {
                for j in i..11 {
                    s.apply_duration_buckets_ms[j] += 1;
                }
                found = true;
                break;
            }
        }
        if !found {
            // Overflowed all finite bounds → only +Inf bucket
            s.apply_duration_buckets_ms[10] += 1;
        }
    }
    stats.lock().ledgers_applied += 1;
    if skipped_inner > 0 {
        eprintln!(
            "[ffi-batch] #{ledger_seq}: {skipped_inner} inner Batch entr{} applied through {} outer Batch{}",
            if skipped_inner == 1 { "y" } else { "ies" },
            inner_of.values().collect::<std::collections::HashSet<_>>().len(),
            if inner_of.values().collect::<std::collections::HashSet<_>>().len() == 1 { "" } else { "es" },
        );
    }

    // Export cumulative RPC provider counters (per-ledger)
    use std::sync::atomic::Ordering;
    let h = fallback.hits.load(Ordering::Relaxed);
    let m = fallback.misses.load(Ordering::Relaxed);
    let miss_samples = fallback.miss_keys.lock().clone();
    let mut s = stats.lock();
    s.rpc_sle_hits += h;
    s.rpc_sle_misses += m;
    s.rpc_sle_miss_samples = miss_samples;
    let _ = overlay_hits;

    // Return accumulated mutations for shadow state hash computation
    overlay.into_inner()
}

/// Apply a live mainnet tx via libxrpl's full tx engine.
///
/// State lookups go through an RPC-backed provider that fetches SLEs from
/// rippled at `ledger_seq - 1` (pre-tx state).
pub fn apply_live_tx(
    stats: &SharedFfiStats,
    tx_bytes: &[u8],
    ledger_seq: u32,
    rpc_url: &str,
) {
    let t0 = std::time::Instant::now();
    let provider = RpcProvider::new(rpc_url.to_string(), ledger_seq.saturating_sub(1));
    let ledger = LedgerInfo {
        seq: ledger_seq,
        parent_close_time: 0,
        close_time_resolution: 10,
        total_drops: 99_985_687_626_634_189,
        parent_hash: [0u8; 32],
        base_fee_drops: 10,
        reserve_drops: 10_000_000,
        increment_drops: 2_000_000,
    };
    let outcome = match xrpl_ffi::apply_with_mutations(tx_bytes, &[], &ledger, &provider, 0, 0) {
        Some(o) => o,
        None => {
            let mut s = stats.lock();
            s.live_apply_attempted += 1;
            s.live_apply_failed += 1;
            s.live_apply_last_ter = "FFI_NULL".into();
            return;
        }
    };
    let elapsed_ms = t0.elapsed().as_micros() as u64 / 1000;
    let mut s = stats.lock();
    s.live_apply_attempted += 1;
    if outcome.is_success() && outcome.applied {
        s.live_apply_ok += 1;
    } else {
        s.live_apply_failed += 1;
    }
    s.live_apply_last_ter = outcome.ter_name.clone();
    s.live_apply_last_mutations = outcome.mutations.len();
    s.live_apply_last_ms = elapsed_ms;
    *s.live_apply_ter_counts.entry(outcome.ter_name).or_insert(0) += 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amendments_from_state_reads_the_enabled_list() {
        let dir = tempfile::tempdir().unwrap();
        let db = rocksdb::DB::open_default(dir.path()).unwrap();
        assert!(amendments_from_state(&db).is_empty(), "no object, no amendments");
        let ids = ["AA".repeat(32), "BB".repeat(32), "0C".repeat(32)];
        let sle = serde_json::json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": ids});
        let bytes = crate::meta_check::encode(&sle).unwrap();
        db.put(hex::decode("7DB0788C020F02780A673DC74757F23823FA3014C1866E72CC4CD8B226CD6EF4").unwrap(), bytes).unwrap();
        let got = amendments_from_state(&db);
        let want: Vec<[u8; 32]> = ids.iter().map(|h| hex::decode(h).unwrap().try_into().unwrap()).collect();
        assert_eq!(got, want);
    }

    /// OwnedSnapshot must isolate reads from concurrent writes to the DB.
    /// This is the exact invariant ws_sync depends on when FFI verify runs
    /// concurrently with process_ledger's writes.
    #[test]
    fn owned_snapshot_isolates_from_concurrent_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(rocksdb::DB::open_default(tmp.path()).unwrap());

        // Populate pre-snapshot state
        db.put(b"key_pre", b"value_pre").unwrap();
        db.put(b"key_mutated", b"pre_value").unwrap();

        // Take the snapshot — this is "pre-ledger" state
        let snap = OwnedSnapshot::new(db.clone());

        // Simulate process_ledger writing POST-ledger state CONCURRENTLY
        db.put(b"key_mutated", b"post_value").unwrap();
        db.put(b"key_new", b"value_new").unwrap();
        db.delete(b"key_pre").unwrap();

        // Snapshot must still see pre-ledger state exactly
        assert_eq!(snap.get(b"key_pre").unwrap(), Some(b"value_pre".to_vec()));
        assert_eq!(snap.get(b"key_mutated").unwrap(), Some(b"pre_value".to_vec()));
        assert_eq!(snap.get(b"key_new").unwrap(), None);

        // Direct DB reads see post-ledger state (control group)
        assert_eq!(db.get(b"key_pre").unwrap(), None);
        assert_eq!(db.get(b"key_mutated").unwrap(), Some(b"post_value".to_vec()));
        assert_eq!(db.get(b"key_new").unwrap(), Some(b"value_new".to_vec()));
    }

    /// OwnedSnapshot must be Send — it crosses into spawn_blocking tasks.
    #[test]
    fn owned_snapshot_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<OwnedSnapshot>();
    }

    /// Real-world OfferCancel blob from mainnet ledger 103446686, tx
    /// 0564259CCBFCD6F8B4132416ED1ECFEE5FF613183030F18DAF1AB0ABBC2259E2.
    /// Sender: rMWVf1qJsgHgEd1Tuy378Zs53noKh4BujK
    /// (AccountID hex E0F60CFE821A65D1DB15EB041359ECB0CA16F47A).
    /// AccountRoot keylet: 91A0E3FA537D68D286B4452BD890BA6D2051800AE3EDED1797418D657B9D8537
    ///
    /// This is the exact tx type that bit us at ledger 103446686 — 75
    /// terPRE_SEQ failures from this sender in one ledger because the old
    /// scanner extracted the wrong account.
    #[test]
    fn extract_sender_real_offer_cancel_mainnet() {
        // Canonical full blob fetched from mainnet via xrplcluster.
        let blob = hex::decode(
            "12000824061B23BC2019061B238D68400000000000000A7321ED8EDE2A52E0BB5D6AE861D\
             87B08D80D01369944B703095A439515C704B75D0AE674401A24DA6F655EE58419034B7358\
             494AD3E37EF43232052E4C92ABA9A6A03A62B7993867848BCA8E0D039028CA2B51EED5F2F\
             079B6B08437EC3B0AEE6FE20CA1068114E0F60CFE821A65D1DB15EB041359ECB0CA16F47A"
                .replace([' ', '\n', '\r', '\t'], "")
                .as_str(),
        )
        .unwrap();
        assert_eq!(blob.len(), 146, "real OfferCancel blob is 146 bytes");

        let key = extract_sender_account_root_key(&blob).expect("must extract");
        let expected = hex::decode(
            "91A0E3FA537D68D286B4452BD890BA6D2051800AE3EDED1797418D657B9D8537",
        )
        .unwrap();
        assert_eq!(&key[..], &expected[..], "AccountRoot keylet must match the rMWVf1qJ... account");
    }

    /// Regression test for the off-by-one bug. The OLD scanner did
    /// `hash(tx_bytes[i+1..i+21])` which included the VL length byte (0x14)
    /// and dropped the last account byte. The buggy keylet for the real
    /// rMWVf1qJ... blob is `DA85A0C9200C6CF3...` — make sure we never
    /// produce that hash again.
    #[test]
    fn extract_sender_off_by_one_regression() {
        let blob = hex::decode(
            "12000824061B23BC2019061B238D68400000000000000A7321ED8EDE2A52E0BB5D6AE861D\
             87B08D80D01369944B703095A439515C704B75D0AE674401A24DA6F655EE58419034B7358\
             494AD3E37EF43232052E4C92ABA9A6A03A62B7993867848BCA8E0D039028CA2B51EED5F2F\
             079B6B08437EC3B0AEE6FE20CA1068114E0F60CFE821A65D1DB15EB041359ECB0CA16F47A"
                .replace([' ', '\n', '\r', '\t'], "")
                .as_str(),
        )
        .unwrap();
        let key = extract_sender_account_root_key(&blob).unwrap();
        let buggy = hex::decode(
            "DA85A0C9200C6CF3C8F65A02EBBDDEF656CC86B80791F83EC0276FFEEAA247B8",
        )
        .unwrap();
        assert_ne!(&key[..], &buggy[..], "must NOT reproduce the off-by-one keylet");
    }

    /// Synthetic test: a stray 0x81 byte (not followed by 0x14) appears in
    /// the SigningPubKey. The OLD scanner would have grabbed the next 20
    /// bytes after that stray and built a totally wrong keylet. The fixed
    /// scanner requires the 2-byte pattern `[0x81, 0x14]` and skips past
    /// the false match.
    #[test]
    fn extract_sender_skips_false_0x81_match() {
        // Construct: [stray 0x81, 0xFF, 30 random bytes, real 0x81, 0x14, 20 zero bytes]
        let mut blob = Vec::new();
        blob.push(0x81);
        blob.push(0xFF);
        blob.extend_from_slice(&[0xAB; 30]);
        blob.push(0x81);
        blob.push(0x14);
        blob.extend_from_slice(&[0u8; 20]);

        let key = extract_sender_account_root_key(&blob).unwrap();

        // Expected keylet for the all-zero AccountID
        use sha2::{Digest, Sha512};
        let mut h = Sha512::new();
        h.update([0x00u8, 0x61]);
        h.update([0u8; 20]);
        let expected = h.finalize();
        assert_eq!(&key[..], &expected[..32]);
    }

    /// Real-world OfferCancel blob from mainnet has sfFee = 10 drops
    /// (`6840000000000000000A` in canonical form). Verify the parser
    /// extracts the right value.
    #[test]
    fn extract_fee_real_offer_cancel_mainnet() {
        let blob = hex::decode(
            "12000824061B23BC2019061B238D68400000000000000A7321ED8EDE2A52E0BB5D6AE861D\
             87B08D80D01369944B703095A439515C704B75D0AE674401A24DA6F655EE58419034B7358\
             494AD3E37EF43232052E4C92ABA9A6A03A62B7993867848BCA8E0D039028CA2B51EED5F2F\
             079B6B08437EC3B0AEE6FE20CA1068114E0F60CFE821A65D1DB15EB041359ECB0CA16F47A"
                .replace([' ', '\n', '\r', '\t'], "")
                .as_str(),
        )
        .unwrap();
        assert_eq!(extract_fee_drops(&blob), Some(10));
    }

    /// Synthetic small fee (typical 12 drops on mainnet).
    #[test]
    fn extract_fee_small_value() {
        // [0x68, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0C] = 12 drops
        let blob = vec![
            0x12, 0x00, 0x00, // TransactionType
            0x68, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, // sfFee = 12
            0x73, 0x21, // sfSigningPubKey marker (rest doesn't matter for the test)
        ];
        assert_eq!(extract_fee_drops(&blob), Some(12));
    }

    /// Larger fee that uses bits in higher bytes of the 8-byte amount.
    #[test]
    fn extract_fee_multibyte() {
        // 0x000000000001E240 = 123456 drops
        let blob = vec![
            0x12, 0x00, 0x00,
            0x68, 0x40, 0x00, 0x00, 0x00, 0x00, 0x01, 0xE2, 0x40,
            0x73, 0x21,
        ];
        assert_eq!(extract_fee_drops(&blob), Some(123456));
    }

    /// Fee whose value uses the top 6 bits of the high byte.
    /// 0x?? = 0x40 | 0x05 = 0x45, value bits 0b000101_<56 zeros> = 5 << 56
    #[test]
    fn extract_fee_uses_top_value_bits() {
        let blob = vec![
            0x12, 0x00, 0x00,
            0x68, 0x45, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x73, 0x21,
        ];
        assert_eq!(extract_fee_drops(&blob), Some(5u64 << 56));
    }

    /// A stray 0x68 byte preceded by a non-matching second byte (0xAA, top
    /// bits = 10, IOU not native) must be skipped, and the real sfFee must
    /// still be found further along.
    #[test]
    fn extract_fee_skips_false_0x68_match() {
        let blob = vec![
            0x68, 0xAA, // false: high bits = 10, not 01
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0x68, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, // real, 7 drops
        ];
        assert_eq!(extract_fee_drops(&blob), Some(7));
    }

    /// Buffers that can't possibly contain a full sfFee return None.
    #[test]
    fn extract_fee_returns_none_when_too_short() {
        assert!(extract_fee_drops(&[]).is_none());
        assert!(extract_fee_drops(&[0x68; 8]).is_none()); // 8 bytes — not enough
        // 9-byte buffer with a good marker → should succeed (boundary case)
        let ok = vec![0x68, 0x40, 0, 0, 0, 0, 0, 0, 0x2A];
        assert_eq!(extract_fee_drops(&ok), Some(42));
    }

    /// No sfFee at all → None.
    #[test]
    fn extract_fee_returns_none_when_no_fee_field() {
        let blob = vec![0x12, 0x00, 0x00, 0x73, 0x21, 0xAA, 0xBB, 0xCC, 0xDD];
        assert!(extract_fee_drops(&blob).is_none());
    }

    /// Buffer too short to contain even an sfAccount field.
    #[test]
    fn extract_sender_returns_none_when_too_short() {
        assert!(extract_sender_account_root_key(&[]).is_none());
        assert!(extract_sender_account_root_key(&[0x81; 21]).is_none());
        assert!(extract_sender_account_root_key(&[0x81; 22]).is_none()); // no 0x14 after
    }

    /// OwnedSnapshot survives the DB's original borrow lifetime going out of
    /// scope — only the Arc inside matters.
    #[test]
    fn owned_snapshot_outlives_original_arc_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let snap = {
            let db = std::sync::Arc::new(rocksdb::DB::open_default(tmp.path()).unwrap());
            db.put(b"scoped_key", b"scoped_val").unwrap();
            OwnedSnapshot::new(db)
            // `db` Arc drops here but OwnedSnapshot internally holds another
            // Arc clone, so the DB stays alive.
        };
        assert_eq!(snap.get(b"scoped_key").unwrap(), Some(b"scoped_val".to_vec()));
    }

    /// Pad an arbitrary byte to a 32-byte hash key (zero-padded on the right).
    /// Used by succ() tests to construct deterministic keys with known ordering.
    fn k(byte: u8) -> [u8; 32] {
        let mut arr = [0u8; 32];
        arr[0] = byte;
        arr
    }

    /// OverlayedDbProvider::succ() must consult the overlay, not just the
    /// snapshot. Regression for the prod cascade bug observed in ledger
    /// 103,679,277 where 3 OfferCancel/Create txs diverged because succ()
    /// returned the stale RocksDB neighbor of a directory that an earlier tx
    /// in the same ledger had just modified.
    #[test]
    fn overlay_succ_skips_tombstone_and_surfaces_inserts() {
        use std::collections::HashMap;
        use std::sync::Arc;
        use parking_lot::Mutex;

        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(rocksdb::DB::open_default(tmp.path()).unwrap());
        // Snapshot holds keys [0x10, 0x20, 0x30, 0x40, 0x50].
        for b in [0x10u8, 0x20, 0x30, 0x40, 0x50] {
            db.put(k(b), b"snap").unwrap();
        }
        let snap = OwnedSnapshot::new(db);
        // RPC fallback: never called by succ(), but required by constructor.
        let rpc = RpcProvider::new("http://127.0.0.1:1".to_string(), 0);

        // Overlay:
        //   0x20 → tombstone (deleted this ledger)
        //   0x25 → insert (new SLE not in snapshot)
        //   0x40 → modified (still exists, same key)
        let mut overlay_map: HashMap<[u8; 32], Option<Vec<u8>>> = HashMap::new();
        overlay_map.insert(k(0x20), None);                  // tombstone
        overlay_map.insert(k(0x25), Some(b"new".to_vec())); // insert
        overlay_map.insert(k(0x40), Some(b"mod".to_vec())); // modified
        let overlay = Mutex::new(overlay_map);

        let provider = OverlayedDbProvider::new(&overlay, &snap, &rpc);

        // succ(0x10) → 0x25 (overlay insert wins over snapshot's 0x20 because 0x20 is tombstoned).
        assert_eq!(provider.succ(&k(0x10), None), Some(k(0x25)),
            "succ should skip tombstoned 0x20 and surface overlay-inserted 0x25");

        // succ(0x25) → 0x30 (next snapshot key, overlay 0x40 is later).
        assert_eq!(provider.succ(&k(0x25), None), Some(k(0x30)),
            "succ should return next snapshot key when no closer overlay key exists");

        // succ(0x30) → 0x40 (snapshot AND overlay both have 0x40 — same key wins).
        assert_eq!(provider.succ(&k(0x30), None), Some(k(0x40)),
            "succ should return 0x40 once (snapshot and overlay agree on this key)");

        // succ(0x40) → 0x50 (only snapshot has 0x50).
        assert_eq!(provider.succ(&k(0x40), None), Some(k(0x50)),
            "succ should fall through to next snapshot key after 0x40");

        // succ(0x50) → None (no more keys).
        assert_eq!(provider.succ(&k(0x50), None), None,
            "succ at the last key should return None");

        // Bound: succ(0x10, last=0x20) → None (0x25 exceeds bound; 0x20 is tombstoned).
        assert_eq!(provider.succ(&k(0x10), Some(&k(0x20))), None,
            "succ with last=0x20 must respect upper bound (0x25 > 0x20, 0x20 is tombstoned)");

        // Bound: succ(0x10, last=0x30) → 0x25 (insert is in window).
        assert_eq!(provider.succ(&k(0x10), Some(&k(0x30))), Some(k(0x25)),
            "succ with last=0x30 should still find the overlay-inserted 0x25");
    }

    /// rippled's `ReadView::succ` contract is the OPEN interval (key, last): a key
    /// exactly equal to `last` must NOT be returned. This is dormant for owner-dir /
    /// order-book walks (whose `last` sentinel never coincides with a live key) but
    /// is load-bearing for NFTokenMint — rippled locates a mint's target page via
    /// `succ(first, nftpageMax(owner).next())`, so an inclusive bound can surface the
    /// *next account's* page → "NFT found in incorrect page" (tecINVARIANT_FAILED).
    /// Regression for the 2026-06-30 prod halt at ledger #105284279.
    #[test]
    fn overlay_succ_upper_bound_is_exclusive() {
        use std::collections::HashMap;
        use std::sync::Arc;
        use parking_lot::Mutex;

        let rpc = RpcProvider::new("http://127.0.0.1:1".to_string(), 0);

        // --- a snapshot key sitting exactly on the bound must be excluded ---
        {
            let tmp = tempfile::tempdir().unwrap();
            let db = Arc::new(rocksdb::DB::open_default(tmp.path()).unwrap());
            for b in [0x20u8, 0x40] {
                db.put(k(b), b"snap").unwrap();
            }
            let snap = OwnedSnapshot::new(db);
            let overlay = Mutex::new(HashMap::new());
            let provider = OverlayedDbProvider::new(&overlay, &snap, &rpc);

            // 0x20 == last → excluded (was Some(0x20) under the inclusive bug).
            assert_eq!(provider.succ(&k(0x10), Some(&k(0x20))), None,
                "snapshot key == last must be excluded (open interval)");
            // 0x40 == last and is the only candidate → None (was Some(0x40)).
            assert_eq!(provider.succ(&k(0x20), Some(&k(0x40))), None,
                "snapshot key == last must be excluded when it's the sole candidate");
            // a key strictly inside (key, last) is still returned.
            assert_eq!(provider.succ(&k(0x10), Some(&k(0x21))), Some(k(0x20)),
                "keys strictly less than last are still returned");
        }

        // --- an overlay-inserted key sitting exactly on the bound must be excluded ---
        {
            let tmp = tempfile::tempdir().unwrap();
            let db = Arc::new(rocksdb::DB::open_default(tmp.path()).unwrap());
            db.put(k(0x40), b"snap").unwrap();
            let snap = OwnedSnapshot::new(db);
            let mut m: HashMap<[u8; 32], Option<Vec<u8>>> = HashMap::new();
            m.insert(k(0x30), Some(b"ins".to_vec()));
            let overlay = Mutex::new(m);
            let provider = OverlayedDbProvider::new(&overlay, &snap, &rpc);

            // overlay 0x30 == last → excluded (was Some(0x30) under the inclusive bug).
            assert_eq!(provider.succ(&k(0x10), Some(&k(0x30))), None,
                "overlay key == last must be excluded (open interval)");
            // overlay 0x30 strictly inside (0x10, 0x31) is still returned.
            assert_eq!(provider.succ(&k(0x10), Some(&k(0x31))), Some(k(0x30)),
                "overlay key strictly less than last is still returned");
        }
    }

    /// `parse_missing_index_from_fatal` extracts the 32-byte missing SLE key
    /// from the fatal message libxrpl emits when `DeleteAccount` walks an
    /// owner directory and hits an SLE that isn't in state.rocks.
    #[test]
    fn parse_missing_index_from_fatal_happy_path() {
        let fatal = "DeleteAccount: directory node in ledger 103695758 has index to object that is missing: 1649C380CE939B445324CD83A577B4FB60483728820E3AEDBF070C7690B4F81B";
        let got = parse_missing_index_from_fatal(fatal).expect("should parse");
        assert_eq!(hex::encode_upper(got), "1649C380CE939B445324CD83A577B4FB60483728820E3AEDBF070C7690B4F81B");
    }

    #[test]
    fn parse_missing_index_from_fatal_rejects_junk() {
        // No marker → None.
        assert!(parse_missing_index_from_fatal("random error text").is_none());
        // Marker present but truncated hex → None.
        assert!(parse_missing_index_from_fatal("... has index to object that is missing: DEADBEEF").is_none());
        // Marker present but non-hex → None.
        assert!(parse_missing_index_from_fatal(
            "... has index to object that is missing: ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ"
        ).is_none());
    }

    #[test]
    fn parse_missing_index_from_fatal_handles_trailing_text() {
        // Real fatal strings may have text after the hex key; we should still pick up
        // exactly 64 hex chars and ignore whatever follows.
        let fatal = "foo has index to object that is missing: 0ADA4CCBD57B83A9522F1C96B4C8AA6422E84128DC51AB76285033075AE2CD6C (from owner dir walk)";
        let got = parse_missing_index_from_fatal(fatal).expect("should parse with trailing text");
        assert_eq!(hex::encode_upper(got), "0ADA4CCBD57B83A9522F1C96B4C8AA6422E84128DC51AB76285033075AE2CD6C");
    }
}
