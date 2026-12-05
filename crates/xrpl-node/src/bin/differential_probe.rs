//! differential_probe — measure the NATIVE Rust transactor engine against
//! mainnet truth (the FFI/libxrpl path already matches, verified separately by
//! `parity_probe` + the backlog gates).
//!
//! For a fixture ledger it replays every tx through the native engine
//! (`xrpl_ledger::tx::dispatch` transactors), builds each tx's (TER, mutation
//! key-set) exactly the way the FFI compare does — `(hex_upper(key), C/M/D
//! byte)` with no-op-Modified filtering — and compares to the mainnet-recorded
//! TER + AffectedNodes in the fixture. Emits a per-tx verdict and a per-type
//! conformance aggregate.
//!
//! This is a MEASUREMENT instrument. It changes no native logic, merges
//! nothing, and never touches the live validator. The native path is a
//! documented reference implementation; this tells us, first-hand, how far it
//! stands from parity — the input to deciding the fully-Rust roadmap.
//!
//! Usage: differential_probe <blobs.txt> <expected.json> [--rpc URL] [--json]
//! Exit: 0 all attempted txs MATCH, 1 some DIVERGE, 2 fixture/setup error.

#![cfg(feature = "ffi")]

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use xrpl_core::types::Hash256;
use xrpl_ledger::ledger::header::LedgerHeader;
use xrpl_ledger::ledger::keylet;
use xrpl_ledger::ledger::sandbox::{apply_modifications, Sandbox, SandboxEntry};
use xrpl_ledger::ledger::state::LedgerState;
use xrpl_ledger::ledger::transactor::{apply_common, TxFields, TxResult};
use xrpl_ledger::tx::dispatch::get_transactor;


/// Fee-only stub transactors (misc.rs `stub_transactor!`): wired but do_apply
/// makes zero type-specific state changes. Reported as SKIP-STUB so the map is
/// honest rather than showing them as ordinary logic divergences.
/// Empty since 2026-08-21: every transactor is real. Kept so a future
/// amendment's placeholder has somewhere honest to live.
const STUB_TYPES: &[&str] = &[];

/// Account-valued tx fields the native transactors expect as 20-byte hex.
const ACCOUNT_FIELDS: &[&str] = &["Destination", "Owner", "Authorize", "Unauthorize", "RegularKey"];

fn decode_address(addr: &str) -> Option<[u8; 20]> {
    const ALPHABET: &[u8] = b"rpshnaf39wBUDNEGHJKLM4PQRST7VWXYZ2bcdeCg65jkm8oFqi1tuvAxyz";
    let mut n: Vec<u8> = vec![0];
    for ch in addr.bytes() {
        let carry = ALPHABET.iter().position(|&c| c == ch)?;
        let mut c = carry;
        for byte in n.iter_mut().rev() {
            c += (*byte as usize) * 58;
            *byte = (c & 0xFF) as u8;
            c >>= 8;
        }
        while c > 0 {
            n.insert(0, (c & 0xFF) as u8);
            c >>= 8;
        }
    }
    let leading = addr.bytes().take_while(|&b| b == b'r').count();
    let mut result = vec![0u8; leading];
    result.extend_from_slice(&n);
    if result.len() < 25 {
        return None;
    }
    let mut id = [0u8; 20];
    id.copy_from_slice(&result[1..21]);
    Some(id)
}

/// Transparent disk cache for RPC results. Every query targets a fixed
/// historical `ledger_index`, so responses are immutable across runs — the
/// bottleneck is round-trip latency, not compute. Cache dir defaults to
/// ~/loop/dxcache and is overridable via DX_CACHE (empty string disables).
fn cache_dir() -> Option<std::path::PathBuf> {
    match std::env::var("DX_CACHE") {
        Ok(s) if s.is_empty() => None,
        Ok(s) => Some(std::path::PathBuf::from(s)),
        Err(_) => {
            let home = std::env::var("HOME").ok()?;
            Some(std::path::PathBuf::from(home).join("loop/dxcache"))
        }
    }
}

/// Cache key for one RPC lookup.
///
/// ⚠ The SERVER is part of the key. One cache directory is shared by every
/// probe run on the box, and they do not all talk to the same node: the
/// nightly scout hydrates from our own upstream node (`runner.sh diff <seq>
/// $DX_LAN_RPC`) while re-probes of older finds must use s2, whose
/// ~17k-ledger window .39 has long since rolled past. Keying on
/// method+params alone let one server's answers be served for the other's
/// question, and for PAGINATED calls that is corrupting rather than merely
/// stale: `account_objects` markers are issued BY a server and meaningless to
/// another, so a .39 marker replayed against s2 (Clio) returns nothing and the
/// walk stops early. #105838164 lost 358 of a seller's 758 NFT pages that way
/// and reported a phantom NFTokenAcceptOffer tecNO_ENTRY; with the server in
/// the key the same ledger is 49/49 clean.
fn cache_key(url: &str, method: &str, params: &Value) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut h);
    method.hash(&mut h);
    serde_json::to_string(params).unwrap_or_default().hash(&mut h);
    format!("{method}-{:016x}", h.finish())
}

/// Fetches that FAILED, as opposed to objects that genuinely do not exist.
/// Every caller treats `None` as "absent", so without this a dropped fetch
/// becomes an incomplete pre-state and then a plausible-looking divergence —
/// and these results feed `loop/rate.py`, the honest score. See the same fix
/// on the FFI leg (`ffi_engine::RPC_EXHAUSTED`), prompted by #106099077 where
/// a phantom `tecPATH_DRY` came with a triage note blaming the offer-book
/// walk; the fixture replayed CLEAN on re-run.
static RPC_FAILED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether an answer settles a lookup: a result with no `error`, or one of the
/// two DETERMINISTIC negatives. For a fixed ledger_index, `entryNotFound` and
/// `actNotFound` say the object is not in that ledger. Any other JSON error
/// (`internal`, `lgrNotFound`, `tooBusy`, `slowDown`, …) says nothing about
/// the object: it is retried, and if it never settles the fetch FAILED.
/// #107541732 (2026-10-10): s2 answered the PLX/mXRP pool's
/// `ledger_entry {amm}` with an error in three runs. The error came back as
/// data, every loader read it as "no pool", and the replay reported a phantom
/// tecPATH_DRY instead of HYDRATION-FAILED (one DX_RPCLOG re-run: 108/108).
fn settled(result: &Value) -> bool {
    match result.get("error").and_then(|e| e.as_str()) {
        None => !result.is_null(),
        Some("entryNotFound") | Some("actNotFound") => true,
        Some(_) => false,
    }
}

/// One lookup: the answer when it settles (`settled`), `None` when it failed.
/// The failure is counted in `RPC_FAILED`, so the verdict is withheld.
fn rpc(url: &str, method: &str, params: Value) -> Option<Value> {
    let answer = rpc_answer(url, method, params);
    if answer.is_none() {
        RPC_FAILED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    answer
}

/// `rpc` for a caller with its own way to recover (`load_account`, the book
/// walk's base-seeded first page): the failure is NOT counted here. If the
/// recovery fails too, it goes through `rpc` and is counted there.
fn rpc_answer(url: &str, method: &str, params: Value) -> Option<Value> {
    let dir = cache_dir();
    let path = dir.as_ref().map(|d| d.join(cache_key(url, method, &params)));
    let dxlog = std::env::var("DX_RPCLOG").is_ok();
    let brief = || {
        let mut b = String::new();
        for k in ["account", "index", "ledger_index", "marker"] {
            if let Some(v) = params.get(k) {
                b.push_str(&format!("{k}={} ", v.to_string().chars().take(24).collect::<String>()));
            }
        }
        b
    };
    if let Some(p) = &path {
        if let Ok(bytes) = std::fs::read(p) {
            if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                if dxlog {
                    let err = v.get("result").and_then(|r| r.get("error")).and_then(|e| e.as_str()).unwrap_or("-");
                    eprintln!("DX_RPCLOG {method} {} CACHE-HIT err={err}", brief());
                }
                return Some(v);
            }
        }
    }
    if dxlog {
        eprintln!("DX_RPCLOG {method} {} CACHE-MISS -> live", brief());
    }
    // One shared client: building one per call defeated connection reuse,
    // so every live call paid TCP (and TLS, on the fallback) setup.
    static CLIENT: std::sync::OnceLock<Option<reqwest::blocking::Client>> = std::sync::OnceLock::new();
    let client = match CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .ok()
    }) {
        Some(c) => c.clone(),
        None => return None,
    };
    let fallback = std::env::var("XRPL_PROBE_FALLBACK").ok().filter(|fb| !fb.is_empty() && fb != url);
    // Retry before giving up: a dropped connection, an unparsable body, or an
    // answer that does not settle the lookup (`settled`). `None` from `rpc` is
    // indistinguishable downstream from "the object is not there" — every
    // caller does `else { return }` — so a failed lookup is counted, never
    // returned as data: one dropped fetch would silently hydrate an incomplete
    // pre-state and the replay then diverges for real-looking reasons.
    // `entryNotFound` settles: rippled answers it with a result carrying an
    // `error` field, returned as Some.
    let mut answer: Option<Value> = None;
    for attempt in 0..3u64 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(250 * attempt));
        }
        if let Ok(resp) = client
            .post(url)
            .json(&json!({"method": method, "params": [params]}))
            .send()
        {
            if let Ok(v) = resp.json::<Value>() {
                let r = v["result"].clone();
                // With a fallback set, the not-in-window answers go to it at
                // once (below): the primary will not change its mind.
                let to_fallback = fallback.is_some()
                    && matches!(r.get("error").and_then(|e| e.as_str()), Some("lgrNotFound") | Some("internal"));
                let done = settled(&r) || to_fallback;
                answer = Some(r);
                if done {
                    break;
                }
            }
        }
    }
    let Some(mut result) = answer else { return None };
    // XRPL_PROBE_FALLBACK=<url>: a PRE-WINDOW ledger answers `lgrNotFound` on
    // the primary (.39's online_delete floor moves forward); retry those on a
    // full-history server. Spot-probe tool only — gates leave it unset (public
    // infra is slow, rate-limited, and a gate must not depend on it).
    // `internal` belongs with lgrNotFound: rippled MASKS the not-in-window
    // answer for non-admin clients — .39 tells an admin curl lgrNotFound and
    // tells m3060 `internal` for the same account_info@106275594 (and public
    // s2 says `internal` where Clio-backed xrplcluster serves the data). The
    // lgrNotFound-only trigger meant the fallback NEVER fired from the gates,
    // which is the whole 18-fixture "deterministic" hist residue.
    if matches!(
        result.get("error").and_then(|e| e.as_str()),
        Some("lgrNotFound") | Some("internal")
    ) {
        if let Some(fb) = &fallback {
            // Public full-history infra sheds load under fleet pressure: a
            // single dropped attempt leaves the primary's lgrNotFound in
            // place and hydration silently thins (l106281182 re-probed
            // 52/57 while sweep workers shared the s2 pipe — 2428
            // permanently-uncacheable misses). Retry like the primary
            // does, and treat rate-limit answers (slowDown/tooBusy — a
            // well-formed JSON error) as transient too. lgrNotFound FROM
            // the full-history server ends the retries (the seq itself is
            // bad), and like any unsettled answer it is a failed fetch.
            for attempt in 0..3u64 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(500 * attempt));
                }
                if let Ok(resp) = client
                    .post(fb)
                    .json(&json!({"method": method, "params": [params]}))
                    .send()
                {
                    if let Ok(v) = resp.json::<Value>() {
                        let r = v["result"].clone();
                        let done = settled(&r)
                            || r.get("error").and_then(|e| e.as_str()) == Some("lgrNotFound");
                        result = r;
                        if done {
                            break;
                        }
                    }
                }
            }
            if dxlog {
                let err = result.get("error").and_then(|e| e.as_str()).unwrap_or("-");
                eprintln!("DX_RPCLOG {method} {} FALLBACK-> err={err}", brief());
            }
        }
    }
    if dxlog {
        // Live-call outcome, fallback or not — the receipt that showed the
        // fallback never firing while .39 demonstrably answers lgrNotFound.
        let err = result.get("error").and_then(|e| e.as_str()).unwrap_or("-");
        eprintln!("DX_RPCLOG {method} {} LIVE-> err={err}", brief());
    }
    // Cache successful lookups AND the two DETERMINISTIC negatives: for a
    // fixed ledger_index, `entryNotFound` and `actNotFound` are as immutable
    // as any answer — the object simply is not in that ledger. Leaving them
    // uncached made every loader miss a LIVE round-trip on every run: a
    // fully warm single-fixture probe measured 77s wall / 8s CPU — 90%
    // network wait — and the gates inherited it (52-min flowdrv2).
    // `lgrNotFound` stays uncached: it depends on the server's history
    // window (and on whether XRPL_PROBE_FALLBACK was set), not the ledger.
    // Other errors stay uncached so a transient failure can't poison the
    // key: exactly the answers that settle the lookup are cached.
    let ok = settled(&result);
    if let (Some(p), Some(dir)) = (&path, &dir) {
        if ok {
            let _ = std::fs::create_dir_all(dir);
            if let Ok(bytes) = serde_json::to_vec(&result) {
                let _ = std::fs::write(p, bytes);
            }
        }
    }
    if !ok {
        if dxlog {
            let err = result.get("error").and_then(|e| e.as_str()).unwrap_or("no result");
            eprintln!("DX_RPCLOG {method} {} UNSETTLED err={err} after retries", brief());
        }
        return None;
    }
    Some(result)
}

/// Fetch an AccountRoot at `ledger_index` and store it as native JSON (Account
/// field converted to hex; other fields preserved for transactor fidelity).
fn load_account(state: &mut LedgerState, url: &str, addr: &str, ledger_index: u32) {
    let Some(id) = decode_address(addr) else { return };
    let key = keylet::account_root_key(&id);
    let data = match rpc_answer(url, "account_info", json!({"account": addr, "ledger_index": ledger_index})) {
        // Settled: the root, or actNotFound (no account_data: absent).
        Some(res) => {
            let Some(data) = res.get("account_data") else { return };
            data.clone()
        }
        // Unsettled: read the same AccountRoot by its ledger index. The failure
        // counts only if that read fails too (`rpc`). s2 answers `internal` for
        // account_info on an AMM pool's account every time (rhgzn5joWe4B…, at
        // #107541731 and at the validated ledger, 2026-10-10) yet serves the
        // root by ledger_entry; .39 answers both.
        None => {
            let Some(res) = rpc(url, "ledger_entry",
                json!({"index": hex::encode_upper(key.0), "ledger_index": ledger_index})) else { return };
            let Some(node) = res.get("node") else { return }; // entryNotFound: absent
            node.clone()
        }
    };
    let mut obj = data;
    obj["Account"] = json!(hex::encode(id));
    let _ = state.state_map.insert(key, serde_json::to_vec(&obj).unwrap_or_default());
}

/// Recursively rewrite any base58 classic-address string (`r…`) to 20-byte hex,
/// so a rippled-JSON ledger object matches the native engine's account-field
/// convention (hex). Conservative: only touches strings that decode to a valid
/// 25-byte account payload.
fn hexify_addresses(v: &mut Value) {
    match v {
        Value::String(s) => {
            if s.starts_with('r') && s.len() >= 25 && s.len() <= 40 {
                if let Some(id) = decode_address(s) {
                    *v = json!(hex::encode(id));
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(hexify_addresses),
        Value::Object(m) => m.values_mut().for_each(hexify_addresses),
        _ => {}
    }
}

/// Load a ledger object (RippleState, Offer, Check, NFTokenOffer, DirectoryNode,
/// …) that existed at `ledger_index` by its 64-hex ledger index, transcoded to
/// the native account-hex convention. Objects created mid-ledger return
/// entryNotFound and are skipped (native creates them via forward threading).
/// This is what lets native SEE the pre-state a tx references instead of
/// phantom-creating it (2026-07-17: the map was pessimistic without it).
fn load_object(state: &mut LedgerState, url: &str, index_hex: &str, ledger_index: u32) {
    let Ok(kb) = hex::decode(index_hex) else { return };
    if kb.len() != 32 {
        return;
    }
    let Some(res) = rpc(url, "ledger_entry",
        json!({"index": index_hex, "ledger_index": ledger_index})) else { return };
    let Some(mut node) = res.get("node").cloned() else { return }; // entryNotFound → no node
    hexify_addresses(&mut node);
    let mut k = [0u8; 32];
    k.copy_from_slice(&kb);
    let is_domain_offer = node.get("LedgerEntryType").and_then(|v| v.as_str()) == Some("Offer") && node.get("DomainID").is_some();
    let _ = state.state_map.insert(Hash256(k), serde_json::to_vec(&node).unwrap_or_default());
    if is_domain_offer {
        load_domain_offer_owner_credentials(state, url, &node, ledger_index);
    }
}

/// Finding 337's stream rule reads, for every offer carrying a DomainID it
/// meets, `accountInDomain(owner)`: the domain object and the OWNER's
/// Credential objects for the domain's accepted list. Nothing in the meta
/// names them when the owner is in good standing, and an unhydrated owner
/// reads as an orphan — devnet 5419034 3D3DF8253F2F reaped the offer it
/// should have crossed, 5419040 F225E303718B read tecPATH_PARTIAL.
fn load_domain_offer_owner_credentials(state: &mut LedgerState, url: &str, offer: &Value, ledger_index: u32) {
    let (Some(dh), Some(owner_hex)) = (offer.get("DomainID").and_then(|v| v.as_str()), offer.get("Account").and_then(|v| v.as_str())) else { return };
    let addr20 = |s: &str| -> Option<[u8; 20]> {
        if s.len() == 40 { hex::decode(s).ok().and_then(|b| b.try_into().ok()) } else { decode_address(s) }
    };
    let Some(owner) = addr20(owner_hex) else { return };
    let Ok(db) = hex::decode(dh) else { return };
    let Ok(dk) = <[u8; 32]>::try_from(db.as_slice()) else { return };
    if state.state_map.lookup(&Hash256(dk)).is_none() {
        load_object(state, url, dh, ledger_index);
    }
    let Some(dom) = state.state_map.lookup(&Hash256(dk)).and_then(|b| serde_json::from_slice::<Value>(b).ok()) else { return };
    for e in dom.get("AcceptedCredentials").and_then(|v| v.as_array()).into_iter().flatten() {
        let inner = e.get("Credential").unwrap_or(e);
        if let (Some(issuer), Some(ct)) = (
            inner.get("Issuer").and_then(|v| v.as_str()).and_then(addr20),
            inner.get("CredentialType").and_then(|v| v.as_str()).and_then(|h| hex::decode(h).ok()),
        ) {
            let k = keylet::credential_key(&owner, &issuer, &ct);
            load_object(state, url, &hex::encode_upper(k.0), ledger_index);
        }
    }
}

/// Load an account's full NFTokenPage chain at `ledger_index` via
/// account_objects — the native page-walk (max page → PreviousPageMin) needs
/// every page present, and mainnet meta only carries the pages a tx touched.
fn load_nft_pages(state: &mut LedgerState, url: &str, addr: &str, ledger_index: u32) {
    let mut marker: Option<Value> = None;
    // Mint farms run to hundreds of pages (752 seen on an xrp.cafe claim
    // account) — paginate until the marker runs dry.
    for _ in 0..60 {
        let mut params = json!({"account": addr, "ledger_index": ledger_index,
               "type": "nft_page", "limit": 400});
        if let Some(m) = &marker {
            params["marker"] = m.clone();
        }
        let Some(res) = rpc(url, "account_objects", params) else { return };
        for obj in res["account_objects"].as_array().into_iter().flatten() {
            let Some(idx) = obj["index"].as_str() else { continue };
            let Ok(kb) = hex::decode(idx) else { continue };
            if kb.len() != 32 { continue; }
            let mut node = obj.clone();
            hexify_addresses(&mut node);
            let mut k = [0u8; 32];
            k.copy_from_slice(&kb);
            let _ = state.state_map.insert(Hash256(k), serde_json::to_vec(&node).unwrap_or_default());
        }
        marker = res.get("marker").filter(|m| !m.is_null()).cloned();
        if marker.is_none() {
            return;
        }
    }
}

/// Load every RippleState an account holds at `ledger_index` via paginated
/// account_objects(type=state), the way load_nft_pages loads pages.
fn load_account_states(state: &mut LedgerState, url: &str, addr: &str, ledger_index: u32) {
    let mut marker: Option<Value> = None;
    for _ in 0..60 {
        let mut params = json!({"account": addr, "ledger_index": ledger_index,
               "type": "state", "limit": 400});
        if let Some(m) = &marker {
            params["marker"] = m.clone();
        }
        let Some(res) = rpc(url, "account_objects", params) else { return };
        for obj in res["account_objects"].as_array().into_iter().flatten() {
            let Some(idx) = obj["index"].as_str() else { continue };
            let Ok(kb) = hex::decode(idx) else { continue };
            if kb.len() != 32 { continue; }
            let mut node = obj.clone();
            hexify_addresses(&mut node);
            let mut k = [0u8; 32];
            k.copy_from_slice(&kb);
            let _ = state.state_map.insert(Hash256(k), serde_json::to_vec(&node).unwrap_or_default());
        }
        marker = res.get("marker").filter(|m| !m.is_null()).cloned();
        if marker.is_none() {
            return;
        }
    }
}

/// NFT-page pre-state for the tx types that walk pages: mint/modify/burn need
/// the owner's chain; accept needs both parties' — the counterparty is only
/// discoverable through the offer SLE, fetched here (cached) pre-hexify so
/// its Owner is still base58 for account_objects.
/// Finding 333: a DomainID transaction (Payment, OfferCreate) is judged by
/// `accountInDomain` — the domain object (already a 64-hex read key) AND, for
/// every party, the Credential objects the domain's AcceptedCredentials name.
/// The engine reads those keys and nothing in the meta names them (an
/// in-domain party changes no credential), so they must be loaded here: the
/// domain first, then keylet::credential(party, Issuer, CredentialType) per
/// accepted entry. Devnet 5419038 A4C673A4 (r4uY's hybrid offer, credential
/// 78540263… issued by the domain owner) was tecNO_PERMISSION unhydrated.
fn load_domain_credentials_for_tx(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    let Some(domain_hex) = txj.get("DomainID").and_then(|v| v.as_str()).filter(|s| s.len() == 64) else {
        return;
    };
    load_object(state, url, domain_hex, ledger_index);
    let Ok(db) = hex::decode(domain_hex) else { return };
    let mut dk = [0u8; 32];
    dk.copy_from_slice(&db);
    let Some(dom) = state.state_map.lookup(&Hash256(dk)).and_then(|b| serde_json::from_slice::<Value>(b).ok()) else {
        return;
    };
    let addr20 = |s: &str| -> Option<[u8; 20]> {
        if s.len() == 40 {
            hex::decode(s).ok().and_then(|b| b.try_into().ok())
        } else {
            decode_address(s)
        }
    };
    let parties: Vec<[u8; 20]> = ["Account", "Destination"]
        .iter()
        .filter_map(|f| txj.get(*f).and_then(|v| v.as_str()).and_then(decode_address))
        .collect();
    for e in dom.get("AcceptedCredentials").and_then(|v| v.as_array()).into_iter().flatten() {
        let inner = e.get("Credential").unwrap_or(e);
        let (Some(issuer), Some(ct)) = (
            inner.get("Issuer").and_then(|v| v.as_str()).and_then(addr20),
            inner.get("CredentialType").and_then(|v| v.as_str()).and_then(|h| hex::decode(h).ok()),
        ) else {
            continue;
        };
        for p in &parties {
            let k = keylet::credential_key(p, &issuer, &ct);
            load_object(state, url, &hex::encode_upper(k.0), ledger_index);
        }
    }
}

/// Finding 342: a transaction carrying CredentialIDs into a DepositAuth
/// destination is authorised by DepositPreauth(dst, sorted (Issuer,
/// CredentialType) of those credentials) — an object nothing in the meta
/// names when the payment succeeds. The credentials themselves are 64-hex
/// read keys (loaded already); this reads them and loads the preauth object.
fn load_credential_preauth_for_tx(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    let Some(ids) = txj.get("CredentialIDs").and_then(|v| v.as_array()) else { return };
    let Some(dst) = txj.get("Destination").and_then(|v| v.as_str()).and_then(decode_address) else { return };
    let addr20 = |s: &str| -> Option<[u8; 20]> {
        if s.len() == 40 {
            hex::decode(s).ok().and_then(|b| b.try_into().ok())
        } else {
            decode_address(s)
        }
    };
    let mut sorted: Vec<([u8; 20], Vec<u8>)> = Vec::new();
    for id in ids.iter().filter_map(|v| v.as_str()) {
        load_object(state, url, id, ledger_index);
        let Ok(kb) = hex::decode(id) else { continue };
        let Ok(k) = <[u8; 32]>::try_from(kb.as_slice()) else { continue };
        let Some(c) = state.state_map.lookup(&Hash256(k)).and_then(|b| serde_json::from_slice::<Value>(b).ok()) else { continue };
        if let (Some(issuer), Some(ct)) = (
            c.get("Issuer").and_then(|v| v.as_str()).and_then(addr20),
            c.get("CredentialType").and_then(|v| v.as_str()).and_then(|h| hex::decode(h).ok()),
        ) {
            sorted.push((issuer, ct));
        }
    }
    if sorted.is_empty() {
        return;
    }
    sorted.sort();
    sorted.dedup();
    let k = keylet::deposit_preauth_credentials_key(&dst, &sorted);
    load_object(state, url, &hex::encode_upper(k.0), ledger_index);
}

fn load_nft_pages_for_tx(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    match txj["TransactionType"].as_str() {
        Some("NFTokenMint") => {
            if let Some(a) = txj["Account"].as_str() {
                load_nft_pages(state, url, a, ledger_index);
            }
            if let Some(i) = txj.get("Issuer").and_then(|v| v.as_str()) {
                load_nft_pages(state, url, i, ledger_index);
                // ...and the issuer's ACCOUNT ROOT, which carries the
                // `NFTokenMinter` that authorises minting on their behalf.
                // Pages are not enough, and the issuer is not the submitter, so
                // the involved-account loader never fetches it. 26 sweep
                // specimens turned on this one object.
                load_account(state, url, i, ledger_index);
            }
        }
        Some("NFTokenCancelOffer") => {
            // Every id in sfNFTokenOffers: preclaim reads each to decide whether
            // the submitter may cancel it (owner / destination / expired), and
            // an id it cannot read is SKIPPED — so an unhydrated offer makes the
            // permission check pass everything. #106029108 is the specimen.
            if let Some(ids) = txj.get("NFTokenOffers").and_then(|v| v.as_array()) {
                for id in ids.iter().filter_map(|v| v.as_str()) {
                    load_object(state, url, id, ledger_index);
                }
            }
        }
        Some("NFTokenModify") | Some("NFTokenBurn") | Some("NFTokenCreateOffer") => {
            // The ISSUER's AccountRoot, for `NFTokenModify`'s authorisation
            // check: it reads the issuer's `sfNFTokenMinter`, and the issuer is
            // encoded in the NFTokenID (bytes 4..24) rather than named as a
            // transaction field — so the involved-account loader never sees it.
            // Without this the minter test reads nothing and passes everything.
            // #106374615 is the specimen (issuer rK8PZ2r6…, minter rKqqb5QZ…,
            // submitter rLGHuf12… — three different accounts).
            if let Some(idh) = txj.get("NFTokenID").and_then(|v| v.as_str()) {
                if idh.len() == 64 {
                    if let Ok(ib) = hex::decode(&idh[8..48]) {
                        if ib.len() == 20 {
                            let mut id = [0u8; 20];
                            id.copy_from_slice(&ib);
                            let k = keylet::account_root_key(&id);
                            load_object(state, url, &hex::encode_upper(k.0), ledger_index);
                        }
                    }
                }
            }
            // The seller (sfOwner, or the account for a sell offer) must own
            // the token — preclaim walks their pages for the existence check.
            //
            // ...and the CREATOR too, which `Owner`-or-`Account` skipped. On a
            // BUY offer `Owner` is the token's current holder and `Account` is
            // the party who will RECEIVE the token, so it is the creator's page
            // chain that the later accept needs. The accept cannot recover it
            // either: an offer CREATED in this same ledger does not exist at
            // seq-1, so the `ledger_entry` lookup that normally discovers the
            // counterparty finds nothing and silently loads no pages.
            //
            // #106297794 4EF69B14: tx 41 is the buy offer from
            // rhtijaf8wXPM (10 pages), tx 56 the brokered accept. With neither
            // path loading them, `find_page` could not read the max page,
            // `page_insert` fell through to "no pages yet" and CREATED one —
            // mainnet Modifies the existing 81E4939BB07D… page instead. Same
            // result and the same mutation count, one key apart.
            let mut loaded: Vec<&str> = Vec::new();
            for f in ["Owner", "Account"] {
                let Some(o) = txj.get(f).and_then(|v| v.as_str()) else { continue };
                if loaded.contains(&o) {
                    continue;
                }
                loaded.push(o);
                load_nft_pages(state, url, o, ledger_index);
            }
        }
        Some("NFTokenAcceptOffer") => {
            if let Some(a) = txj["Account"].as_str() {
                load_nft_pages(state, url, a, ledger_index);
            }
            for f in ["NFTokenSellOffer", "NFTokenBuyOffer"] {
                let Some(idx) = txj.get(f).and_then(|v| v.as_str()) else { continue };
                let Some(res) = rpc(url, "ledger_entry",
                    json!({"index": idx, "ledger_index": ledger_index})) else { continue };
                if let Some(owner) = res["node"]["Owner"].as_str() {
                    load_nft_pages(state, url, owner, ledger_index);
                    // ...and the owner's ACCOUNT ROOT. The offer's owner is not
                    // named anywhere in the transaction, so the involved-account
                    // loader never sees it — yet `NFTokenAcceptOffer::preclaim`
                    // weighs `accountFunds(bo.Owner)` against the offer, and a
                    // balance nobody loaded reads as "no opinion". That is how
                    // the funds check silently did nothing on first attempt.
                    load_account(state, url, owner, ledger_index);
                }
            }
        }
        _ => {}
    }
}

/// 20-byte currency code from a JSON currency string (3-char ISO or 40-hex).
fn currency_code(iso: &str) -> [u8; 20] {
    let mut code = [0u8; 20];
    if iso.len() == 3 {
        code[12..15].copy_from_slice(iso.as_bytes());
    } else if iso.len() == 40 {
        if let Ok(b) = hex::decode(iso) {
            if b.len() == 20 {
                code.copy_from_slice(&b);
            }
        }
    }
    code
}

fn decode_issuer(s: &str) -> Option<[u8; 20]> {
    if s.starts_with('r') {
        decode_address(s)
    } else {
        let b = hex::decode(s).ok()?;
        (b.len() == 20).then(|| {
            let mut a = [0u8; 20];
            a.copy_from_slice(&b);
            a
        })
    }
}

/// Keys the native transactor will READ that may be absent from affected-nodes
/// (mainnet didn't modify them). Loading these prevents phantom-creates and
/// gives the directory walk its root pages. Returned as upper-hex strings.
/// Transactor-specific; extend as more types are hardened.
fn native_read_keys(txj: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    // Every party's owner-directory ROOT, whatever the transaction type: any
    // transactor that files an owned object appends to the owner's directory
    // through its root (IndexPrevious → tail), and a root the state lacks
    // makes native "create" a root that exists. The per-type blocks below
    // grew one specimen at a time; #107074173 06F51E33BB43
    // (PermissionedDomainSet, 29-page dir), testnet 20863507 D958776AB6D7
    // (MPTokenIssuanceCreate) and 20863509 0AEE09161265 (MPTokenAuthorize)
    // were three more of the same shape in one afternoon.
    for f in PARTY_FIELDS {
        if let Some(a) = txj.get(f).and_then(|v| v.as_str()).and_then(decode_address) {
            keys.push(hex::encode_upper(keylet::owner_dir_key(&a).0));
            // The party's ROOT too: a transactor that answers tecNO_TARGET /
            // tecNO_ISSUER on an absent root reads the state, never the meta
            // (testnet 20863992 A80C7451A083, CredentialCreate's Subject).
            keys.push(hex::encode_upper(keylet::account_root_key(&a).0));
        }
    }
    // Issuers and subjects nested in credential arrays (AuthorizeCredentials,
    // UnauthorizeCredentials, AcceptedCredentials): testnet 20864003
    // D962386A932B read tecNO_ISSUER on an issuer the state never held.
    for f in ["AuthorizeCredentials", "UnauthorizeCredentials", "AcceptedCredentials"] {
        for e in txj.get(f).and_then(|v| v.as_array()).into_iter().flatten() {
            let inner = e.get("Credential").unwrap_or(e);
            for g in ["Issuer", "Subject"] {
                if let Some(a) = inner.get(g).and_then(|v| v.as_str()).and_then(decode_address) {
                    keys.push(hex::encode_upper(keylet::account_root_key(&a).0));
                }
            }
        }
    }
    // The sender's signer list — asfDisableMaster's alternative-key check
    // reads it (testnet 20864007 9809DC6D9D4D, tecNO_ALTERNATIVE_KEY).
    if let Some(a) = txj.get("Account").and_then(|v| v.as_str()).and_then(decode_address) {
        keys.push(hex::encode_upper(keylet::signers_key(&a).0));
    }
    // PermissionDelegationV1_1 (mainnet 2026-10-08). A transaction sent by a
    // delegate is judged against keylet::delegate(Account, Delegate) — READ,
    // never written when it allows the transaction, so it is in no metadata
    // and a sandbox without it answers terNO_DELEGATE_PERMISSION on a
    // transaction mainnet applied. The delegate pays the fee, so its root is
    // read too. The same holds for every inner of a Batch.
    let account = txj.get("Account").and_then(|v| v.as_str()).and_then(decode_address);
    if let (Some(a), Some(d)) = (account, txj.get("Delegate").and_then(|v| v.as_str()).and_then(decode_address)) {
        keys.push(hex::encode_upper(keylet::delegate_key(&a, &d).0));
        keys.push(hex::encode_upper(keylet::account_root_key(&d).0));
    }
    // DelegateSet replaces or deletes keylet::delegate(Account, Authorize)
    // when one exists: a refusal (or a no-op) leaves it out of the meta, and
    // native would then create an object that is already there (Finding 360's
    // read, which fetch_tx_bundle.py hydrates and this probe did not). The
    // Authorize root and owner directory come in through PARTY_FIELDS.
    if txj["TransactionType"].as_str() == Some("DelegateSet") {
        if let (Some(a), Some(z)) = (account, txj.get("Authorize").and_then(|v| v.as_str()).and_then(decode_address)) {
            keys.push(hex::encode_upper(keylet::delegate_key(&a, &z).0));
        }
    }
    // Every 32-byte hex field names a ledger object the transactor will
    // READ (DomainID, CheckID, Channel, NFTokenBuyOffer/SellOffer, VaultID,
    // CredentialIDs…) — a modification that leaves the object byte-identical
    // never reaches the meta, and a state without it reads tecNO_ENTRY:
    // testnet 20863999 0DF65AD75341, a PermissionedDomainSet re-filing the
    // same credential list.
    for (k, v) in txj.as_object().into_iter().flatten() {
        if k == "hash" || k == "AccountTxnID" || k == "PreviousTxnID" {
            continue;
        }
        let push = |s: &str, keys: &mut Vec<String>| {
            if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                keys.push(s.to_uppercase());
            }
        };
        match v {
            Value::String(sv) => push(sv, &mut keys),
            Value::Array(arr) => {
                for e in arr {
                    if let Some(sv) = e.as_str() {
                        push(sv, &mut keys);
                    }
                }
            }
            _ => {}
        }
    }
    // A Payment to an lsfDepositAuth destination is refused unless a
    // DepositPreauth(dst, src) object exists — and that object is READ, never
    // written, so a payment it ALLOWS touches it in no metadata and the
    // modified/deleted loader never fetches it.
    //
    // ⚠ This is the vacuous-check trap INVERTED, and the dangerous direction:
    // an unhydrated preauth does not silently disable the gate, it makes the
    // gate FIRE on a payment mainnet allows. Hydrate it with the check, never
    // after.
    if txj["TransactionType"].as_str() == Some("Payment") {
        if let (Some(src), Some(dst)) = (
            txj["Account"].as_str().and_then(decode_address),
            txj["Destination"].as_str().and_then(decode_address),
        ) {
            keys.push(hex::encode_upper(keylet::deposit_preauth_key(&dst, &src).0));
        }
    }
    // NFTokenAcceptOffer names its offers by INDEX, and the same trap the
    // credential block below describes applies with full force: a `tec` that
    // claims nothing but the fee MODIFIES neither offer, so the
    // modified/deleted loader hydrates neither, and the engine is asked to
    // judge a transaction whose offers it cannot see. It can only answer
    // tecOBJECT_NOT_FOUND.
    //
    // #106295345 A197E2D3 and six siblings across the 2026-08-14 fresh sweep
    // were all this blind spot — mainnet tecINSUFFICIENT_FUNDS against our
    // tecOBJECT_NOT_FOUND — and no engine change could have fixed them while
    // the offers were absent from the sandbox. They were 7 of the 13
    // divergences in that sweep, the single largest cluster.
    if txj["TransactionType"].as_str() == Some("NFTokenAcceptOffer") {
        for f in ["NFTokenBuyOffer", "NFTokenSellOffer"] {
            if let Some(idx) = txj.get(f).and_then(|v| v.as_str()) {
                keys.push(idx.to_ascii_uppercase());
            }
        }
    }
    // Credential transactors read keylet::credential(subject, issuer, type)
    // before doing anything. When the answer is "it already exists" the
    // transaction is fee-only, so the object never appears in mainnet's
    // affected-nodes and would go unhydrated — native would then see no
    // duplicate and create one (#105784451 8AA123A9, #105784776 07452ED7,
    // both tecDUPLICATE on mainnet).
    if matches!(
        txj["TransactionType"].as_str(),
        Some("CredentialCreate") | Some("CredentialAccept") | Some("CredentialDelete")
    ) {
        // The credential joins BOTH owner directories, so both roots must be
        // present for dir_insert to find the real chain instead of inventing a
        // root. #105909285 68872086F0B4 lands on a TAIL page of the issuer's
        // multi-page dir (1D0093BB, IndexPrevious 3).
        for f in ["Account", "Subject", "Issuer"] {
            if let Some(a) = txj.get(f).and_then(|v| v.as_str()).and_then(decode_address) {
                keys.push(hex::encode_upper(keylet::owner_dir_key(&a).0));
            }
        }
        // Whichever party the transaction does not name is the sender:
        // CredentialCreate carries Subject and issues as Account, while
        // CredentialAccept carries Issuer and is accepted by the Subject.
        let account = txj["Account"].as_str().and_then(decode_address);
        let issuer = txj
            .get("Issuer")
            .and_then(|v| v.as_str())
            .and_then(decode_address)
            .or(account);
        let subject = txj
            .get("Subject")
            .and_then(|v| v.as_str())
            .and_then(decode_address)
            .or(account);
        if let (Some(subject), Some(issuer), Some(ct)) = (
            subject,
            issuer,
            txj.get("CredentialType").and_then(|v| v.as_str()),
        ) {
            let ct_bytes = hex::decode(ct).unwrap_or_else(|_| ct.as_bytes().to_vec());
            let mut buf = Vec::with_capacity(2 + 20 + 20 + ct_bytes.len());
            buf.extend_from_slice(&[0x00, 0x44]); // LedgerNameSpace::Credential
            buf.extend_from_slice(&subject);
            buf.extend_from_slice(&issuer);
            buf.extend_from_slice(&ct_bytes);
            keys.push(hex::encode_upper(
                xrpl_ledger::shamap::hash::sha512_half(&buf).0,
            ));
        }
    }
    // Both rest an NFTokenOffer in the sender's owner directory — a mint only
    // when it carries `Amount` (featureNFTokenMintOffer), CreateOffer always.
    // The dir ROOT has to be here for load_owner_dir_tail to read its
    // IndexPrevious and pull the tail page; without the root the tail lookup
    // silently no-ops and native invents a fresh root. #105815415 D44804DCF372:
    // mainnet Modifies rKqqb5QZ's tail 215726948B, we Created root 8329A644.
    if matches!(
        txj["TransactionType"].as_str(),
        Some("NFTokenCreateOffer") | Some("NFTokenMint")
    ) {
        if let Some(acct) = txj["Account"].as_str().and_then(decode_address) {
            keys.push(hex::encode_upper(keylet::owner_dir_key(&acct).0));
        }
    }
    if txj["TransactionType"].as_str() == Some("TrustSet") {
        if let (Some(acct), Some(limit)) = (
            txj["Account"].as_str().and_then(decode_address),
            txj.get("LimitAmount"),
        ) {
            if let (Some(issuer), Some(cur)) = (
                limit.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
                limit.get("currency").and_then(|v| v.as_str()),
            ) {
                let currency = currency_code(cur);
                keys.push(hex::encode_upper(keylet::ripple_state_key(&acct, &issuer, &currency).0));
                keys.push(hex::encode_upper(keylet::owner_dir_key(&acct).0));
                keys.push(hex::encode_upper(keylet::owner_dir_key(&issuer).0));
            }
        }
    }
    if txj["TransactionType"].as_str() == Some("OfferCancel") {
        if let (Some(acct), Some(seq)) = (
            txj["Account"].as_str().and_then(decode_address),
            txj.get("OfferSequence").and_then(|v| v.as_u64()),
        ) {
            keys.push(hex::encode_upper(keylet::offer_key(&acct, seq as u32).0));
            keys.push(hex::encode_upper(keylet::owner_dir_key(&acct).0));
        }
    }
    if txj["TransactionType"].as_str() == Some("Payment") {
        let acct = txj["Account"].as_str().and_then(decode_address);
        let dest = txj.get("Destination").and_then(|v| v.as_str()).and_then(decode_address);
        let mut line_for = |who: Option<[u8; 20]>, amt: Option<&Value>, keys: &mut Vec<String>| {
            let (Some(w), Some(a)) = (who, amt) else { return };
            let (Some(iss), Some(cur)) = (
                a.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
                a.get("currency").and_then(|v| v.as_str()),
            ) else { return };
            let c = currency_code(cur);
            keys.push(hex::encode_upper(keylet::ripple_state_key(&w, &iss, &c).0));
            keys.push(hex::encode_upper(keylet::owner_dir_key(&iss).0));
        };
        let amt = txj.get("Amount");
        let sm = txj.get("SendMax");
        line_for(acct, amt, &mut keys);
        line_for(dest, amt, &mut keys);
        line_for(acct, sm, &mut keys);
        if let Some(a) = acct {
            keys.push(hex::encode_upper(keylet::owner_dir_key(&a).0));
        }
        if let Some(d) = dest {
            keys.push(hex::encode_upper(keylet::owner_dir_key(&d).0));
        }
        // PATH HOPS. We hydrated only the Amount and SendMax currencies, never
        // the intermediate ones named in `Paths` — so a payment that ripples
        // through a third currency saw no trust line for that hop, ran
        // trustCreate for a line that already exists, and invented a directory
        // page to hold it.
        //
        // #105831615 D58D4A73BA32 pays itself PHNIX from XRP via a BTC hop
        // (rBitcoiN). Mainnet's 6 nodes are ALL Modified — no CreatedNode at
        // all — while we Created 26F61E51, a DirectoryNode whose single entry
        // is the sender's existing BTC line 506D09E5. The same phantom key
        // turned up in four payments across three ledgers, which is what marked
        // it as a harness gap rather than engine arithmetic.
        if let Some(paths) = txj.get("Paths").and_then(|v| v.as_array()) {
            for path in paths.iter().filter_map(|p| p.as_array()) {
                for step in path {
                    let Some(iss) = step
                        .get("issuer")
                        .and_then(|v| v.as_str())
                        .and_then(decode_issuer)
                    else { continue };
                    keys.push(hex::encode_upper(keylet::owner_dir_key(&iss).0));
                    let Some(cur) = step.get("currency").and_then(|v| v.as_str()) else { continue };
                    let c = currency_code(cur);
                    // The hop can be held by either end of the payment, and by
                    // an account the step names outright.
                    for who in [acct, dest, step.get("account").and_then(|v| v.as_str()).and_then(decode_address)]
                        .into_iter()
                        .flatten()
                    {
                        keys.push(hex::encode_upper(keylet::ripple_state_key(&who, &iss, &c).0));
                        keys.push(hex::encode_upper(keylet::owner_dir_key(&who).0));
                    }
                }
            }
        }
    }
    if txj["TransactionType"].as_str() == Some("TicketCreate") {
        if let Some(acct) = txj["Account"].as_str().and_then(decode_address) {
            keys.push(hex::encode_upper(keylet::owner_dir_key(&acct).0));
        }
    }
    if matches!(txj["TransactionType"].as_str(), Some("OracleSet") | Some("OracleDelete")) {
        if let (Some(acct), Some(doc)) = (
            txj["Account"].as_str().and_then(decode_address),
            txj.get("OracleDocumentID").and_then(|v| v.as_u64()),
        ) {
            keys.push(hex::encode_upper(keylet::oracle_key(&acct, doc as u32).0));
            keys.push(hex::encode_upper(keylet::owner_dir_key(&acct).0));
        }
    }
    if txj["TransactionType"].as_str() == Some("EscrowCreate") {
        // An escrow is listed in the sender's owner directory, the
        // destination's, and — for an IOU — the ISSUER's. Every one of those
        // roots has to be present or the append invents a fresh directory
        // (load_owner_dir_tail then fetches the tail page). #105823810
        // 6AB38288 escrows STSH whose issuer has a MULTI-PAGE owner dir:
        // without it we Created root D95F419E where mainnet Modified page
        // FC62D551. Same shape as the CheckCash gap fixed in 7eb0dca.
        for f in ["Account", "Destination"] {
            if let Some(a) = txj[f].as_str().and_then(decode_address) {
                keys.push(hex::encode_upper(keylet::owner_dir_key(&a).0));
            }
        }
        if let Some(iss) = txj
            .get("Amount")
            .and_then(|a| a.get("issuer"))
            .and_then(|v| v.as_str())
            .and_then(decode_issuer)
        {
            keys.push(hex::encode_upper(keylet::owner_dir_key(&iss).0));
            // The SENDER's and DESTINATION's trust lines for the escrowed
            // IOU: escrowCreatePreclaimHelper reads both (tecNO_LINE, the
            // frozen tests, and the funds test), and a fee-only refusal's
            // meta touches neither. Without this the sender's 1e9 holding
            // read as NOTHING and the engine answered tecUNFUNDED_PAYMENT
            // where mainnet's refusal was the doApply time rule
            // (#106261496 C9BB730F and 13 siblings).
            if let Some(cur) = txj
                .get("Amount")
                .and_then(|a| a.get("currency"))
                .and_then(|v| v.as_str())
            {
                for f in ["Account", "Destination"] {
                    if let Some(who) = txj[f].as_str().and_then(decode_address) {
                        keys.push(hex::encode_upper(
                            keylet::ripple_state_key(&who, &iss, &currency_code(cur)).0,
                        ));
                    }
                }
            }
        }
    }
    if txj["TransactionType"].as_str() == Some("CheckCash") {
        if let Some(cid) = txj.get("CheckID").and_then(|v| v.as_str()) {
            keys.push(cid.to_uppercase());
        }
        if let Some(acct) = txj["Account"].as_str().and_then(decode_address) {
            keys.push(hex::encode_upper(keylet::owner_dir_key(&acct).0));
        }
        // The cashed IOU's issuer co-owns the new trust line, so its owner
        // directory root must be loaded too — otherwise the append invents a
        // fresh directory (load_owner_dir_tail then loads its last page).
        for f in ["DeliverMin", "Amount"] {
            if let Some(iss) = txj.get(f)
                .and_then(|a| a.get("issuer"))
                .and_then(|v| v.as_str())
                .and_then(decode_issuer)
            {
                keys.push(hex::encode_upper(keylet::owner_dir_key(&iss).0));
            }
        }
    }
    if txj["TransactionType"].as_str() == Some("CheckCreate") {
        if let (Some(acct), Some(dest)) = (
            txj["Account"].as_str().and_then(decode_address),
            txj.get("Destination").and_then(|v| v.as_str()).and_then(decode_address),
        ) {
            keys.push(hex::encode_upper(keylet::owner_dir_key(&acct).0));
            keys.push(hex::encode_upper(keylet::owner_dir_key(&dest).0));
        }
    }
    if txj["TransactionType"].as_str() == Some("OfferCreate") {
        if let Some(acct) = txj["Account"].as_str().and_then(decode_address) {
            keys.push(hex::encode_upper(keylet::owner_dir_key(&acct).0));
        }
        // The ISSUERS' owner dirs too, not just the account's. A crossing that
        // hands the taker an IOU for the first time creates a trust line, which
        // is inserted into BOTH sides' directories — and an IOU issuer's is
        // enormous. #105920238 483655735D99, #105923760 D62C0C4874E8 and
        // #105936921 8D89EF468CFB (three different ledgers) all Created the
        // SAME root 72D151A0 — rMxCKbED, the RLUSD issuer, whose directory runs
        // to IndexPrevious 0xe92, i.e. 3730 pages — where mainnet Modified a
        // tail page. A key that is constant across unrelated ledgers is always
        // this: our view of a multi-page directory, never engine arithmetic.
        for f in ["TakerPays", "TakerGets"] {
            if let Some(iss) = txj
                .get(f)
                .and_then(|a| a.get("issuer"))
                .and_then(|v| v.as_str())
                .and_then(decode_issuer)
            {
                keys.push(hex::encode_upper(keylet::owner_dir_key(&iss).0));
            }
        }
        let cur20 = |v: &Value| -> Option<[u8; 20]> {
            match v {
                Value::String(_) => Some([0u8; 20]),
                Value::Object(o) => {
                    let c = o.get("currency")?.as_str()?;
                    if c == "XRP" { return Some([0u8; 20]); }
                    if c.len() == 40 {
                        return <[u8; 20]>::try_from(hex::decode(c).ok()?.as_slice()).ok();
                    }
                    let cb = c.as_bytes();
                    if cb.is_empty() || cb.len() > 8 { return None; }
                    let mut b = [0u8; 20];
                    b[12..12 + cb.len()].copy_from_slice(cb);
                    Some(b)
                }
                _ => None,
            }
        };
        let iss20 = |v: &Value| -> Option<[u8; 20]> {
            match v {
                Value::String(_) => Some([0u8; 20]),
                Value::Object(o) => decode_issuer(o.get("issuer")?.as_str()?),
                _ => None,
            }
        };
        if let (Some(p), Some(g)) = (txj.get("TakerPays"), txj.get("TakerGets")) {
            if let (Some(q), Some(pc), Some(gc), Some(pi), Some(gi)) = (
                keylet::offer_quality(p, g), cur20(p), cur20(g), iss20(p), iss20(g),
            ) {
                let domain = txj.get("DomainID").and_then(|v| v.as_str())
                    .and_then(|s| hex::decode(s).ok())
                    .filter(|b| b.len() == 32)
                    .map(|b| {
                        let mut d = [0u8; 32];
                        d.copy_from_slice(&b);
                        Hash256(d)
                    });
                let base = match &domain {
                    Some(d) => keylet::book_base_domain(&pc, &gc, &pi, &gi, d),
                    None => keylet::book_base(&pc, &gc, &pi, &gi),
                };
                keys.push(hex::encode_upper(keylet::book_dir_key(&base, q).0));
            }
            // The taker's gets-side trust line decides fundedness for IOU
            // sales — mainnet never touches it on a pure placement, so it
            // must be loaded explicitly or available() starves.
            if let (Some(acct), Some(gobj)) = (txj["Account"].as_str().and_then(decode_address), g.as_object()) {
                if let (Some(gi2), Some(gcs)) = (
                    gobj.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
                    gobj.get("currency").and_then(|v| v.as_str()),
                ) {
                    let currency = currency_code(gcs);
                    keys.push(hex::encode_upper(keylet::ripple_state_key(&acct, &gi2, &currency).0));
                }
            }
            // …and the PAYS-side line: OfferCreate::preclaim's checkAcceptAsset
            // reads the taker's line for the currency it will RECEIVE when
            // that issuer sets lsfRequireAuth (no line → tecNO_LINE, line
            // without the auth bit → tecNO_AUTH). A pure placement never
            // touches that line either, so meta carries nothing. #106821332
            // A56150E02425: rGMgDw64 buying USDV (issuer rfffsukW, RequireAuth
            // set) with a line that mainnet accepted; unhydrated, the native
            // leg refused tecNO_LINE — green under probe_bundle.
            if let (Some(acct), Some(pobj)) = (txj["Account"].as_str().and_then(decode_address), p.as_object()) {
                if let (Some(pi2), Some(pcs)) = (
                    pobj.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
                    pobj.get("currency").and_then(|v| v.as_str()),
                ) {
                    let currency = currency_code(pcs);
                    keys.push(hex::encode_upper(keylet::ripple_state_key(&acct, &pi2, &currency).0));
                }
            }
        }
    }
    if txj["TransactionType"].as_str() == Some("NFTokenCreateOffer") {
        if let Some(acct) = txj["Account"].as_str().and_then(decode_address) {
            keys.push(hex::encode_upper(keylet::owner_dir_key(&acct).0));
            // Finding 309's funds test on an IOU Amount reads the creator's
            // line with the issuer and the issuer's root (testnet 20864090
            // FFC112235EE7 read tecNO_LINE unhydrated).
            if let Some(a) = txj.get("Amount").filter(|a| a.is_object()) {
                if let (Some(cur), Some(iss)) = (a.get("currency").and_then(|v| v.as_str()), a.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer)) {
                    keys.push(hex::encode_upper(keylet::ripple_state_key(&acct, &iss, &currency_code(cur)).0));
                    keys.push(hex::encode_upper(keylet::account_root_key(&iss).0));
                }
            }
        }
        if let Some(nft_id) = txj.get("NFTokenID").and_then(|v| v.as_str())
            .and_then(|s| hex::decode(s).ok())
            .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        {
            let nft_id = Hash256(nft_id);
            let sell = txj.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0) & 1 != 0;
            let root = if sell {
                keylet::nft_sell_offers_key(&nft_id)
            } else {
                keylet::nft_buy_offers_key(&nft_id)
            };
            keys.push(hex::encode_upper(root.0));
        }
    }
    keys
}

/// Load the directory pages a TrustSet's line removal touches. Never walks the
/// chain (gateway issuers have thousands of pages — a full-chain fetch is
/// thousands of sequential RPCs): reads the line's LowNode/HighNode page
/// hints — rippled's own no-walk design — and loads just those pages. The dir
/// ROOT pages are already loaded via `native_read_keys`.
fn load_trustline_hint_pages(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    if txj["TransactionType"].as_str() != Some("TrustSet") {
        return;
    }
    let (Some(a), Some(la)) = (txj["Account"].as_str(), txj.get("LimitAmount")) else { return };
    let (Some(i), Some(c)) = (la["issuer"].as_str(), la["currency"].as_str()) else { return };
    let Some(res) = rpc(url, "ledger_entry", json!({
        "ripple_state": {"accounts": [a, i], "currency": c},
        "ledger_index": ledger_index
    })) else { return };
    let Some(node) = res.get("node") else { return };
    let hint = |v: Option<&Value>| {
        v.and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok())))
            .unwrap_or(0)
    };
    let (Some(acct), Some(issuer)) = (decode_address(a), decode_issuer(i)) else { return };
    let (low, high) = if acct < issuer { (acct, issuer) } else { (issuer, acct) };
    for (owner, n) in [(low, hint(node.get("LowNode"))), (high, hint(node.get("HighNode")))] {
        if n != 0 {
            let root = keylet::owner_dir_key(&owner);
            load_object(state, url, &hex::encode_upper(keylet::dir_page_key(&root, n).0), ledger_index);
        }
    }
}

/// Load the LAST page of an owner directory about to receive a new object. A tx
/// that merely appends a trust line lands it on the dir's last page
/// (root.IndexPrevious), which the meta never carries — without it dir_insert
/// cannot see the existing (multi-page) directory and invents a fresh root. The
/// dir ROOTS are already loaded via native_read_keys. #105798519 CheckCash
/// 8FBBA125: the cashed SAM line appends to the SAM issuer's 58-page dir (root
/// D2215EC9, last page BA1033D3); mainnet Modifies BA1033D3, we Created D2215EC9.
/// The whole owner-directory CHAIN plus every object it lists.
///
/// `AccountDelete::preclaim` decides tecHAS_OBLIGATIONS by walking the
/// directory and reading each entry's LedgerEntryType — and a refusal touches
/// NOTHING, so neither the pages nor the objects appear in mainnet's metadata
/// and the modified/deleted loader fetches none of them. #106322004 77C5E61D
/// is that: OwnerCount 0 with one Escrow, invisible to us, so we deleted an
/// account mainnet keeps.
fn load_owner_dir_chain(state: &mut LedgerState, url: &str, owner: &[u8; 20], ledger_index: u32) {
    let root = keylet::owner_dir_key(owner);
    let mut key = root;
    for _ in 0..64 {
        let idx_hex = hex::encode_upper(key.0);
        let Some(res) = rpc(url, "ledger_entry",
            json!({"index": idx_hex, "ledger_index": ledger_index})) else { return };
        let Some(node) = res.get("node") else { return };
        let mut page = node.clone();
        hexify_addresses(&mut page);
        let _ = state.state_map.insert(key, serde_json::to_vec(&page).unwrap_or_default());
        for i in node["Indexes"].as_array().into_iter().flatten() {
            if let Some(s) = i.as_str() {
                load_object(state, url, s, ledger_index);
            }
        }
        let next = node
            .get("IndexNext")
            .and_then(|v| {
                v.as_u64().or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
            })
            .unwrap_or(0);
        if next == 0 {
            return;
        }
        key = keylet::dir_page_key(&root, next);
    }
}

/// Transaction fields that name a party whose owner directory an insert may
/// touch. Address-valued only (issuer fields inside amounts are handled per
/// type below).
const PARTY_FIELDS: [&str; 7] = ["Account", "Destination", "Owner", "Issuer", "Subject", "Holder", "Authorize"];

/// AccountDelete: the blocker test walks the WHOLE owner directory and reads
/// every object in it (finding 354 / campaign 11) — every page, every index.
fn load_account_delete_prestate(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    if txj["TransactionType"].as_str() != Some("AccountDelete") {
        return;
    }
    let Some(acct) = txj["Account"].as_str().and_then(decode_address) else { return };
    let root = keylet::owner_dir_key(&acct);
    let mut page = root;
    for _ in 0..64 {
        let k = hex::encode_upper(page.0);
        load_object(state, url, &k, ledger_index);
        let Some(pj) = state.state_map.lookup(&page).and_then(|b| serde_json::from_slice::<Value>(b).ok()) else { break };
        for ix in pj.get("Indexes").and_then(|v| v.as_array()).into_iter().flatten() {
            if let Some(h) = ix.as_str() {
                load_object(state, url, h, ledger_index);
            }
        }
        let next = pj.get("IndexNext").and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))).unwrap_or(0);
        if next == 0 {
            break;
        }
        page = keylet::dir_page_key(&root, next);
    }
}

fn load_owner_dir_tail(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    if txj["TransactionType"].as_str() == Some("AccountDelete") {
        if let Some(a) = txj["Account"].as_str().and_then(decode_address) {
            load_owner_dir_chain(state, url, &a, ledger_index);
        }
    }
    let mut owners: Vec<[u8; 20]> = Vec::new();
    // Every party's tail page (see `native_read_keys`: the root alone is not
    // enough — the insert lands on root.IndexPrevious).
    for f in PARTY_FIELDS {
        if let Some(a) = txj.get(f).and_then(|v| v.as_str()).and_then(decode_address) {
            owners.push(a);
        }
    }
    if txj["TransactionType"].as_str() == Some("EscrowCreate") {
        for f in ["Account", "Destination"] {
            if let Some(a) = txj[f].as_str().and_then(decode_address) {
                owners.push(a);
            }
        }
        if let Some(iss) = txj
            .get("Amount")
            .and_then(|a| a.get("issuer"))
            .and_then(|v| v.as_str())
            .and_then(decode_issuer)
        {
            owners.push(iss);
        }
    }
    // Credentials append to BOTH parties' owner directories, and an issuer's
    // can be many pages long — only the tail receives the insert.
    if matches!(
        txj["TransactionType"].as_str(),
        Some("CredentialCreate") | Some("CredentialAccept") | Some("CredentialDelete")
    ) {
        for f in ["Account", "Subject", "Issuer"] {
            if let Some(a) = txj.get(f).and_then(|v| v.as_str()).and_then(decode_address) {
                owners.push(a);
            }
        }
    }
    // A crossing OfferCreate can hand the taker an IOU it has never held,
    // creating a trust line that appends to the ISSUER's owner directory —
    // which for a real issuer is thousands of pages long. Only the tail page
    // (root.IndexPrevious) receives it, and the meta never carries that page.
    if txj["TransactionType"].as_str() == Some("OfferCreate") {
        if let Some(a) = txj["Account"].as_str().and_then(decode_address) {
            owners.push(a);
        }
        for f in ["TakerPays", "TakerGets"] {
            if let Some(iss) = txj
                .get(f)
                .and_then(|a| a.get("issuer"))
                .and_then(|v| v.as_str())
                .and_then(decode_issuer)
            {
                owners.push(iss);
            }
        }
    }
    // A mint carrying `Amount` rests a sell offer (featureNFTokenMintOffer),
    // and NFTokenCreateOffer always rests one — both append to the owner's
    // directory. #105815415 D44804DCF372: rKqqb5QZ is a prolific minter whose
    // owner dir is multi-page (root 8329A644, IndexNext aee9 / IndexPrevious
    // d2eb); mainnet Modifies the tail 215726948B, we Created the root.
    if matches!(
        txj["TransactionType"].as_str(),
        Some("NFTokenCreateOffer") | Some("NFTokenMint")
    ) {
        if let Some(a) = txj["Account"].as_str().and_then(decode_address) {
            owners.push(a);
        }
    }
    if txj["TransactionType"].as_str() == Some("CheckCash") {
        if let Some(a) = txj["Account"].as_str().and_then(decode_address) {
            owners.push(a);
        }
        for f in ["DeliverMin", "Amount"] {
            if let Some(iss) = txj.get(f)
                .and_then(|a| a.get("issuer"))
                .and_then(|v| v.as_str())
                .and_then(decode_issuer)
            {
                owners.push(iss);
            }
        }
    }
    for owner in owners {
        let root = keylet::owner_dir_key(&owner);
        let last = state.state_map.lookup(&root).and_then(|b| {
            serde_json::from_slice::<Value>(b).ok().and_then(|v| {
                v.get("IndexPrevious").and_then(|p| {
                    p.as_u64().or_else(|| p.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
                })
            })
        });
        if let Some(n) = last.filter(|n| *n != 0) {
            let tail = keylet::dir_page_key(&root, n);
            load_object(state, url, &hex::encode_upper(tail.0), ledger_index);
            // ...and the page BEFORE the tail. If this tx empties the tail it
            // is DELETED (`ApplyView::dirRemove` erases any empty non-root
            // page and relinks), and the following insert lands on whatever is
            // the tail THEN. Unknown, we invent it — losing however many
            // entries it really holds.
            //
            // #105886344 E430B7E92B22: rGV6cX cancels its own offer, the only
            // entry on tail page 0x12f2e (890F7D4B), and rests a new one.
            // rippled erases 0x12f2e, finds page 0x12f2d (828BB495) FULL at 32
            // entries, and so allocates 0x12f2e again — the same key, which
            // the state table folds into a plain Modify. We had never loaded
            // 0x12f2d, so we appended into a phantom empty page and emitted it
            // Created, plus a Deleted tail and a Modified root: 9 mutations
            // against 7. `parity_probe` stays CLEAN throughout because libxrpl
            // reads through a callback view and just fetches the page.
            let prev = state.state_map.lookup(&tail).and_then(|b| {
                serde_json::from_slice::<Value>(b).ok().and_then(|v| {
                    v.get("IndexPrevious").and_then(|p| {
                        p.as_u64().or_else(|| p.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
                    })
                })
            });
            if let Some(m) = prev.filter(|m| *m != 0 && *m != n) {
                let pk = hex::encode_upper(keylet::dir_page_key(&root, m).0);
                load_object(state, url, &pk, ledger_index);
            }
        }
    }
}

/// Load the order book a cross-currency Payment crosses. Mainnet meta only
/// shows CONSUMED liquidity — the book a failed (or partially-filling) payment
/// walked is invisible, so native read tecPATH_DRY where mainnet delivered.
/// `book_offers` at `ledger_index` is used purely for KEY DISCOVERY (offer
/// indexes, their directory pages, the makers); every object then loads
/// through `ledger_entry` like the rest of the pre-state. `books_seen` dedups
/// per (pays, gets) pair — pre-state is all at seq-1, so one fetch per book
/// per ledger suffices.
fn load_payment_books(
    state: &mut LedgerState,
    url: &str,
    txj: &Value,
    ledger_index: u32,
    books_seen: &mut HashSet<String>,
) {
    // Payment: spend SendMax to deliver Amount — possibly through the FIRST
    // path's intermediate currencies (multi-hop strand: one book per adjacent
    // pair). OfferCreate: spend TakerGets to acquire TakerPays.
    let spec = |v: &Value| -> Option<Value> {
        match v {
            Value::String(_) => Some(json!({"currency": "XRP"})),
            Value::Object(o) => Some(json!({
                "currency": o.get("currency")?.clone(),
                "issuer": o.get("issuer")?.clone(),
            })),
            _ => None,
        }
    };
    // ONE CHAIN PER NAMED PATH. This built its chain from `paths.first()`
    // alone, mirroring the engine's own old limitation — so once the engine
    // started flowing a strand per path, every strand past the first replayed
    // against a pre-state that had no book and no POOL for its hops, and read
    // as dry no matter what the engine did.
    //
    // #106156904 341030105165: SendMax 7.203546 USDT for 0.095 SOL over six
    // paths. Mainnet routes path 2, USDT->XRPS->SOL, and both hops are AMM
    // POOLS (rLxvTCgtXMdA fee 204, rK7EaS5bTdZc fee 402) — which is why its
    // meta carries seven RippleStates and not one Offer. Neither pool was
    // hydrated, `amm_swap::discover` returned None, and DX_AMM printed nothing
    // at all for the transaction.
    let mut chains: Vec<Vec<Value>> = Vec::new();
    match txj["TransactionType"].as_str() {
        Some("Payment") => {
            let Some(sm) = txj.get("SendMax") else { return };
            let (Some(s), Some(w)) = (spec(sm), spec(&txj["Amount"])) else { return };
            // PURE-ACCOUNT paths (rippling): the engine's DirectStepI hops
            // read every MUTUAL line along the account sequence plus each
            // account's TransferRate, and a fee-only refusal's meta touches
            // none of them. The sequence is computed by the SAME normalizer
            // the engine uses (direct_step::pure_account_sequence), so the
            // check and its hydration cannot drift.
            {
                let iou_iss = |v: &Value| -> Option<[u8; 20]> {
                    v.get("issuer").and_then(|i| i.as_str()).and_then(decode_address)
                };
                let iou_cur = |v: &Value| -> Option<String> {
                    v.get("currency").and_then(|c| c.as_str()).map(str::to_string)
                };
                if let (Some(src), Some(dst), Some(smi), Some(di), Some(c1), Some(c2)) = (
                    txj["Account"].as_str().and_then(decode_address),
                    txj["Destination"].as_str().and_then(decode_address),
                    iou_iss(sm),
                    iou_iss(&txj["Amount"]),
                    iou_cur(sm),
                    iou_cur(&txj["Amount"]),
                ) {
                    if c1 == c2 {
                        let cur20 = currency_code(&c1);
                        // The DEFAULT strand's account sequence too (els = []):
                        // a no-Paths same-currency payment rests entirely on
                        // the mutual lines of src/[issuers]/dst, and a
                        // fee-only refusal's meta names none of them.
                        let empty: Vec<Value> = Vec::new();
                        let default_and_named = std::iter::once(empty.as_slice()).chain(
                            txj["Paths"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|p| p.as_array())
                                .map(|v| v.as_slice()),
                        );
                        for p in default_and_named {
                            let Some(seq) = xrpl_ledger::tx::direct_step::pure_account_sequence(
                                &src, &dst, &di, &smi, p,
                            ) else {
                                continue;
                            };
                            for a in &seq {
                                // By ledger index — no base58 round-trip.
                                let k = hex::encode_upper(keylet::account_root_key(a).0);
                                load_object(&mut *state, url, &k, ledger_index);
                            }
                            for wpair in seq.windows(2) {
                                let k = hex::encode_upper(
                                    keylet::ripple_state_key(&wpair[0], &wpair[1], &cur20).0,
                                );
                                load_object(&mut *state, url, &k, ledger_index);
                            }
                        }
                    }
                }
            }
            // MIXED paths (runs + books): hydrate every run hop's mutual
            // line and both accounts, and push each book hop's spec pair
            // into `chains` so the book/AMM loader below fetches the
            // RE-ANCHORED books — the ones the runs walk the value into
            // (#106311829: the real crossed book is USD.rvYAfWj, an issuer
            // that appears nowhere in the tx as a currency element's
            // issuer). Same normalizer as the engine.
            {
                use xrpl_ledger::tx::direct_step as ds;
                let leg_of_spec = |v: &Value| -> Option<xrpl_ledger::tx::offer::Leg> {
                    match v {
                        Value::String(_) => Some(xrpl_ledger::tx::offer::Leg {
                            xrp: true, cur: [0u8; 20], issuer: [0u8; 20],
                        }),
                        Value::Object(o) => {
                            let c = o.get("currency")?.as_str()?;
                            let iss = o.get("issuer")?.as_str().and_then(decode_address)?;
                            Some(xrpl_ledger::tx::offer::Leg {
                                xrp: false, cur: currency_code(c), issuer: iss,
                            })
                        }
                        _ => None,
                    }
                };
                let spec_of_leg = |l: &xrpl_ledger::tx::offer::Leg| -> Value {
                    if l.xrp {
                        json!({"currency": "XRP"})
                    } else {
                        let c = std::str::from_utf8(&l.cur[12..15])
                            .ok()
                            .filter(|s| s.chars().all(|ch| ch.is_ascii_alphanumeric()) && l.cur[..12] == [0u8; 12] && l.cur[15..] == [0u8; 5])
                            .map(str::to_string)
                            .unwrap_or_else(|| hex::encode_upper(l.cur));
                        json!({"currency": c, "issuer": ds::encode_address(&l.issuer)})
                    }
                };
                if let (Some(src), Some(dst), Some(sl), Some(wl)) = (
                    txj["Account"].as_str().and_then(decode_address),
                    txj["Destination"].as_str().and_then(decode_address),
                    leg_of_spec(sm),
                    leg_of_spec(&txj["Amount"]),
                ) {
                    for p in txj["Paths"].as_array().into_iter().flatten().filter_map(|p| p.as_array()) {
                        let Some(segs) = ds::mixed_layout(&src, &dst, &sl, &wl, p) else {
                            continue;
                        };
                        for seg in &segs {
                            match seg {
                                ds::SegLayout::Run(hops) => {
                                    for h in hops {
                                        for a in [&h.src, &h.dst] {
                                            let k = hex::encode_upper(keylet::account_root_key(a).0);
                                            load_object(&mut *state, url, &k, ledger_index);
                                        }
                                        let k = hex::encode_upper(
                                            keylet::ripple_state_key(&h.src, &h.dst, &h.cur).0,
                                        );
                                        load_object(&mut *state, url, &k, ledger_index);
                                    }
                                }
                                ds::SegLayout::Book { from, to } => {
                                    chains.push(vec![spec_of_leg(from), spec_of_leg(to)]);
                                }
                            }
                        }
                    }
                }
            }
            let paths = txj["Paths"].as_array().filter(|p| !p.is_empty());
            match paths {
                Some(ps) => {
                    for p in ps.iter().filter_map(|p| p.as_array()) {
                        let mut chain = vec![s.clone()];
                        for el in p {
                            match el.get("currency") {
                                Some(cur) if cur == "XRP" => {
                                    chain.push(json!({"currency": "XRP"}));
                                }
                                Some(cur) => {
                                    if let Some(iss) = el.get("issuer") {
                                        chain.push(
                                            json!({"currency": cur.clone(), "issuer": iss.clone()}),
                                        );
                                    }
                                }
                                // ISSUER-ONLY element (type 32): the running
                                // currency carries over — the engine now builds
                                // the same-currency cross-issuer book for it,
                                // and skipping it here left that book (and its
                                // pool) unhydrated, reading as EMPTY: CF3FFF81
                                // stayed tecPATH_DRY after the engine fix
                                // because the USD.rvYA→USD.rhub8 book never
                                // loaded.
                                None => {
                                    let prev_cur = chain
                                        .last()
                                        .and_then(|c| c.get("currency"))
                                        .filter(|c| c.as_str() != Some("XRP"))
                                        .cloned();
                                    if let (Some(iss), Some(pc)) = (el.get("issuer"), prev_cur) {
                                        chain.push(json!({"currency": pc, "issuer": iss.clone()}));
                                    }
                                }
                            }
                        }
                        chain.push(w.clone());
                        chains.push(chain);
                    }
                    // ...AND THE DEFAULT PATH. rippled builds the default
                    // strand ALONGSIDE every named path unless tfNoRippleDirect
                    // (0x00010000), so `SendMax -> Amount` is a book the
                    // payment can consume even when `Paths` routes elsewhere.
                    // Deriving chains from `Paths` alone missed it, and an
                    // unfetched book reads as EMPTY rather than as unknown:
                    // `strand_upper_bound` returns None for a chain with no book
                    // or pool, so the default strand is dropped from the round
                    // ordering and its liquidity is silently invisible.
                    //
                    // #105973456 E2DBEAA1: a circular tfPartialPayment routing
                    // FUZZY > XRP > EVR by Paths, no tfNoRippleDirect. Mainnet
                    // ALSO fills from the direct FUZZY/EVR book — maker
                    // rNomEcvKP4E5dA, whose FUZZY and EVR lines are exactly the
                    // two nodes we were missing (8 mutations against 10). Our
                    // DX_PAY showed `order=[(1, …)]`: the strand was built and
                    // then dropped for want of a book nobody fetched.
                    let no_direct = txj["Flags"].as_u64().unwrap_or(0) & 0x0001_0000 != 0;
                    if !no_direct {
                        chains.push(vec![s.clone(), w.clone()]);
                    }
                }
                None => chains.push(vec![s, w]),
            }
        }
        Some("OfferCreate") => {
            let (Some(s), Some(w)) = (spec(&txj["TakerGets"]), spec(&txj["TakerPays"])) else { return };
            chains.push(vec![s, w]);
        }
        _ => return,
    }
    // `books_seen` dedups across chains, so paths that share a hop pair — and
    // they usually do, every one of #106156904's six ends in SOL — cost one
    // load between them, not one each.
    for chain in &chains {
        for pair in chain.windows(2) {
            load_book_pair(state, url, &pair[0], &pair[1], ledger_index, books_seen);
            // IOU↔IOU pairs can autobridge through XRP — preload both bridge books.
            let xrp = json!({"currency": "XRP"});
            if pair[0] != xrp && pair[1] != xrp {
                load_book_pair(state, url, &pair[0], &xrp, ledger_index, books_seen);
                load_book_pair(state, url, &xrp, &pair[1], ledger_index, books_seen);
            }
        }
    }
}

fn load_book_pair(
    state: &mut LedgerState,
    url: &str,
    pays_spec: &Value,
    gets_spec: &Value,
    ledger_index: u32,
    books_seen: &mut HashSet<String>,
) {
    let (pays_spec, gets_spec) = (pays_spec.clone(), gets_spec.clone());
    if pays_spec == gets_spec {
        return;
    }
    let book_id = format!("{pays_spec}|{gets_spec}");
    if !books_seen.insert(book_id) {
        return;
    }
    // AMM pre-state for the pair: the AMM object, its account, and its asset
    // holdings (trust lines) — none of which appear in the meta of a payment
    // that mainnet filled from the pool but native replays as dry.
    if let Some(res) = rpc(url, "ledger_entry", json!({
        "amm": {"asset": pays_spec, "asset2": gets_spec},
        "ledger_index": ledger_index,
    })) {
        if let Some(idx) = res.get("index").and_then(|v| v.as_str()) {
            load_object(state, url, idx, ledger_index);
        }
        if let Some(node) = res.get("node") {
            if let Some(amm_acct) = node.get("Account").and_then(|v| v.as_str()) {
                load_account(state, url, amm_acct, ledger_index);
                if let Some(aid) = decode_address(amm_acct) {
                    for side in [&pays_spec, &gets_spec] {
                        if let (Some(cur), Some(iss)) = (
                            side.get("currency").and_then(|v| v.as_str()),
                            side.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
                        ) {
                            if cur != "XRP" {
                                let key = keylet::ripple_state_key(&aid, &iss, &currency_code(cur));
                                load_object(state, url, &hex::encode_upper(key.0), ledger_index);
                            }
                        }
                    }
                }
            }
        }
    }
    let Some(res) = rpc(url, "book_offers", json!({
        "taker_pays": pays_spec,
        "taker_gets": gets_spec,
        "limit": 50,
        "ledger_index": ledger_index,
    })) else { return };
    let Some(offers) = res.get("offers").and_then(|v| v.as_array()) else { return };
    let mut pages_seen: HashSet<String> = HashSet::new();
    for off in offers.iter().take(50) {
        if let Some(idx) = off.get("index").and_then(|v| v.as_str()) {
            load_object(state, url, idx, ledger_index);
        }
        if let Some(bd) = off.get("BookDirectory").and_then(|v| v.as_str()) {
            load_object(state, url, bd, ledger_index);
            // `book_offers` OMITS fully-unfunded offers, but the page's
            // Indexes still carry them and the walk's stream REAPS them on
            // contact (offer deleted, page freed, owner root modified).
            // #106030404 50E1F824: rGodbj1's zero-USDC offer sits FIRST on
            // the tip's page; mainnet deletes it during tip-finding, and
            // with the object unhydrated our walk skipped it silently
            // (7v11). Load every entry on each touched page — plus the
            // maker funding available() needs to JUDGE it dead.
            if pages_seen.insert(bd.to_string()) {
                if let Some(pres) = rpc(url, "ledger_entry",
                    json!({"index": bd, "ledger_index": ledger_index})) {
                    let entries: Vec<String> = pres
                        .get("node")
                        .and_then(|n| n.get("Indexes"))
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()
                        })
                        .unwrap_or_default();
                    for ent in entries.iter().take(24) {
                        let Some(ores) = rpc(url, "ledger_entry",
                            json!({"index": ent, "ledger_index": ledger_index})) else { continue };
                        let Some(onode) = ores.get("node") else { continue };
                        load_object(state, url, ent, ledger_index);
                        let Some(mk) = onode.get("Account").and_then(|v| v.as_str()) else { continue };
                        load_account(state, url, mk, ledger_index);
                        if let Some(g) = onode.get("TakerGets").and_then(|v| v.as_object()) {
                            if let (Some(mid), Some(gi), Some(gc)) = (
                                decode_address(mk),
                                g.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
                                g.get("currency").and_then(|v| v.as_str()),
                            ) {
                                let key = keylet::ripple_state_key(&mid, &gi, &currency_code(gc));
                                load_object(state, url, &hex::encode_upper(key.0), ledger_index);
                            }
                        }
                        // The auth reap's reads: `require_auth_known` judges a
                        // maker by its TakerPays-side line (the asset it
                        // RECEIVES) plus that leg's issuer root. Nothing else
                        // needs either, so an unhydrated line reads as
                        // tecNO_LINE where mainnet holds an authorized line
                        // (l106588526 FCFDBF76048F: 4 phantom reap writes).
                        if let Some(p) = onode.get("TakerPays").and_then(|v| v.as_object()) {
                            if let Some(pi) = p.get("issuer").and_then(|v| v.as_str()) {
                                load_account(state, url, pi, ledger_index);
                                if let (Some(mid), Some(pid), Some(pc)) = (
                                    decode_address(mk),
                                    decode_issuer(pi),
                                    p.get("currency").and_then(|v| v.as_str()),
                                ) {
                                    let key = keylet::ripple_state_key(&mid, &pid, &currency_code(pc));
                                    load_object(state, url, &hex::encode_upper(key.0), ledger_index);
                                }
                            }
                        }
                            // The reap's third write: the maker's OWNER
                            // DIRECTORY page (delete_maker_offer removes the
                            // entry) — invisible unless hydrated. Root page plus
                            // the OwnerNode-hinted page for multi-page dirs.
                            if let Some(mid) = decode_address(mk) {
                                let droot = keylet::owner_dir_key(&mid);
                                load_object(state, url, &hex::encode_upper(droot.0), ledger_index);
                                if let Some(hint) = onode.get("OwnerNode").and_then(|v| v.as_str())
                                    .and_then(|h| u64::from_str_radix(h, 16).ok())
                                    .filter(|h| *h != 0)
                                {
                                    let dpk = keylet::dir_page_key(&droot, hint);
                                    load_object(state, url, &hex::encode_upper(dpk.0), ledger_index);
                                }
                            }
                    }
                }
            }
        }
        // Maker funding: available() reads the maker's AccountRoot (XRP
        // sales) or gets-side trust line (IOU sales) — neither appears in a
        // walked-past meta.
        let Some(maker) = off.get("Account").and_then(|v| v.as_str()) else { continue };
        load_account(state, url, maker, ledger_index);
        if let Some(g) = off.get("TakerGets").and_then(|v| v.as_object()) {
            if let (Some(mid), Some(gi), Some(gc)) = (
                decode_address(maker),
                g.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
                g.get("currency").and_then(|v| v.as_str()),
            ) {
                let key = keylet::ripple_state_key(&mid, &gi, &currency_code(gc));
                load_object(state, url, &hex::encode_upper(key.0), ledger_index);
            }
        }
        // See the level-scan twin above: the auth reap reads the maker's
        // TakerPays-side line and that issuer's root.
        if let Some(p) = off.get("TakerPays").and_then(|v| v.as_object()) {
            if let Some(pi) = p.get("issuer").and_then(|v| v.as_str()) {
                load_account(state, url, pi, ledger_index);
                if let (Some(mid), Some(pid), Some(pc)) = (
                    decode_address(maker),
                    decode_issuer(pi),
                    p.get("currency").and_then(|v| v.as_str()),
                ) {
                    let key = keylet::ripple_state_key(&mid, &pid, &currency_code(pc));
                    load_object(state, url, &hex::encode_upper(key.0), ledger_index);
                }
            }
        }
    }
    // A level whose EVERY offer is unfunded never appears in `book_offers` at
    // all — no offer names its page, and the stream-reaps rippled performs on
    // it (offer + page deleted, owner root modified) are invisible to a
    // sandbox that never loaded them. #106030404 50E1F824: rGodbj1's
    // zero-funded level sits one rate behind the fully-consumed tip; mainnet
    // trims-and-consumes the tip, keeps stepping (BookStep.cpp:1062 returns
    // fullyConsumed), and reaps it. Enumerate the book's pages PAST the best
    // known one with a seeded `ledger_data` marker (the marker must be an
    // EXISTING key — the tip's own page is) and hydrate what the walk could
    // step onto.
    let mut best_bd: Option<String> = None;
    for off in offers.iter().take(50) {
        if let Some(bd) = off.get("BookDirectory").and_then(|v| v.as_str()) {
            if best_bd.as_deref().map_or(true, |b| bd < b) {
                best_bd = Some(bd.to_string());
            }
        }
    }
    if let Some(bd0) = best_bd {
        let base24 = bd0[..48].to_string();
        // Follow ledger_data markers until the key order leaves the book —
        // a single 24-row call missed #106433073 462DE605: the RLUSD/XRP
        // book is bot-deep and the crossed page sat 50 LEVELS past the
        // parent tip, so the walk saw clob=None and tecKILLED an IoC
        // mainnet fills. Capped at 400 pages; the cap is LOGGED, never
        // silent.
        // Seed at the BOOK BASE, not the best book_offers page: book_offers
        // hides EXPIRED offers exactly like unfunded ones, and when the
        // expired level is the TIP it sorts BEFORE every visible page — a
        // forward walk seeded at best_bd can never reach it. #106586388
        // CE78DA6B: two expired 20-XRP offers at the book tip; mainnet reaps
        // both on encounter, our sandbox never loaded them (5v9 muts, engine
        // innocent). The old "marker must be an EXISTING key" constraint is
        // FALSE on xrpld 3.3.0 — a synthetic base24+zeros marker seeks fine.
        let mut marker = serde_json::Value::String(format!("{base24}0000000000000000"));
        // Ancient-fixture fallback: the base-seeded request is a NEW cache key,
        // and for ledgers older than .39's (rebuilt, shallow) store it can only
        // miss-then-lgrNotFound — while the OLD best_bd-seeded request's dxcache
        // entries still hold months of history. First-call failure ⇒ reseed at
        // bd0 and let the cache serve the walk. (2026-08-27: histsweep went
        // 36/426 divergent on exactly this — phantom DRY/NO_DST from empty
        // books on pre-rebuild fixtures.)
        let mut seeded_fallback = false;
        let mut pages_done = 0usize;
        // Per-book budget for OFFER hydration beyond the first 24 pages: a
        // page object rides the ledger_data batch for free, but each offer
        // costs ledger_entry + maker root + line + dir (~4 RPC). The first
        // deepbook gate ran unbudgeted and crawled (~65s/fixture cold).
        //
        // DX_DEEPBOOK=1 lifts both caps for one-off full-state reproduction
        // of replay-only divergences (#106455229: the dusting path lived
        // past the budget, so the capped probe was clean BY LUCK). Gates
        // never set it — default behavior is identical.
        let deep = std::env::var("DX_DEEPBOOK").is_ok();
        let page_cap: usize = if deep { 100_000 } else { 400 };
        let mut deep_offer_budget: i32 = if deep { i32::MAX } else { 256 };
        'sweep: while pages_done < page_cap {
            let params = json!({
                "ledger_index": ledger_index,
                "marker": marker.clone(),
                "limit": 96,
                "binary": false,
            });
            // The base-seeded first page recovers by reseeding at bd0, so its
            // failure is not counted (`rpc_answer`). The reseeded walk's is (`rpc`).
            let first = !seeded_fallback && pages_done == 0;
            let answer = if first { rpc_answer(url, "ledger_data", params) } else { rpc(url, "ledger_data", params) };
            let Some(res) = answer else {
                if first {
                    seeded_fallback = true;
                    marker = serde_json::Value::String(bd0.clone());
                    continue;
                }
                break;
            };
            let batch = res.get("state").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            if batch.is_empty() {
                if !seeded_fallback && pages_done == 0 {
                    seeded_fallback = true;
                    marker = serde_json::Value::String(bd0.clone());
                    continue;
                }
                break;
            }
            for e in &batch {
                let Some(idx) = e.get("index").and_then(|v| v.as_str()) else { continue };
                if !idx.starts_with(&base24) {
                    break 'sweep; // key order: past the book's range
                }
                pages_done += 1;
                if pages_done >= page_cap {
                    eprintln!("HYDRATE-CAP book {base24} truncated at {page_cap} pages");
                }
                if e.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("DirectoryNode") {
                    continue;
                }
                let Ok(kb) = hex::decode(idx) else { continue };
                let Ok(karr) = <[u8; 32]>::try_from(kb.as_slice()) else { continue };
                let mut node = e.clone();
                hexify_addresses(&mut node);
                if std::env::var("DX_RM").is_ok() {
                    eprintln!("DX_BOOKWALK page {} entries={}", &idx[48..], e.get("Indexes").and_then(|v| v.as_array()).map_or(0, |a| a.len()));
                }
                let _ = state.state_map.insert(Hash256(karr), serde_json::to_vec(&node).unwrap_or_default());
                let entries: Vec<String> = e
                    .get("Indexes")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                for ent in entries.iter().take(24) {
                    if pages_done > 24 {
                        if deep_offer_budget <= 0 {
                            if deep_offer_budget == 0 {
                                eprintln!("HYDRATE-CAP book {base24} deep-offer budget spent");
                                deep_offer_budget = -1;
                            }
                            continue;
                        }
                        deep_offer_budget -= 1;
                    }
                    let ores_opt = rpc(url, "ledger_entry",
                        json!({"index": ent, "ledger_index": ledger_index}));
                    if std::env::var("DX_RM").is_ok() {
                        eprintln!("DX_BOOKWALK offer {} fetched={} node={}",
                            &ent[..16],
                            ores_opt.is_some(),
                            ores_opt.as_ref().and_then(|o| o.get("node")).is_some());
                    }
                    let Some(ores) = ores_opt else { continue };
                    let Some(onode) = ores.get("node") else { continue };
                    // Insert directly — load_object would re-fetch the same
                    // entry a second time.
                    if let Ok(okb) = hex::decode(ent) {
                        if let Ok(okarr) = <[u8; 32]>::try_from(okb.as_slice()) {
                            let mut on = onode.clone();
                            hexify_addresses(&mut on);
                            let _ = state.state_map.insert(
                                Hash256(okarr),
                                serde_json::to_vec(&on).unwrap_or_default(),
                            );
                        }
                    }
                    let Some(mk) = onode.get("Account").and_then(|v| v.as_str()) else { continue };
                    load_account(state, url, mk, ledger_index);
                    if let Some(g) = onode.get("TakerGets").and_then(|v| v.as_object()) {
                        if let (Some(mid), Some(gi), Some(gc)) = (
                            decode_address(mk),
                            g.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
                            g.get("currency").and_then(|v| v.as_str()),
                        ) {
                            let key = keylet::ripple_state_key(&mid, &gi, &currency_code(gc));
                            load_object(state, url, &hex::encode_upper(key.0), ledger_index);
                        }
                    }
                    // See the level-scan twin above: the auth reap reads the
                    // maker's TakerPays-side line and that issuer's root.
                    if let Some(p) = onode.get("TakerPays").and_then(|v| v.as_object()) {
                        if let Some(pi) = p.get("issuer").and_then(|v| v.as_str()) {
                            load_account(state, url, pi, ledger_index);
                            if let (Some(mid), Some(pid), Some(pc)) = (
                                decode_address(mk),
                                decode_issuer(pi),
                                p.get("currency").and_then(|v| v.as_str()),
                            ) {
                                let key = keylet::ripple_state_key(&mid, &pid, &currency_code(pc));
                                load_object(state, url, &hex::encode_upper(key.0), ledger_index);
                            }
                        }
                    }
                        // The reap's third write: the maker's OWNER
                        // DIRECTORY page (delete_maker_offer removes the
                        // entry) — invisible unless hydrated. Root page plus
                        // the OwnerNode-hinted page for multi-page dirs.
                        if let Some(mid) = decode_address(mk) {
                            let droot = keylet::owner_dir_key(&mid);
                            load_object(state, url, &hex::encode_upper(droot.0), ledger_index);
                            if let Some(hint) = onode.get("OwnerNode").and_then(|v| v.as_str())
                                .and_then(|h| u64::from_str_radix(h, 16).ok())
                                .filter(|h| *h != 0)
                            {
                                let dpk = keylet::dir_page_key(&droot, hint);
                                load_object(state, url, &hex::encode_upper(dpk.0), ledger_index);
                            }
                        }
                }
            }
            match res.get("marker") {
                Some(m) => marker = m.clone(),
                None => break,
            }
        }
    }
}

/// OfferCancel pre-state: the canceled offer object, its BookDirectory page
/// (the quality level it rests on) and the owner-dir hint page. NOTHING else
/// hydrates a book an OfferCancel touches — payments and OfferCreates load
/// books by SPEC, and a cancel names only (account, seq). #106030993
/// D63363BB: the pre-existing page CE26A7EB…EFF7 held the canceled offer;
/// unhydrated, a same-rate placement earlier in the ledger re-created the
/// page WITHOUT the old entry, the cancel's removal no-opped, and mainnet's
/// page deletion went missing (5v6).
fn load_offer_cancel_prestate(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    if txj["TransactionType"].as_str() != Some("OfferCancel") {
        return;
    }
    let (Some(acct), Some(seq)) = (
        txj["Account"].as_str().and_then(decode_address),
        txj["OfferSequence"].as_u64(),
    ) else {
        return;
    };
    let okey = keylet::offer_key(&acct, seq as u32);
    let khex = hex::encode_upper(okey.0);
    load_object(state, url, &khex, ledger_index);
    let Some(res) = rpc(url, "ledger_entry",
        json!({"index": &khex, "ledger_index": ledger_index})) else { return };
    let Some(node) = res.get("node") else { return };
    if let Some(bd) = node.get("BookDirectory").and_then(|v| v.as_str()) {
        load_object(state, url, bd, ledger_index);
    }
    let droot = keylet::owner_dir_key(&acct);
    load_object(state, url, &hex::encode_upper(droot.0), ledger_index);
    if let Some(hint) = node.get("OwnerNode").and_then(|v| v.as_str())
        .and_then(|h| u64::from_str_radix(h, 16).ok())
        .filter(|h| *h != 0)
    {
        let pk = keylet::dir_page_key(&droot, hint);
        load_object(state, url, &hex::encode_upper(pk.0), ledger_index);
    }
}

/// MPT pre-state: an MPT amount names an issuance, and the engine reads the
/// MPTokenIssuance object plus each endpoint's MPToken — none of which a
/// fee-only tec meta ever carries (3EC225FD's tecINSUFFICIENT_FUNDS needs
/// the holder's zero-balance MPToken to exist to be REACHED). Loads for
/// Payment (Amount) and Clawback (Amount + Holder).
fn load_mpt_prestate(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    let mpt_id = |v: &Value| -> Option<[u8; 24]> {
        let bytes = hex::decode(v.get("mpt_issuance_id")?.as_str()?).ok()?;
        bytes.as_slice().try_into().ok()
    };
    // Amount-embedded id (Payment/Clawback) or the lifecycle txs' top-level
    // MPTokenIssuanceID (Destroy/Set/Authorize).
    let top_id = || -> Option<[u8; 24]> {
        let bytes = hex::decode(txj.get("MPTokenIssuanceID")?.as_str()?).ok()?;
        bytes.as_slice().try_into().ok()
    };
    let Some(id) = txj.get("Amount").and_then(|a| mpt_id(a)).or_else(top_id) else { return };
    let ikey = keylet::mpt_issuance_key(&id);
    load_object(state, url, &hex::encode_upper(ikey.0), ledger_index);
    let mut parties: Vec<[u8; 20]> = Vec::new();
    if let Some(a) = txj["Account"].as_str().and_then(decode_address) {
        parties.push(a);
    }
    for f in ["Destination", "Holder"] {
        if let Some(a) = txj[f].as_str().and_then(decode_address) {
            parties.push(a);
        }
    }
    for p in parties {
        let tkey = keylet::mptoken_key(&ikey, &p);
        load_object(state, url, &hex::encode_upper(tkey.0), ledger_index);
        load_object(
            state,
            url,
            &hex::encode_upper(keylet::account_root_key(&p).0),
            ledger_index,
        );
    }
}

/// Escrow pre-state for Finish/Cancel: the escrow object itself, keyed by
/// (Owner, OfferSequence) — a fee-only tec (too early, wrong canceller)
/// never carries it in the meta, and without it the engine answers
/// tecNO_TARGET for whatever the network decided (devnet 5423390
/// 4EC1AB97AE48, tecNO_PERMISSION) — and, for an MPT escrow, the issuance
/// and the owner's, destination's and finisher's MPTokens that the unlock
/// helpers read (finding 332/338).
/// DIDSet / DIDDelete: the account's DID object. A DIDSet that re-writes the
/// same Data/URI is a no-op on the object, so the meta never names it and
/// the meta-driven hydration leaves it out — the engine then CREATES it
/// (OwnerCount +1, a directory insert). Testnet campaign 6, #20909840
/// B55AAC2B: the account root came out with OwnerCount 2 for mainnet's 1.
fn load_did_prestate(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    let tt = txj.get("TransactionType").and_then(|v| v.as_str()).unwrap_or("");
    if tt != "DIDSet" && tt != "DIDDelete" {
        return;
    }
    let Some(acct) = txj.get("Account").and_then(|v| v.as_str()).and_then(decode_address) else { return };
    let k = xrpl_ledger::ledger::keylet::did_key(&acct);
    load_object(state, url, &hex::encode_upper(k.0), ledger_index);
}

/// CheckCash: the Check's creator root and the creator's and casher's lines
/// with the SendMax issuer, plus that issuer's root — CheckCash::preclaim
/// judges the creator's funds (ZeroIfFrozen) and then the casher's line
/// (RequireAuth, isFrozen) before anything is written, and a tec names none
/// of them. Devnet #5488076 2D0C412F (finding 348): unhydrated, the creator's
/// funds read as zero and we answered tecPATH_PARTIAL for tecFROZEN.
fn load_check_cash_prestate(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    if txj["TransactionType"].as_str() != Some("CheckCash") {
        return;
    }
    let Some(cid) = txj["CheckID"].as_str() else { return };
    load_object(state, url, cid, ledger_index);
    let Ok(raw) = hex::decode(cid) else { return };
    let Ok(k32) = <[u8; 32]>::try_from(raw.as_slice()) else { return };
    let Some(chk) = state.state_map.lookup(&Hash256(k32)).and_then(|b| serde_json::from_slice::<Value>(b).ok()) else {
        return;
    };
    let addr20 = |s: &str| -> Option<[u8; 20]> {
        if s.len() == 40 {
            hex::decode(s).ok().and_then(|b| b.try_into().ok())
        } else {
            decode_address(s)
        }
    };
    let Some(creator) = chk.get("Account").and_then(|v| v.as_str()).and_then(addr20) else { return };
    load_object(state, url, &hex::encode_upper(keylet::account_root_key(&creator).0), ledger_index);
    let Some(casher) = txj["Account"].as_str().and_then(decode_address) else { return };
    if let Some(sm) = chk.get("SendMax").filter(|a| a.is_object() && a.get("mpt_issuance_id").is_none()) {
        if let (Some(cur), Some(iss)) = (
            sm.get("currency").and_then(|v| v.as_str()).map(currency_code),
            sm.get("issuer").and_then(|v| v.as_str()).and_then(addr20),
        ) {
            for who in [creator, casher] {
                if who != iss {
                    load_object(state, url, &hex::encode_upper(keylet::ripple_state_key(&who, &iss, &cur).0), ledger_index);
                }
            }
            load_object(state, url, &hex::encode_upper(keylet::account_root_key(&iss).0), ledger_index);
        }
    }
}

/// Clawback: the holder's line with the issuer is the whole read-set of
/// Clawback::preclaim (tecNO_LINE / the balance sign / tecINSUFFICIENT_FUNDS),
/// and a fee-only tec never names it. Testnet campaign 9 #20936576 1C62D9CA:
/// a zero line read unhydrated as tecNO_LINE for the network's
/// tecINSUFFICIENT_FUNDS.
fn load_clawback_prestate(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    if txj["TransactionType"].as_str() != Some("Clawback") {
        return;
    }
    let Some(issuer) = txj["Account"].as_str().and_then(decode_address) else { return };
    let a = &txj["Amount"];
    if let (Some(cur), Some(holder)) = (
        a.get("currency").and_then(|v| v.as_str()).filter(|c| *c != "XRP").map(currency_code),
        a.get("issuer").and_then(|v| v.as_str()).and_then(decode_address),
    ) {
        load_object(state, url, &hex::encode_upper(keylet::account_root_key(&holder).0), ledger_index);
        load_object(state, url, &hex::encode_upper(keylet::ripple_state_key(&holder, &issuer, &cur).0), ledger_index);
    }
}

fn load_escrow_prestate(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    if !matches!(txj["TransactionType"].as_str(), Some("EscrowFinish") | Some("EscrowCancel")) {
        return;
    }
    let (Some(owner), Some(seq)) = (txj["Owner"].as_str().and_then(decode_address), txj["OfferSequence"].as_u64()) else {
        return;
    };
    let ekey = keylet::escrow_key(&owner, seq as u32);
    load_object(state, url, &hex::encode_upper(ekey.0), ledger_index);
    let Some(esc) = state.state_map.lookup(&ekey).and_then(|b| serde_json::from_slice::<Value>(b).ok()) else {
        return;
    };
    let addr20 = |s: &str| -> Option<[u8; 20]> {
        if s.len() == 40 {
            hex::decode(s).ok().and_then(|b| b.try_into().ok())
        } else {
            decode_address(s)
        }
    };
    // The destination's root (tecNO_DST), and for an IOU escrow the
    // destination's trust line with the issuer (tecNO_LINE / the
    // tecLIMIT_EXCEEDED test) and the issuer's root (transfer rate, freeze):
    // #107103593 350D8E96B831 (a ticketed finish into a line at its limit)
    // read tecNO_LINE unhydrated for mainnet's tecLIMIT_EXCEEDED.
    if let Some(d) = esc.get("Destination").and_then(|v| v.as_str()).and_then(addr20) {
        load_object(state, url, &hex::encode_upper(keylet::account_root_key(&d).0), ledger_index);
        if let Some(amt) = esc.get("Amount").filter(|a| a.is_object() && a.get("mpt_issuance_id").is_none()) {
            if let (Some(cur), Some(iss)) = (
                amt.get("currency").and_then(|v| v.as_str()).map(currency_code),
                amt.get("issuer").and_then(|v| v.as_str()).and_then(addr20),
            ) {
                load_object(state, url, &hex::encode_upper(keylet::ripple_state_key(&d, &iss, &cur).0), ledger_index);
                load_object(state, url, &hex::encode_upper(keylet::ripple_state_key(&owner, &iss, &cur).0), ledger_index);
                load_object(state, url, &hex::encode_upper(keylet::account_root_key(&iss).0), ledger_index);
            }
        }
    }
    let Some(id) = esc
        .get("Amount")
        .and_then(|a| a.get("mpt_issuance_id"))
        .and_then(|v| v.as_str())
        .and_then(|h| hex::decode(h).ok())
        .and_then(|b| <[u8; 24]>::try_from(b.as_slice()).ok())
    else {
        return;
    };
    let ikey = keylet::mpt_issuance_key(&id);
    load_object(state, url, &hex::encode_upper(ikey.0), ledger_index);
    let mut parties = vec![owner];
    if let Some(d) = esc.get("Destination").and_then(|v| v.as_str()).and_then(addr20) {
        parties.push(d);
    }
    if let Some(a) = txj["Account"].as_str().and_then(decode_address) {
        parties.push(a);
    }
    for p in parties {
        load_object(state, url, &hex::encode_upper(keylet::mptoken_key(&ikey, &p).0), ledger_index);
        load_object(state, url, &hex::encode_upper(keylet::account_root_key(&p).0), ledger_index);
    }
}

/// PayChannel pre-state: hydration is meta-driven, and a Fund/Claim's meta
/// never touches the channel DESTINATION's AccountRoot — but the engine's
/// dst-exists check (tecNO_DST) reads it. Gate 'paychan' caught the miss:
/// B169CB4A (105949459) funded a channel whose dst root was simply unloaded,
/// so we refused with tecNO_DST where mainnet funded. Load the channel, both
/// parties' roots, both owner-dir roots, and the OwnerNode/DestinationNode
/// hint pages (the close path unlinks through them).
fn load_paychan_prestate(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    let tt = txj["TransactionType"].as_str();
    if !matches!(tt, Some("PaymentChannelClaim") | Some("PaymentChannelFund")) {
        return;
    }
    let Some(chan) = txj["Channel"].as_str() else { return };
    load_object(state, url, chan, ledger_index);
    let Some(res) = rpc(url, "ledger_entry",
        json!({"index": chan, "ledger_index": ledger_index})) else { return };
    let Some(node) = res.get("node") else { return };
    for (acct_field, hint_field) in [("Account", "OwnerNode"), ("Destination", "DestinationNode")] {
        let Some(acct) = node.get(acct_field).and_then(|v| v.as_str()).and_then(decode_address)
        else {
            continue;
        };
        let akey = keylet::account_root_key(&acct);
        load_object(state, url, &hex::encode_upper(akey.0), ledger_index);
        let droot = keylet::owner_dir_key(&acct);
        load_object(state, url, &hex::encode_upper(droot.0), ledger_index);
        if let Some(hint) = node.get(hint_field).and_then(|v| v.as_str())
            .and_then(|h| u64::from_str_radix(h, 16).ok())
            .filter(|h| *h != 0)
        {
            let pk = keylet::dir_page_key(&droot, hint);
            load_object(state, url, &hex::encode_upper(pk.0), ledger_index);
        }
    }
}

/// AMM Deposit/Withdraw/Vote/Delete pre-state (AMMDelete: finding 347's
/// tecAMM_NOT_EMPTY reads the pool object; a fee-only tec never names it): the pool account's owner-directory
/// ROOT (the dir walk starts there; meta only carries the touched page) plus
/// the depositor's dir root and both parties' account roots. For AMMVote the
/// load matters even though a vote moves nothing: the not-an-LP refusal
/// (tecAMM_INVALID_TOKENS) reads the pool object and the voter's LPToken
/// line, and a fee-only tec touches neither, so no other loader fetches them.
fn load_amm_prestate(state: &mut LedgerState, url: &str, txj: &Value, ledger_index: u32) {
    let tt = txj["TransactionType"].as_str();
    if !matches!(
        tt,
        Some("AMMDeposit")
            | Some("AMMWithdraw")
            | Some("AMMCreate")
            | Some("AMMVote")
            | Some("AMMDelete")
            | Some("AMMClawback")
            | Some("AMMBid") // its block below (the LP line, every AuthAccounts root) never ran without this
    ) {
        return;
    }
    // Finding 352: AMMClawback pays the HOLDER from the pool and claws it
    // straight back, so the holder's Asset/Asset2 lines end unchanged and the
    // meta never names them — load the holder's root and those lines.
    if tt == Some("AMMClawback") {
        if let Some(holder) = txj["Holder"].as_str().and_then(decode_address) {
            load_object(state, url, &hex::encode_upper(keylet::account_root_key(&holder).0), ledger_index);
            for f in ["Asset", "Asset2"] {
                let a = &txj[f];
                if let (Some(cur), Some(iss)) = (
                    a.get("currency").and_then(|v| v.as_str()).filter(|c| *c != "XRP").map(currency_code),
                    a.get("issuer").and_then(|v| v.as_str()).and_then(decode_address),
                ) {
                    if iss != holder {
                        load_object(state, url, &hex::encode_upper(keylet::ripple_state_key(&holder, &iss, &cur).0), ledger_index);
                    }
                }
            }
        }
    }
    if let Some(acct) = txj["Account"].as_str().and_then(decode_address) {
        let droot = keylet::owner_dir_key(&acct);
        let k = hex::encode_upper(droot.0);
        load_object(state, url, &k, ledger_index);
        // A withdraw that pays an asset the LP holds no line for CREATES the
        // line, and dirAdd appends its entry to the directory's TAIL page
        // (the root's IndexPrevious). With only the root hydrated we re-
        // created the root instead: #106131297 4FD1D57A modified rJf7VZxB's
        // tail page 733BF5D7 on mainnet while we invented a fresh root
        // (9v9, one swap).
        if let Some(res) = rpc(url, "ledger_entry",
            json!({"index": &k, "ledger_index": ledger_index})) {
            if let Some(prev) = res.get("node").and_then(|n| n.get("IndexPrevious"))
                .and_then(|v| v.as_str())
                .and_then(|h| u64::from_str_radix(h, 16).ok())
                .filter(|p| *p != 0)
            {
                let pk = keylet::dir_page_key(&droot, prev);
                load_object(state, url, &hex::encode_upper(pk.0), ledger_index);
            }
        }
    }
    // AMMBid: the bidder's LP-token line (ammLPHolds — a bidder with none is
    // tecAMM_INVALID_TOKENS) and every AuthAccounts root; a fee-only tec
    // names neither. Devnet campaign 7: four bids read tesSUCCESS unhydrated
    // for the network's tecAMM_INVALID_TOKENS / tecAMM_FAILED.
    if tt == Some("AMMBid") {
        let asset_of = |v: Option<&Value>| -> Value {
            match v {
                Some(v) if v.get("issuer").is_some() => json!({"currency": v["currency"], "issuer": v["issuer"]}),
                _ => json!({"currency": "XRP"}),
            }
        };
        if let Some(res) = rpc(url, "ledger_entry", json!({"amm": {"asset": asset_of(txj.get("Asset")), "asset2": asset_of(txj.get("Asset2"))}, "ledger_index": ledger_index})) {
            if let Some(node) = res.get("node") {
                if let Some(k) = res.get("index").and_then(|v| v.as_str()) {
                    load_object(state, url, k, ledger_index);
                }
                let pool = node.get("Account").and_then(|v| v.as_str()).and_then(decode_address);
                let cur = node.get("LPTokenBalance").and_then(|v| v.get("currency")).and_then(|v| v.as_str())
                    .and_then(|h| hex::decode(h).ok()).and_then(|b| <[u8; 20]>::try_from(b.as_slice()).ok());
                if let (Some(pool), Some(cur), Some(bidder)) = (pool, cur, txj["Account"].as_str().and_then(decode_address)) {
                    load_object(state, url, &hex::encode_upper(keylet::ripple_state_key(&bidder, &pool, &cur).0), ledger_index);
                }
            }
        }
        for a in txj.get("AuthAccounts").and_then(|v| v.as_array()).into_iter().flatten() {
            if let Some(acct) = a.get("AuthAccount").and_then(|v| v.get("Account")).and_then(|v| v.as_str()).and_then(decode_address) {
                load_object(state, url, &hex::encode_upper(keylet::account_root_key(&acct).0), ledger_index);
            }
        }
    }
    if tt == Some("AMMCreate") {
        // No pool exists yet — the creator's and asset issuers' dir roots are
        // the walk anchors for the new trust lines.
        for f in ["Amount", "Amount2"] {
            if let Some(iss) = txj.get(f)
                .and_then(|v| v.get("issuer"))
                .and_then(|v| v.as_str())
                .and_then(decode_issuer)
            {
                let k = hex::encode_upper(keylet::owner_dir_key(&iss).0);
                load_object(state, url, &k, ledger_index);
            }
        }
        // "No pool exists yet" is exactly what preclaim must be able to
        // DISPROVE: a pair that already has a pool refuses with
        // tecDUPLICATE (#106118993 D98E76D5), and a fee-only meta never
        // names the standing pool. Ask for it; absence is the normal case.
        let asset_of = |v: &Value| -> Value {
            if v.is_string() {
                json!({"currency": "XRP"})
            } else {
                json!({"currency": v.get("currency").cloned().unwrap_or(Value::Null),
                       "issuer": v.get("issuer").cloned().unwrap_or(Value::Null)})
            }
        };
        if let (Some(a1), Some(a2)) = (txj.get("Amount"), txj.get("Amount2")) {
            if let Some(res) = rpc(url, "ledger_entry", json!({
                "amm": {"asset": asset_of(a1), "asset2": asset_of(a2)},
                "ledger_index": ledger_index,
            })) {
                if let Some(idx) = res["node"]["index"].as_str() {
                    let idx = idx.to_string();
                    load_object(state, url, &idx, ledger_index);
                }
            }
        }
        // The creator's own trust line for each IOU side: the funds check
        // reads it, and a fee-only refusal touches nothing (#106071927
        // 3CCED155 — same lesson as the escrow and deposit lines).
        if let Some(who) = txj["Account"].as_str().and_then(decode_address) {
            for f in ["Amount", "Amount2"] {
                let Some(a) = txj.get(f) else { continue };
                let (Some(cur), Some(iss)) = (
                    a.get("currency").and_then(|v| v.as_str()),
                    a.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
                ) else { continue };
                if cur == "XRP" {
                    continue;
                }
                let k = hex::encode_upper(
                    keylet::ripple_state_key(&who, &iss, &currency_code(cur)).0,
                );
                load_object(state, url, &k, ledger_index);
            }
        }
        return;
    }
    let (Some(a1), Some(a2)) = (txj.get("Asset"), txj.get("Asset2")) else { return };
    // A payout that CREATES a trust line dirAdds into BOTH parties'
    // directories — and the counterparty of an asset line is the asset's
    // ISSUER, whose directory can run to hundreds of pages. #106131297
    // 4FD1D57A: the LP held no OAR line; mainnet appends the new line to
    // OAR-issuer rJf7VZxB's TAIL page 733BF5D7 — we, with the issuer's dir
    // unhydrated, invented a fresh root. Load each issuer's root + tail.
    for a in [a1, a2] {
        let Some(iss) = a.get("issuer").and_then(|v| v.as_str()).and_then(decode_address) else {
            continue;
        };
        let droot = keylet::owner_dir_key(&iss);
        let k = hex::encode_upper(droot.0);
        load_object(state, url, &k, ledger_index);
        if let Some(dres) = rpc(url, "ledger_entry",
            json!({"index": &k, "ledger_index": ledger_index})) {
            if let Some(prev) = dres.get("node").and_then(|n| n.get("IndexPrevious"))
                .and_then(|v| v.as_str())
                .and_then(|h| u64::from_str_radix(h, 16).ok())
                .filter(|p| *p != 0)
            {
                let pk = keylet::dir_page_key(&droot, prev);
                load_object(state, url, &hex::encode_upper(pk.0), ledger_index);
            }
        }
    }
    let Some(res) = rpc(url, "ledger_entry", json!({
        "amm": {"asset": a1, "asset2": a2},
        "ledger_index": ledger_index,
    })) else { return };
    let Some(amm_acct) = res["node"]["Account"].as_str() else { return };
    load_account(state, url, amm_acct, ledger_index);
    if let Some(aid) = decode_address(amm_acct) {
        let adroot = keylet::owner_dir_key(&aid);
        let k = hex::encode_upper(adroot.0);
        load_object(state, url, &k, ledger_index);
        // …the WHOLE pool directory and every trust line the pool holds.
        // fixAMMv1_1's verifyAndAdjustLPTokenBalance asks isOnlyLiquidityProvider,
        // which walks the pool's owner directory and reads each entry's
        // RippleState to find another LP's LPToken line; an entry whose
        // object is unhydrated is skipped as "not an LP". With only the root
        // and tail pages (and no lines) hydrated, every withdrawer looked
        // like the SOLE LP, the line-vs-LPTokenBalance snap fired, and the
        // native leg answered tecAMM_INVALID_TOKENS where mainnet succeeded:
        // #106816232 D45A17916FD1, #106822082 B857D3D4FF66, #106826178
        // 88A39967A3E4 (2 of 36 LP lines, 7 of 40 pages hydrated) — all
        // green under probe_bundle, never receipted by the live shadow.
        load_owner_dir_chain(state, url, &aid, ledger_index);
        load_account_states(state, url, amm_acct, ledger_index);
        // …and the pool dir's TAIL page: a withdraw that CREATES a trust
        // line dirAdds into the LAST page of BOTH owners' directories, and
        // an AMM's directory runs to hundreds of pages. #106131297
        // 4FD1D57A: mainnet appends to the pool's tail 733BF5D7; with only
        // the root absent-or-bare we re-created the root instead.
        if let Some(dres) = rpc(url, "ledger_entry",
            json!({"index": &k, "ledger_index": ledger_index})) {
            if let Some(prev) = dres.get("node").and_then(|n| n.get("IndexPrevious"))
                .and_then(|v| v.as_str())
                .and_then(|h| u64::from_str_radix(h, 16).ok())
                .filter(|p| *p != 0)
            {
                let pk = keylet::dir_page_key(&adroot, prev);
                load_object(state, url, &hex::encode_upper(pk.0), ledger_index);
            }
        }
    }
    // The AMM ledger object itself — needed so preclaim can read the pool and
    // run the reserve/funds check (else a Deposit/Withdraw whose pool no other
    // tx in the ledger touched falls through to a phantom tecNO_ENTRY, #105783986).
    if let Some(idx) = res["node"]["index"].as_str() {
        load_object(state, url, idx, ledger_index);
    }
    // The POOL's own trust line for each non-XRP asset. `load_account` above
    // gives the AMM's AccountRoot — its XRP side only — so an IOU pool balance
    // read as ZERO, and `checkAmount` then rejects any withdrawal of it with
    // tecAMM_BALANCE before the LP checks are ever reached. A fee-only `tec`
    // touches neither line, so the modified/deleted loader never fetches them.
    // #106308202 4D96E855 is that: mainnet tecAMM_INVALID_TOKENS, ours
    // tecAMM_BALANCE — the right family of refusal for entirely the wrong
    // reason.
    if let Some(amm_id) = decode_address(amm_acct) {
        for f in ["Asset", "Asset2"] {
            let Some(a) = txj.get(f) else { continue };
            let (Some(cur), Some(iss)) = (
                a.get("currency").and_then(|v| v.as_str()),
                a.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
            ) else { continue };
            if cur == "XRP" {
                continue;
            }
            let k = hex::encode_upper(
                keylet::ripple_state_key(&amm_id, &iss, &currency_code(cur)).0,
            );
            load_object(state, url, &k, ledger_index);
        }
    }
    // The DEPOSITOR's own trust line for each non-XRP deposited amount. The
    // engine's funds test (rippled's `balance`/`checkBalance` lambda) reads
    // it, and a line the sandbox lacks reads as HOLDING NOTHING — so a funded
    // depositor gets condemned with tecUNFUNDED_AMM before the verdict
    // mainnet actually reached. #105869720 878CD973 (tecAMM_FAILED) and
    // #105893158 85C32164 (tecINSUF_RESERVE_LINE) both regressed exactly that
    // way when the check landed without this loader: their old code paths
    // returned before ever touching the line, so nothing else fetches it.
    // Same lesson as the pool lines above: widen what the engine reads,
    // widen what the probe hydrates — in ONE change.
    if let Some(dep) = txj["Account"].as_str().and_then(decode_address) {
        for f in ["Amount", "Amount2"] {
            let Some(a) = txj.get(f) else { continue };
            let (Some(cur), Some(iss)) = (
                a.get("currency").and_then(|v| v.as_str()),
                a.get("issuer").and_then(|v| v.as_str()).and_then(decode_issuer),
            ) else { continue };
            if cur == "XRP" {
                continue;
            }
            let k = hex::encode_upper(
                keylet::ripple_state_key(&dep, &iss, &currency_code(cur)).0,
            );
            load_object(state, url, &k, ledger_index);
        }
    }
    // The depositor's LPToken trust line, so the reserve check knows whether
    // this is a first-time deposit (ownerCountAdj = 1) or a repeat LP (0).
    if let (Some(dep), Some(amm_id), Some(lp_cur)) = (
        txj["Account"].as_str().and_then(decode_address),
        decode_address(amm_acct),
        res["node"]["LPTokenBalance"]["currency"].as_str(),
    ) {
        if let Ok(cb) = hex::decode(lp_cur) {
            if let Ok(cur) = <[u8; 20]>::try_from(cb.as_slice()) {
                let lk = hex::encode_upper(keylet::ripple_state_key(&dep, &amm_id, &cur).0);
                load_object(state, url, &lk, ledger_index);
            }
        }
    }
}

/// Recursively collect every `"issuer": "r…"` value in a transaction.
fn collect_issuers(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            if let Some(i) = m.get("issuer").and_then(|x| x.as_str()) {
                if i.starts_with('r') {
                    out.push(i.to_string());
                }
            }
            m.values().for_each(|x| collect_issuers(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| collect_issuers(x, out)),
        _ => {}
    }
}

fn build_txfields(txjson: &Value) -> Option<TxFields> {
    // Pseudo-transactions carry Account: "" and Fee: "0" — the zero account.
    let account = match txjson["Account"].as_str()? {
        "" => [0u8; 20],
        a => decode_address(a)?,
    };
    let tx_type = txjson["TransactionType"].as_str()?.to_string();
    let fee = txjson["Fee"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
    let sequence = txjson["Sequence"].as_u64().unwrap_or(0) as u32;
    let ticket_seq = txjson.get("TicketSequence").and_then(|v| v.as_u64()).map(|v| v as u32);
    let last_ledger_seq = txjson.get("LastLedgerSequence").and_then(|v| v.as_u64()).map(|v| v as u32);
    let mut fields = txjson.clone();
    for k in ACCOUNT_FIELDS {
        if let Some(a) = fields.get(*k).and_then(|v| v.as_str()) {
            if a.starts_with('r') {
                if let Some(id) = decode_address(a) {
                    fields[*k] = json!(hex::encode(id));
                }
            }
        }
    }
    Some(TxFields { account, tx_type, fee, sequence, ticket_seq, last_ledger_seq, fields, inner_batch: false })
}

/// Native per-tx apply, mirroring `apply.rs::apply_transaction_set`'s per-tx
/// branching exactly, but RETURNING (ter_string, mods) instead of committing —
/// so the harness can build the per-tx mutation set. Caller threads the mods
/// forward via `apply_modifications`.
fn native_apply_one(state: &LedgerState, tx: &TxFields) -> (String, HashMap<Hash256, SandboxEntry>) {
    // The engine's per-transaction thread-locals (finding 336's SELL_IN_FOLD,
    // finding 339's TURN_REJECTED, …) must not leak from one tx into the
    // next: the node resets them in native_apply.rs; the probe applies
    // through its own copy and did not (1AD9E8033191 in #107093372 read a
    // flag C932E2C004EA's tail turn left behind).
    xrpl_ledger::tx::reset_thread_state();
    // As native_apply.rs: Number's mantissa scale from the ledger's amendments.
    let _number_scale = xrpl_ledger::ledger::amendments::number_scale_guard(&Sandbox::new(state));
    let transactor = match get_transactor(&tx.tx_type) {
        Some(t) => t,
        None => {
            let mut sb = Sandbox::new(state);
            let r = apply_common(tx, &mut sb);
            if r.is_success() {
                return (TxResult::Unsupported.code_str().to_string(), sb.into_modifications());
            }
            return (r.code_str().to_string(), HashMap::new());
        }
    };
    // Pseudo-transactions (UNLModify/SetFee/EnableAmendment): consensus
    // injects them with no Account, no Fee, no Sequence — rippled's Change
    // transactor overrides the fee/sequence machinery away, so skip
    // preclaim/apply_common entirely (there is no account to charge).
    if xrpl_ledger::tx::dispatch::is_pseudo(&tx.tx_type) {
        let pf = transactor.preflight_in(tx, &Sandbox::new(state));
        if !pf.is_success() {
            return (pf.code_str().to_string(), HashMap::new());
        }
        let mut sb = Sandbox::new(state);
        let applied = transactor.do_apply(tx, &mut sb);
        if applied.is_success() {
            return (TxResult::Success.code_str().to_string(), sb.into_modifications());
        }
        return (applied.code_str().to_string(), HashMap::new());
    }
    // Phase 1: preflight (the ledger's rules only)
    // fixCleanup3_5_0's common preflight1 checks join the type's own here (ledger::preflight).
    let preflight = xrpl_ledger::ledger::preflight::run_preflight(&*transactor, tx, &Sandbox::new(state));
    if !preflight.is_success() {
        if preflight.is_claimed() {
            let mut sb = Sandbox::new(state);
            let common = apply_common(tx, &mut sb);
            if common.is_success() {
                return (preflight.code_str().to_string(), sb.into_modifications());
            }
            return (common.code_str().to_string(), HashMap::new());
        }
        return (preflight.code_str().to_string(), HashMap::new());
    }
    // Phase 2+3+4: preclaim → common → do_apply. rippled's checkFee runs ahead of the
    // transactor's own preclaim (invokePreclaim, applySteps.cpp:204), as in native_apply.rs.
    let mut sb = Sandbox::new(state);
    // checkPermission comes before checkFee (applySteps.cpp:188-204), as in native_apply.rs. On a
    // partial state, only a loaded Delegate object can refuse.
    let perm = xrpl_ledger::tx::delegate::check_delegate_permission(tx, &sb);
    if !perm.is_success() && (state.complete || xrpl_node::native_apply::delegate_loaded(tx, &sb)) {
        return (perm.code_str().to_string(), HashMap::new());
    }
    let fee = xrpl_ledger::ledger::transactor::check_fee(tx, &sb);
    let preclaim = if fee.is_success() { transactor.preclaim(tx, &sb) } else { fee };
    if !preclaim.is_success() && !preclaim.is_claimed() {
        return (preclaim.code_str().to_string(), HashMap::new());
    }
    if !preclaim.is_success() {
        let common = apply_common(tx, &mut sb);
        if common.is_success() {
            return (preclaim.code_str().to_string(), sb.into_modifications());
        }
        return (common.code_str().to_string(), HashMap::new());
    }
    let common = apply_common(tx, &mut sb);
    if !common.is_success() {
        return (common.code_str().to_string(), HashMap::new());
    }
    let snap = sb.snapshot();
    // Finding 253: presence BEFORE do_apply is what rippled's stamp sees.
    let txn_id_armed = xrpl_ledger::ledger::transactor::account_txn_id_armed(tx, &sb);
    // Finding 390: a Batch outer stamps before its inners run.
    let early = xrpl_ledger::ledger::transactor::stamps_before_apply(tx);
    if early {
        xrpl_ledger::ledger::transactor::stamp_account_txn_id(tx, &mut sb, txn_id_armed);
    }
    let applied = transactor.do_apply(tx, &mut sb);
    if applied.is_success() {
        // Success-only (Transactor.cpp:660; tec rolls the stamp back).
        if !early {
            xrpl_ledger::ledger::transactor::stamp_account_txn_id(tx, &mut sb, txn_id_armed);
        }
        (TxResult::Success.code_str().to_string(), sb.into_modifications())
    } else if applied.is_claimed() {
        // See apply.rs: tecKILLED carries OfferCreate's stale-offer cleanup,
        // which the transactor has already rolled its fills back around.
        // tecEXPIRED keeps its NFTokenOffer / Credential erasures (finding
        // 245), as the node's native_apply_one does: this copy restored the
        // snapshot instead, so a Payment naming an expired credential
        // (campaign 23, devnet #5533675 7E7F5D06640B) kept the credential
        // the network deleted.
        if applied == TxResult::Expired {
            xrpl_ledger::ledger::apply::settle_expired(&mut sb, snap);
        } else if applied != TxResult::Killed {
            sb.restore_snapshot(snap);
        }
        (applied.code_str().to_string(), sb.into_modifications())
    } else {
        (applied.code_str().to_string(), HashMap::new())
    }
}

/// Independence 3.2(b): apply the ledger's set (every entry but the Batch inners, which apply inside their
/// outer) in rippled's canonical order and passes, judging each attempt as BuildLedger's applyTransactions
/// does (tes Success; ter Retry; tef/tem/tel Fail; a tec Retry while a retry is certain unless doApply
/// returned one of ALWAYS_CLAIMED, else claimed), and compare the order that results, and each result, with
/// mainnet's. Threading is not stamped: it decides no result.
fn run_passes(
    pre: &LedgerState,
    order: &[String],
    tx_map: &serde_json::Map<String, Value>,
    net_map: &serde_json::Map<String, Value>,
    batch_skip: &HashSet<String>,
    seq: u32,
) {
    let tx_json = |h: &str| tx_map.get(h).or_else(|| tx_map.get(&h.to_lowercase()));
    let net_ter = |h: &str| net_map.get(h).or_else(|| net_map.get(&h.to_lowercase())).and_then(|t| t["ter"].as_str()).map(str::to_string);
    use xrpl_ledger::ledger::close::{apply_in_passes, canonical_order, consensus_salt, ApplyOutcome, SeqProxy, TransactionEntry, ALWAYS_CLAIMED};
    let mainnet: Vec<String> = order.iter().filter(|h| !batch_skip.contains(&h.to_uppercase())).map(|h| h.to_uppercase()).collect();
    let mut entries: Vec<TransactionEntry> = Vec::new();
    for h in &mainnet {
        let Some(t) = tx_json(h) else { continue };
        let Ok(hb) = hex::decode(h) else { continue };
        let Ok(hash) = <[u8; 32]>::try_from(hb.as_slice()) else { continue };
        let account = t["Account"].as_str().and_then(xrpl_node::native_apply::decode_address).unwrap_or([0u8; 20]);
        let sequence = t["Sequence"].as_u64().unwrap_or(0) as u32;
        let ticket = t["TicketSequence"].as_u64().map(|v| v as u32);
        entries.push(TransactionEntry { hash: Hash256(hash), account, seq_proxy: SeqProxy::of(sequence, ticket), blob: Vec::new() });
    }
    let salt = consensus_salt(&entries.iter().map(|e| e.hash).collect::<Vec<_>>());
    canonical_order(&mut entries, &salt);
    let mut st = pre.clone();
    let mut ours: HashMap<String, String> = HashMap::new();
    let passes = apply_in_passes(entries, |e, certain_retry| {
        let h = hex::encode_upper(e.hash.0);
        let Some(mut txf) = tx_json(&h).and_then(build_txfields) else { return ApplyOutcome::Fail };
        if txf.fields.get("hash").is_none() {
            txf.fields["hash"] = Value::String(h.clone()); // the AccountTxnID stamp reads it
        }
        let (code, mods, from_do_apply) = xrpl_node::native_apply::native_apply_one_staged(&st, &txf);
        let outcome = match &code[..3.min(code.len())] {
            "tes" => ApplyOutcome::Success,
            "ter" => ApplyOutcome::Retry,
            "tec" if certain_retry && !(from_do_apply && ALWAYS_CLAIMED.contains(&code.as_str())) => ApplyOutcome::Retry,
            "tec" => ApplyOutcome::Success,
            _ => ApplyOutcome::Fail,
        };
        if outcome == ApplyOutcome::Success {
            let _ = apply_modifications(&mut st, mods);
            ours.insert(h, code);
        }
        outcome
    });
    let got: Vec<String> = passes.applied.iter().map(|(_, e)| hex::encode_upper(e.hash.0)).collect();
    let per_pass: Vec<usize> = (0..xrpl_ledger::ledger::close::LEDGER_TOTAL_PASSES).map(|p| passes.applied.iter().filter(|(q, _)| *q == p).count()).collect();
    let first_order = got.iter().zip(&mainnet).position(|(a, b)| a != b).or(if got.len() != mainnet.len() { Some(got.len().min(mainnet.len())) } else { None });
    let mut ter_mm: Vec<String> = Vec::new();
    for h in &mainnet {
        let theirs = net_ter(h).unwrap_or_default();
        let mine = ours.get(h).cloned().unwrap_or_else(|| "(not applied)".into());
        if mine != theirs {
            ter_mm.push(format!("{} ours={mine} mainnet={theirs}", &h[..12]));
        }
    }
    match first_order {
        None if ter_mm.is_empty() => eprintln!("PASSES #{seq}: order MATCH, results MATCH ({} txs; per pass {per_pass:?})", got.len()),
        None => eprintln!("PASSES #{seq}: order MATCH, {} result(s) differ: {}", ter_mm.len(), ter_mm.iter().take(3).cloned().collect::<Vec<_>>().join("; ")),
        Some(i) => eprintln!(
            "PASSES #{seq}: order DIFFERS at position {i} (ours {} vs mainnet {}; {} txs ours, {} mainnet; per pass {per_pass:?}; failed {}, left {}); {} result(s) differ",
            got.get(i).map(|h| &h[..12]).unwrap_or("-"),
            mainnet.get(i).map(|h| &h[..12]).unwrap_or("-"),
            got.len(),
            mainnet.len(),
            passes.failed.len(),
            passes.left.len(),
            ter_mm.len()
        ),
    }
}

/// Independence 3.3: NativeShadow::propose (the live writer) over `pre`, the ledger's pre-state, in our order's shadow
/// and on modes. Prints each mode's refusal and order receipt, and whether the two modes offered the same bytes.
/// Independence 5.5 (DX_OWNHASH=1, with XRPL_NATIVE_META=1): the shadow mode's proposal is also committed the way
/// ws-sync commits it, and our own ledger hash judged ([`own_hash_line`]).
fn run_shadow(pre: &LedgerState, store: &str, seq: u32, rpc_url: &str) {
    use xrpl_node::native_order::Mode;
    let read = |dir: &str, s: u32| -> Option<Value> {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(format!("{store}/{dir}/{s}.json")).ok()?).ok()?;
        Some(v.pointer("/result/ledger").or_else(|| v.get("ledger"))?.clone())
    };
    let Some(ledger) = read("json", seq) else {
        eprintln!("DX_SHADOW: no {store}/json/{seq}.json");
        return;
    };
    let total = |l: &Value| -> Option<u64> {
        l["total_coins"].as_str().and_then(|t| t.parse().ok()).or_else(|| {
            let b = hex::decode(l["ledger_data"].as_str()?).ok()?;
            Some(u64::from_be_bytes(b.get(4..12)?.try_into().ok()?))
        })
    };
    let parent_total = read("headers", seq - 1).as_ref().and_then(total);
    let txs: Vec<Value> = ledger["transactions"].as_array().cloned().unwrap_or_default();
    // The key sets as ws-sync builds them (extract_affected_nodes, in TransactionIndex order): a created key
    // is modified and not deleted; a modified one stays out once deleted; a deleted one leaves the modified.
    let mut by_index: Vec<&Value> = txs.iter().collect();
    by_index.sort_by_key(|t| t["metaData"]["TransactionIndex"].as_u64().unwrap_or(u64::MAX));
    let (mut modified, mut deleted): (HashSet<[u8; 32]>, HashSet<[u8; 32]>) = (HashSet::new(), HashSet::new());
    for t in by_index {
        for node in t["metaData"]["AffectedNodes"].as_array().into_iter().flatten() {
            let Some((kind, body)) = node.as_object().and_then(|o| o.iter().next()) else { continue };
            let Some(k) = body["LedgerIndex"].as_str().and_then(|h| hex::decode(h).ok()).and_then(|b| <[u8; 32]>::try_from(b).ok()) else { continue };
            match kind.as_str() {
                "CreatedNode" => {
                    modified.insert(k);
                    deleted.remove(&k);
                }
                "ModifiedNode" if !deleted.contains(&k) => {
                    modified.insert(k);
                }
                "DeletedNode" => {
                    deleted.insert(k);
                    modified.remove(&k);
                }
                _ => {}
            }
        }
    }
    let keys: HashSet<[u8; 32]> = modified.union(&deleted).copied().collect();
    let parent_hash: [u8; 32] = ledger["parent_hash"].as_str().and_then(|h| hex::decode(h).ok()).and_then(|b| b.try_into().ok()).unwrap_or([0; 32]);
    let pct = ledger["parent_close_time"].as_u64().unwrap_or(0) as u32;
    let resolution = ledger["close_time_resolution"].as_u64().filter(|r| *r != 0).unwrap_or(10) as u8;
    let drops = total(&ledger).unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("dx-shadow-{seq}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    // 5.5: the skip lists in the pre-state too (the live mirror holds them), so the apply updates the real ones.
    let own_hash = std::env::var("DX_OWNHASH").is_ok();
    let mut pre = pre.clone();
    if own_hash {
        let mut long = vec![0x00u8, 0x73];
        long.extend_from_slice(&((seq - 1) >> 16).to_be_bytes());
        for k in [keylet::skip_list_key(), xrpl_ledger::shamap::hash::sha512_half(&long)] {
            load_object(&mut pre, rpc_url, &hex::encode_upper(k.0), seq - 1);
        }
    }
    let mut offered = Vec::new();
    for mode in [Mode::Shadow, Mode::On] {
        let log = dir.join(format!("{mode:?}.jsonl"));
        let mut sh = xrpl_node::native_shadow::NativeShadow::replay(pre.clone(), seq - 1, mode, log.clone(), parent_total);
        let t0 = std::time::Instant::now();
        let Some(p) = sh.propose(seq, &parent_hash, pct, resolution, drops, &txs, &keys, &deleted, None) else {
            eprintln!("SHADOW #{seq} {mode:?}: no proposal");
            continue;
        };
        let receipt = std::fs::read_to_string(&log).unwrap_or_default();
        eprintln!(
            "SHADOW #{seq} {mode:?}: {} ms; refusal {}; order receipt {}",
            t0.elapsed().as_millis(),
            p.refusal.as_deref().map(|r| r.chars().take(200).collect::<String>()).unwrap_or_else(|| "none".into()),
            if receipt.trim().is_empty() { "none (order, results, bytes and total XRP the network's)".to_string() } else { receipt.trim().chars().take(600).collect() }
        );
        if own_hash && mode == Mode::Shadow {
            eprintln!("{}", own_hash_line(&mut sh, &p, rpc_url, seq));
        }
        let mut o: Vec<([u8; 32], Option<Vec<u8>>)> = p.overlay.into_iter().collect();
        o.sort();
        offered.push(o);
    }
    if offered.len() == 2 {
        eprintln!("SHADOW #{seq}: shadow and on offered {} bytes ({} objects)", if offered[0] == offered[1] { "the same" } else { "DIFFERENT" }, offered[0].len());
    }
    eprintln!("SHADOW #{seq} counters: {}", xrpl_node::native_order::summary());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Independence 5.5 offline: commit `p` with the network's skip list and singletons as ws-sync fetches them, then
/// judge our own hash of ledger `seq`, chained from the network's header of `seq - 1`. The probe holds no full
/// state, so the state root stands in as the network's: whether its bytes were all ours is what is judged here
/// (the live writer's state-hash check proves the root itself every ledger).
fn own_hash_line(sh: &mut xrpl_node::native_shadow::NativeShadow, p: &xrpl_node::native_shadow::Proposal, rpc_url: &str, seq: u32) -> String {
    use xrpl_node::own_hash::{Parts, Tracker};
    let b32 = |v: &Value| -> [u8; 32] { v.as_str().and_then(|h| hex::decode(h).ok()).and_then(|b| b.try_into().ok()).unwrap_or([0; 32]) };
    let header = |s: u32| -> Option<(xrpl_node::ws_sync::LedgerHeader, [u8; 32])> {
        let r = rpc(rpc_url, "ledger", json!({"ledger_index": s}))?;
        let l = &r["ledger"];
        let n = |k: &str| l[k].as_u64().or_else(|| l[k].as_str().and_then(|t| t.parse().ok()));
        Some((
            xrpl_node::ws_sync::LedgerHeader {
                parent_hash: b32(&l["parent_hash"]),
                parent_close_time: n("parent_close_time")? as u32,
                total_drops: n("total_coins")?,
                transaction_hash: b32(&l["transaction_hash"]),
                close_time: n("close_time")? as u32,
                close_resolution: n("close_time_resolution")? as u8,
                close_flags: n("close_flags")? as u8,
                ledger_hash: b32(&l["ledger_hash"]),
            },
            b32(&l["account_hash"]),
        ))
    };
    let (Some((h0, a0)), Some((h1, a1))) = (header(seq - 1), header(seq)) else {
        return format!("OWNHASH #{seq}: headers unavailable");
    };
    // What ws-sync writes: the proposal (or nothing of ours), and the five singletons from the network.
    let mut written = if p.refusal.is_none() { p.overlay.clone() } else { Default::default() };
    for k in xrpl_node::stage3::singleton_keys_for(seq) {
        let Some(r) = rpc(rpc_url, "ledger_entry", json!({"index": k, "binary": true, "ledger_index": seq})) else {
            return format!("OWNHASH #{seq}: singleton {} unavailable", &k[..16]);
        };
        let v = r["node_binary"].as_str().and_then(|b| hex::decode(b).ok());
        written.insert(b32(&json!(k)), v);
    }
    sh.commit(seq, &written, p.refusal.is_none());
    // The network's (tx, meta) pairs, which Step 2's check holds our records against.
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = rpc(rpc_url, "ledger", json!({"ledger_index": seq, "transactions": true, "expand": true, "binary": true}))
        .and_then(|r| r["ledger"]["transactions"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|t| Some((hex::decode(t["tx_blob"].as_str()?).ok()?, hex::decode(t["meta"].as_str()?).ok()?)))
        .collect();
    let tx_root = xrpl_node::native_meta::check_ledger(seq, &pairs, &h1.transaction_hash);
    let parts = Parts {
        state_root: Some(a1),
        state_not_ours: sh.state_not_ours(seq),
        tx_root,
        order_ours: xrpl_node::native_order::exact_for(seq),
        burned: sh.burned(seq),
    };
    let mut t = Tracker::default();
    let seeded = t.judge(seq - 1, &h0, &a0, &Parts { state_root: Some(a0), tx_root: Some(h0.transaction_hash), order_ours: Some(true), ..Parts::default() }, None);
    if !seeded.network {
        return format!("OWNHASH #{seq}: #{}'s header does not hash to its own ledger hash", seq - 1);
    }
    let j = t.judge(seq, &h1, &a1, &parts, None);
    format!(
        "OWNHASH #{seq}: {} ours {} network {}; borrowed {:?}; differs in {:?}; state {}; tx tree {}; total ours {} header {}",
        if j.network { "MATCH" } else { "DIFFER" },
        &hex::encode_upper(j.ours)[..16],
        &hex::encode_upper(h1.ledger_hash)[..16],
        j.borrowed,
        j.differs_in,
        parts.state_not_ours.as_deref().unwrap_or("all ours (root: the network's, offline)"),
        match tx_root { Some(r) if r == h1.transaction_hash => "ours = header".to_string(), Some(_) => "ours DIFFERS".into(), None => format!("incomplete ({} pairs)", pairs.len()) },
        parts.burned.map_or("-".into(), |b| (h0.total_drops.saturating_sub(b)).to_string()),
        h1.total_drops,
    )
}

/// Re-spell engine-internal JSON into the canonical forms the binary codec
/// demands, changing NO values: u64 fields to full-width hex (accepting
/// numbers, unpadded hex, and — for the MPT amount family, which rippled
/// renders base-10 — decimal strings); 40-hex account ids to base58.
fn canon_for_encode(v: &mut Value) {
    const U64_HEX: &[&str] = &[
        "OwnerNode", "BookNode", "LowNode", "HighNode", "DestinationNode",
        "IndexNext", "IndexPrevious", "XChainClaimID", "XChainAccountCreateCount",
        "XChainAccountClaimCount", "ReferenceCount", "NFTokenOfferNode", "IssuerNode",
        "AssetPrice",
    ];
    const U64_DEC: &[&str] = &["MaximumAmount", "OutstandingAmount", "MPTAmount", "LockedAmount"];
    const ACCTS: &[&str] = &[
        "Account", "Owner", "Destination", "Issuer", "RegularKey", "Authorize",
        "Unauthorize", "NFTokenMinter", "Holder", "OtherChainSource",
        "AttestationSignerAccount", "AttestationRewardAccount", "LockingChainDoor",
        "IssuingChainDoor", "issuer",
    ];
    match v {
        Value::Array(a) => {
            for e in a {
                canon_for_encode(e);
            }
        }
        Value::Object(o) => {
            for (name, val) in o.iter_mut() {
                if U64_HEX.contains(&name.as_str()) {
                    let n = val.as_u64().or_else(|| {
                        val.as_str().and_then(|s| u64::from_str_radix(s, 16).ok())
                    });
                    if let Some(n) = n {
                        *val = Value::String(format!("{n:016X}"));
                    }
                } else if U64_DEC.contains(&name.as_str()) {
                    let n = val
                        .as_u64()
                        .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()));
                    if let Some(n) = n {
                        *val = Value::String(format!("{n:016X}"));
                    }
                } else if ACCTS.contains(&name.as_str()) {
                    if let Some(s) = val.as_str() {
                        if s.len() == 40 {
                            if let Ok(b) = hex::decode(s) {
                                if let Ok(arr) = <[u8; 20]>::try_from(b.as_slice()) {
                                    *val = Value::String(
                                        xrpl_core::AccountId::from_bytes(arr).to_address(),
                                    );
                                }
                            }
                        }
                    }
                } else {
                    canon_for_encode(val);
                }
            }
        }
        _ => {}
    }
}

/// Canonicalise the u64 directory/node POINTER fields before a semantic
/// compare. XRPL JSON renders them as HEX STRINGS (`"IndexNext":"12f2e"`)
/// while our writers emit plain numbers (`77614`) — the same value spelled two
/// ways, and a spelling is not a mutation.
///
/// #105886344 E430B7E92B22: rippled erases the emptied owner-dir tail page and
/// re-creates it (`ApplyStateTable.cpp:153` drops any ModifiedNode whose
/// content equals the original, so the neighbours it relinked and restored
/// vanish from the meta). We relink and restore the same way, but wrote
/// `IndexNext` back as a number where the pre-state held a hex string, so the
/// no-op filter did not fire and we emitted the previous page and the root as
/// spurious Modifies.
///
/// Readers already tolerate both forms (`dirnum` parses either), so this is
/// purely about comparing like with like.
fn canon_ptrs(v: &mut Value) {
    const PTRS: [&str; 7] = [
        "IndexNext",
        "IndexPrevious",
        "OwnerNode",
        "BookNode",
        "HighNode",
        "LowNode",
        "DestinationNode",
    ];
    let Some(obj) = v.as_object_mut() else { return };
    for k in PTRS {
        if let Some(f) = obj.get_mut(k) {
            let n = f
                .as_u64()
                .or_else(|| f.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()));
            if let Some(n) = n {
                *f = Value::from(n);
            }
        }
    }
}

/// rippled's OTHER threading shape: a fixture node `[key, kind, post-image]`
/// whose ModifiedNode carries FULL FinalFields but null PreviousFields — the
/// write moved PreviousTxnID and nothing else. The fixture format keeps
/// FinalFields only, so nullness of PreviousFields is lost; equality against
/// the CURRENT base object recovers it exactly. Anything unreadable (no base
/// object in the mirror, an unparseable key) is NOT a refresh.
fn node_is_threading_refresh(state: &LedgerState, n: &Value) -> bool {
    let judge = || -> Option<bool> {
        let k = n[0].as_str()?;
        let exp = n.get(2)?.clone();
        let kb: [u8; 32] = hex::decode(k).ok().and_then(|b| b.as_slice().try_into().ok())?;
        let old = state.state_map.lookup(&Hash256(kb))?;
        let mut po: Value = serde_json::from_slice(&old).ok()?;
        let mut pe = exp;
        canon_ptrs(&mut po);
        canon_ptrs(&mut pe);
        // fixture FinalFields carry base58 addresses; the engine stores hex —
        // same rewrite hydration applies.
        hexify_addresses(&mut pe);
        hexify_addresses(&mut po);
        let strip = |v: &Value| -> Option<serde_json::Map<String, Value>> {
            Some(
                v.as_object()?
                    .iter()
                    .filter(|(k, _)| !k.starts_with("PreviousTxn") && k.as_str() != "index")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            )
        };
        let (se, so) = (strip(&pe)?, strip(&po)?);
        if std::env::var("DX_THREAD").is_ok() && se != so {
            let d: Vec<String> = se
                .iter()
                .filter(|(fk, fv)| so.get(*fk) != Some(*fv))
                .map(|(fk, fv)| format!("{fk}: exp={fv} base={:?}", so.get(fk)))
                .chain(
                    so.keys()
                        .filter(|fk| !se.contains_key(*fk))
                        .map(|fk| format!("{fk}: only-in-base")),
                )
                .collect();
            eprintln!("DX_THREAD {} differs: {:?}", &k[..16], d);
        }
        Some(se == so)
    };
    judge().unwrap_or(false)
}

/// (hex_upper key, kind byte) set with no-op-Modified filtering (semantic JSON
/// compare of pre vs post), matching the FFI leg's `build_ours_mutation_set`.
fn native_mutset(
    state: &LedgerState,
    mods: &HashMap<Hash256, SandboxEntry>,
) -> HashSet<(String, u8)> {
    let mut set = HashSet::new();
    for (key, entry) in mods {
        let (kind, is_mod, new_bytes): (u8, bool, Option<&Vec<u8>>) = match entry {
            SandboxEntry::Created(d) => (0, false, Some(d)),
            SandboxEntry::Modified(d) => (1, true, Some(d)),
            SandboxEntry::Deleted => (2, false, None),
        };
        if is_mod {
            // drop no-op modifies (post == pre, semantically) — rippled meta
            // omits them. Threading is stripped on BOTH sides: a
            // threadOwners refresh (PreviousTxn*-only Modified) filters out
            // of OUR set exactly as the expected-side thread filter drops
            // mainnet's, while the STATE keeps the stamp for DX_THREADCHECK.
            if let (Some(new), Some(old)) = (new_bytes, state.state_map.lookup(key)) {
                let mut pn: Option<Value> = serde_json::from_slice(new).ok();
                let mut po: Option<Value> = serde_json::from_slice(old).ok();
                for v in [pn.as_mut(), po.as_mut()].into_iter().flatten() {
                    canon_ptrs(v);
                    if let Some(o) = v.as_object_mut() {
                        o.remove("PreviousTxnID");
                        o.remove("PreviousTxnLgrSeq");
                    }
                }
                if pn.is_some() && pn == po {
                    continue;
                }
            }
        }
        set.insert((hex::encode_upper(key.0), kind));
    }
    set
}

struct TypeAgg {
    attempted: u32,
    matched: u32,
    diverge_ter: u32,
    diverge_mut: u32,
    skip_stub: u32,
    skip_unsupported: u32,
}
impl TypeAgg {
    fn new() -> Self {
        Self { attempted: 0, matched: 0, diverge_ter: 0, diverge_mut: 0, skip_stub: 0, skip_unsupported: 0 }
    }
}

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: differential_probe <blobs.txt> <expected.json> [--rpc URL] [--json] [--fuzz K --seed S --fuzz-out DIR]");
        return 2;
    }
    // `--rpc` states a PREFERENCE, not a pin: `select_rpc` below falls back to
    // s2 for any ledger the preferred node has already rolled past.
    let rpc_pref = args.iter().position(|a| a == "--rpc")
        .and_then(|i| args.get(i + 1).cloned());
    let want_json = args.iter().any(|a| a == "--json");
    // --fuzz K [--seed S] [--fuzz-out DIR]: K unsigned mutants per transaction,
    // libxrpl vs our engine on the same pre-state (`xrpl_node::tx_fuzz`).
    let argval = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned());
    let fuzz_k: usize = argval("--fuzz").and_then(|v| v.parse().ok()).unwrap_or(0);
    let fuzz_seed: u64 = argval("--seed").and_then(|v| v.parse().ok()).unwrap_or(1);
    let fuzz_out: String = argval("--fuzz-out").unwrap_or_else(|| "fuzz".to_string());

    let expected_json = match std::fs::read_to_string(&args[2]) {
        Ok(s) => s,
        Err(e) => { eprintln!("expected file: {e}"); return 2; }
    };
    let exp: Value = match serde_json::from_str(&expected_json) {
        Ok(v) => v,
        Err(e) => { eprintln!("expected json parse: {e}"); return 2; }
    };
    let hdr = &exp["header"];
    let seq = match hdr["ledger_seq"].as_u64() {
        Some(s) => s as u32,
        None => { eprintln!("missing ledger_seq"); return 2; }
    };
    // Independence 2.6: mainnet's metadata for this ledger, when DX_META names the s2 answer-key store.
    let meta_key = std::env::var("DX_META").ok().and_then(|d| {
        let m = xrpl_node::meta_check::load_ledger(&d, u64::from(seq));
        if m.is_none() {
            eprintln!("DX_META: no answer key for #{seq} in {d}");
        }
        m
    });
    let mut meta_tally = xrpl_node::meta_check::Tally::default();
    let mut our_meta_bytes: HashMap<String, Vec<u8>> = HashMap::new();
    // Every hydration targets seq-1, so the node is chosen once, per run.
    let rpc_url = xrpl_node::rpc_select::select_rpc(rpc_pref, seq - 1);
    let txmap = match exp["txs"].as_object() {
        Some(m) => m,
        None => { eprintln!("missing txs"); return 2; }
    };
    // per-tx JSON form (added by fetch_ledger_fixture.py); required for native leg
    let txjson_map = exp["tx_json"].as_object();
    if txjson_map.is_none() {
        eprintln!("fixture lacks 'tx_json' — re-mint with the updated fetch_ledger_fixture.py");
        return 2;
    }
    let txjson_map = txjson_map.unwrap();

    // canonical order by TransactionIndex-equivalent: the tx_json carries "meta"?
    // simplest deterministic order — sort by the tx json's "Sequence" is wrong across
    // accounts; use the order in tx_json_order if present, else the map iteration is
    // non-deterministic. fetch_ledger_fixture.py emits tx_order (hashes in ledger order).
    let order: Vec<String> = exp["tx_order"].as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_else(|| txjson_map.keys().cloned().collect());

    // Batch (BatchV1_1): the ledger records every inner transaction as its own
    // entry — own hash, own metadata, the indices right after its outer — but
    // rippled APPLIES it inside the outer's application, and so does
    // BatchTransactor::do_apply. The inner entries are therefore skipped in
    // the compare loop below (applying one standalone is rejected out of hand:
    // tfInnerBatchTxn with Fee "0") and their expected mutations fold into
    // their outer's, which is where our engine writes them.
    //
    // The link is RECOMPUTED, not read: a fixture's `tx_json` carries the
    // transaction FIELDS only (fetch_ledger_fixture.py strips metaData), so no
    // entry here has a ParentBatchID for `native_apply::batch_attribution` to
    // read. rippled files each inner under the ordinary transaction id of its
    // own serialization, which `batch_inner_ids` recomputes from the outer's
    // RawTransactions — leg A names them the same way
    // (`xrpl_ffi::batch_inner_ids` off the outer's blob).
    //
    // The list is EVERY inner, in RawTransactions order — including the ones
    // the ledger did not file. A mode that stops early (tfUntilFailure,
    // tfOnlyOne), an inner that failed without claiming, a tfAllOrNothing
    // batch that was discarded: each leaves a different hole in the FILED set,
    // and the engine reports one result per inner it ATTEMPTED. Keeping only
    // the filed ids and zipping by index shifts every later inner onto its
    // neighbour's verdict, so the two are paired BY ID below
    // (`native_apply::pair_inner_verdicts`). Ids the fixture does not carry
    // simply have no expected metadata and no filed TER — which is itself the
    // expectation that inner was not applied.
    let mut batch_skip: HashSet<String> = HashSet::new();
    let mut batch_inners: HashMap<String, Vec<String>> = HashMap::new();
    for h in &order {
        let Some(txj) = txjson_map.get(h) else { continue };
        if txj["TransactionType"].as_str() != Some("Batch") {
            continue;
        }
        let ids: Vec<String> = xrpl_node::native_apply::batch_inner_ids(txj);
        // Only ids the fixture actually carries can appear in `order`; the
        // rest never match anything and are harmless in the skip set.
        batch_skip.extend(ids.iter().cloned());
        batch_inners.insert(h.to_uppercase(), ids);
    }

    // Build native base state at seq-1 from account_info of every involved account.
    // parent_hash feeds the AMMCreate account derivation (ripesha over
    // sha512half(prefix ‖ parentHash ‖ ammKeylet)).
    let parent_hash = hdr["parent_hash"].as_str()
        .and_then(|s| hex::decode(s).ok())
        .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        .map(Hash256)
        .unwrap_or(Hash256([0; 32]));
    let forced = xrpl_node::amendments::forced_from_env();
    if !forced.is_empty() {
        eprintln!(
            "DX_FORCE_AMENDMENTS: ON for both legs (engine Amendments object + libxrpl rules): {}; libxrpl {}",
            xrpl_node::amendments::describe_forced(&forced),
            xrpl_ffi::libxrpl_version()
        );
    }
    let mut fuzz = (fuzz_k > 0).then(|| {
        eprintln!("FUZZ: {fuzz_k} mutants per tx, seed {fuzz_seed}, bundles -> {fuzz_out}/");
        let mut ctx =
            xrpl_node::tx_fuzz::FuzzCtx::new(&rpc_url, seq as u32, hdr, parent_hash.0, &fuzz_out, fuzz_seed, fuzz_k);
        xrpl_node::amendments::add_forced(&mut ctx.amendments, &forced);
        ctx
    });
    let mut fuzz_tally = xrpl_node::tx_fuzz::FuzzTally::default();
    let mut fuzz_deleted: HashSet<[u8; 32]> = HashSet::new();
    let mut fuzz_idx: usize = 0;
    let header = LedgerHeader {
        sequence: seq.saturating_sub(1),
        total_coins: hdr["total_drops"].as_u64().unwrap_or(100_000_000_000_000_000),
        parent_hash,
        transaction_hash: Hash256([0; 32]),
        account_hash: Hash256([0; 32]),
        parent_close_time: hdr["parent_close_time"].as_u64().unwrap_or(0) as u32,
        close_time: hdr["parent_close_time"].as_u64().unwrap_or(0) as u32,
        close_time_resolution: 10,
        close_flags: 0,
    };
    let mut state = LedgerState::new_unverified(header);

    eprintln!("Loading involved accounts at #{} …", seq - 1);
    let mut seen: HashSet<String> = HashSet::new();
    for h in &order {
        let Some(txj) = txjson_map.get(h) else { continue };
        for k in std::iter::once("Account").chain(ACCOUNT_FIELDS.iter().copied()) {
            if let Some(a) = txj.get(k).and_then(|v| v.as_str()) {
                if a.starts_with('r') && seen.insert(a.to_string()) {
                    load_account(&mut state, &rpc_url, a, seq - 1);
                }
            }
        }
        // Every ISSUER named anywhere in the tx (Amount/SendMax/TakerPays/
        // TakerGets/LimitAmount/Asset…). Their AccountRoots carry TickSize
        // and TransferRate, which change offer placement and payment
        // amounts — and a mainnet meta never modifies them, so the oracle
        // cannot correct their absence.
        let mut issuers: Vec<String> = Vec::new();
        collect_issuers(txj, &mut issuers);
        for a in issuers {
            if seen.insert(a.clone()) {
                load_account(&mut state, &rpc_url, &a, seq - 1);
                // An issuer that turns out to be an AMM pseudo-account drags
                // its pool object in too: TrustSet's destination rules need
                // the AMM's LPTokenBalance (currency + emptiness) to judge a
                // new line toward it, and a fee-only refusal's meta touches
                // neither object. #106250239 2BC6AFA8 is a PLHINX line
                // opened at a pool account.
                if let Some(id) = decode_address(&a) {
                    let root = Sandbox::new(&state)
                        .read(&keylet::account_root_key(&id))
                        .and_then(|d| serde_json::from_slice::<Value>(&d).ok());
                    if let Some(ammid) =
                        root.as_ref().and_then(|r| r.get("AMMID")).and_then(|v| v.as_str())
                    {
                        let ammid = ammid.to_string();
                        load_object(&mut state, &rpc_url, &ammid, seq - 1);
                    }
                }
            }
        }
    }
    // Load the pre-state of every object each tx MODIFIED or DELETED (existed at
    // seq-1). Created(0) nodes didn't exist yet — native creates them. This
    // stops native phantom-creating objects it couldn't see.
    let mut obj_seen: HashSet<String> = HashSet::new();
    for h in &order {
        for node in txmap[h]["nodes"].as_array().into_iter().flatten() {
            let (Some(key), Some(kind)) = (node[0].as_str(), node[1].as_u64()) else { continue };
            if kind == 0 {
                continue; // Created mid-ledger — not pre-state
            }
            if obj_seen.insert(key.to_string()) {
                load_object(&mut state, &rpc_url, key, seq - 1);
            }
        }
    }
    // Also load the pre-state of objects native READS but mainnet may not have
    // MODIFIED (so they're absent from affected-nodes) — e.g. a TrustSet on an
    // already-existing line that mainnet no-op'd, or a directory ROOT page
    // native must walk. Without these, native phantom-creates them. Keys are
    // computed from the tx (transactor-specific read-set).
    let mut books_seen: HashSet<String> = HashSet::new();
    // DX_THREADCHECK: every key still live that any tx materially wrote —
    // verified against the true post-state after the loop.
    let mut thread_touched_keys: HashSet<Hash256> = HashSet::new();
    // A Batch's inners read state too, and an inner that never applied (a
    // tfAllOrNothing rollback, an early stop under tfUntilFailure) is not in
    // the ledger at all: only the outer's RawTransactions carries it, so its
    // read-set was never hydrated. Take every inner from there; the ones the
    // ledger did file are seen twice, harmlessly (`obj_seen`, idempotent
    // pre-state loads).
    let mut read_txs: Vec<&Value> = Vec::new();
    for h in &order {
        let Some(txj) = txjson_map.get(h) else { continue };
        read_txs.push(txj);
        for raw in txj.get("RawTransactions").and_then(|v| v.as_array()).into_iter().flatten() {
            if let Some((_, inner)) = xrpl_ledger::tx::batch::raw_entry(raw) {
                read_txs.push(inner);
            }
        }
    }
    for txj in read_txs {
        for key_hex in native_read_keys(txj) {
            if obj_seen.insert(key_hex.clone()) {
                load_object(&mut state, &rpc_url, &key_hex, seq - 1);
            }
        }
        load_trustline_hint_pages(&mut state, &rpc_url, txj, seq - 1);
        load_owner_dir_tail(&mut state, &rpc_url, txj, seq - 1);
        load_payment_books(&mut state, &rpc_url, txj, seq - 1, &mut books_seen);
        load_nft_pages_for_tx(&mut state, &rpc_url, txj, seq - 1);
        load_domain_credentials_for_tx(&mut state, &rpc_url, txj, seq - 1); // finding 333
        load_credential_preauth_for_tx(&mut state, &rpc_url, txj, seq - 1); // finding 342
        load_amm_prestate(&mut state, &rpc_url, txj, seq - 1);
        load_offer_cancel_prestate(&mut state, &rpc_url, txj, seq - 1);
        load_paychan_prestate(&mut state, &rpc_url, txj, seq - 1);
        load_mpt_prestate(&mut state, &rpc_url, txj, seq - 1);
        load_escrow_prestate(&mut state, &rpc_url, txj, seq - 1);
        load_did_prestate(&mut state, &rpc_url, txj, seq - 1); // campaign 6 #20909840
        load_check_cash_prestate(&mut state, &rpc_url, txj, seq - 1); // finding 348
        load_clawback_prestate(&mut state, &rpc_url, txj, seq - 1); // finding 351
        load_account_delete_prestate(&mut state, &rpc_url, txj, seq - 1); // finding 354
    }
    // FLAG-LEDGER OPEN: rotate the NegativeUNL pending fields into
    // DisabledValidators before any transaction applies — a ledger-level
    // action outside every tx meta (Ledger::updateNegativeUNL).
    if seq % 256 == 0 {
        let nk = keylet::negative_unl_key();
        let khex = hex::encode_upper(nk.0);
        if obj_seen.insert(khex.clone()) {
            load_object(&mut state, &rpc_url, &khex, seq - 1);
        }
        if let Some(bytes) = state.state_map.lookup(&nk).map(|b| b.to_vec()) {
            match xrpl_ledger::tx::pseudo::rotate_negative_unl(&bytes, seq as u32) {
                Some(Some(nb)) => {
                    let _ = state.state_map.insert(nk, nb);
                }
                Some(None) => {
                    let _ = state.state_map.delete(&nk);
                }
                None => {}
            }
        }
    }
    // FeeSettings (fixed key): reserve checks read it; mainnet meta never
    // carries it. The NegativeUNL and Amendments singletons ride along for
    // the flag-ledger pseudo-transactions.
    for k in [
        keylet::fee_settings_key(),
        keylet::negative_unl_key(),
        keylet::amendments_key(),
    ] {
        let khex = hex::encode_upper(k.0);
        if obj_seen.insert(khex.clone()) {
            load_object(&mut state, &rpc_url, &khex, seq - 1);
        }
    }
    eprintln!("Loaded {} pre-state objects.", obj_seen.len());
    // DX_FORCE_AMENDMENTS (xrpl_node::amendments::FORCE_ENV): amendments mainnet has not enabled, ON for both legs —
    // in the Amendments object our engine reads, and (below, --fuzz) in libxrpl's rules.
    if !forced.is_empty() {
        let ak = keylet::amendments_key();
        let edited = state
            .state_map
            .lookup(&ak)
            .and_then(|b| xrpl_node::amendments::force_into_amendments_object(b, &forced));
        match edited {
            Some(b) => {
                let _ = state.state_map.insert(ak, b);
            }
            None => {
                eprintln!("DX_FORCE_AMENDMENTS: the pre-state has no readable Amendments object; nothing forced");
                return 2;
            }
        }
    }

    // Independence 3.2(b) (DX_PASSES): the ledger rebuilt from its set alone, on a copy of the pre-state:
    // rippled's canonical order (3.1) and apply passes (3.2), each attempt judged by the engine's own result,
    // against mainnet's positions and results.
    if std::env::var("DX_PASSES").is_ok() {
        run_passes(&state, &order, txjson_map, txmap, &batch_skip, seq);
    }
    // Independence 3.3 (DX_SHADOW=<s2 store>): the live writer's own code over the same pre-state: propose() in
    // XRPL_NATIVE_ORDER shadow and on, with the ledger as ws-sync hands it (the store's json/<seq>.json).
    if let Ok(store) = std::env::var("DX_SHADOW") {
        run_shadow(&state, &store, seq, &rpc_url);
    }

    // Per-tx native replay + compare to mainnet.
    let mut agg: HashMap<String, TypeAgg> = HashMap::new();
    let mut per_tx: Vec<Value> = Vec::new();
    let mut any_diverge = false;

    // DP_INVARIANTS=1: rippled's 32 invariant checks over every transaction, as the live writer runs them (watch).
    let inv_on = std::env::var("DP_INVARIANTS").map(|v| v == "1").unwrap_or(false);
    let (mut inv_checked, mut inv_failed) = (0u64, 0u64);
    // DP_INVARIANT_PLANT=xrp|type|offer|lptoken|nftcount: corrupt each eligible transaction's result before the checks
    // run, to prove the right check catches it (the canary for the checks themselves). Counts planted vs caught.
    let plant = std::env::var("DP_INVARIANT_PLANT").ok();
    let (mut planted, mut caught) = (0u64, 0u64);

    for h in &order {
        let Some(txj) = txjson_map.get(h) else { continue };
        if batch_skip.contains(&h.to_uppercase()) {
            continue; // applied inside its outer Batch, attributed there
        }
        let tx_type = txj["TransactionType"].as_str().unwrap_or("?").to_string();
        let net = &txmap[h];
        let net_ter = net["ter"].as_str().unwrap_or("?").to_string();
        // The expected side of a Batch outer is its OWN metadata followed by
        // its inners', in TransactionIndex order: rippled splits the record
        // (the outer's entry carries only its fee and sequence) but applies
        // them as one, and so does our engine — every key below reaches the
        // state through this outer's mods. For every other transaction this
        // is its own node list, unchanged.
        let mut net_nodes: Vec<&Value> =
            net["nodes"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
        // An inner the ledger filed is THIS outer's only when its meta names
        // this outer (`parent_batch`): several outers can carry the very same
        // inner, and only one of them applies it (mainnet #107541023: four
        // outers wrap one ticketed pair; the first is discarded and the third
        // files it). Crediting it to the first outer by id moved its effects
        // eight entries early and charged the discarded outer with a verdict
        // it never had. A fixture without the field falls back to the id.
        let filed_under = |id: &str| -> bool {
            txmap.get(id).map_or(false, |t| {
                t.get("parent_batch").and_then(|p| p.as_str()).map_or(true, |p| p.eq_ignore_ascii_case(h))
            })
        };
        for ih in batch_inners.get(&h.to_uppercase()).map(Vec::as_slice).unwrap_or(&[]) {
            if let Some(inner_net) = txmap.get(ih.as_str()).filter(|_| filed_under(ih)) {
                net_nodes.extend(inner_net["nodes"].as_array().into_iter().flatten());
            }
        }
        // Mainnet's meta lists nodes rippled merely TOUCHED — a ModifiedNode
        // carrying neither FinalFields nor PreviousFields, only a refreshed
        // PreviousTxnID (e.g. an issuer AccountRoot peeked during
        // trustCreate) — and, in the OTHER threading shape, nodes carrying
        // FULL FinalFields but null PreviousFields: rippled fills
        // PreviousFields only when a field actually changed, so FinalFields ==
        // the base object means the write was a threading refresh
        // (threadOwners: trustDelete threads BOTH owners' roots; #106065267
        // F9E4D516 redeems EXP to its issuer, the zeroed line is deleted, and
        // the ISSUER's AccountRoot appears Modified with every field identical
        // to the parent ledger — only PreviousTxnID moved). The fixture format
        // keeps FinalFields, so nullness of PreviousFields is lost; equality
        // against the base recovers it exactly.
        //
        // Neither shape records a state delta and native does not model
        // PreviousTxnID, so the key is excluded from BOTH sides — dropping it
        // from mainnet's set alone would turn a legitimate native write into a
        // phantom "extra". Both are symmetric with the no-op-Modified
        // filtering `native_mutset` already applies to OUR side.
        //
        // The classification is per NODE, the exclusion per KEY: a key drops
        // out only when NO source recorded a material change to it. Inside one
        // metadata a key appears exactly once, so for every non-Batch
        // transaction this is the rule the probe has always applied; across a
        // Batch outer and its inners it stops one entry's threading refresh of
        // a key ANOTHER entry really changed from erasing that key from the
        // expected side.
        let mut touched_only: HashSet<String> = HashSet::new();
        let mut thread_touched: HashSet<String> = HashSet::new();
        let mut material: HashSet<String> = HashSet::new();
        for n in net_nodes.iter().copied() {
            let Some(key) = n[0].as_str() else { continue };
            if n[1].as_u64() != Some(1) {
                material.insert(key.to_string());
                continue;
            }
            // Judged for EVERY ModifiedNode, fieldless ones included, so
            // DX_THREAD's report reads exactly as it did.
            let refresh = node_is_threading_refresh(&state, n);
            let has_fields = n
                .get(2)
                .and_then(|f| f.as_object())
                .map(|o| o.keys().any(|k| k != "LedgerEntryType"))
                .unwrap_or(false);
            if !has_fields {
                touched_only.insert(key.to_string());
            } else if refresh {
                thread_touched.insert(key.to_string());
            } else {
                material.insert(key.to_string());
            }
        }
        for key in &material {
            touched_only.remove(key);
            thread_touched.remove(key);
        }
        // One key touched by several entries of the same batch folds to its
        // NET effect, with leg A's rules (ffi_engine.rs `merged_expected`):
        // Created wins over Modified, Created-then-Deleted is no entry at all.
        // A single metadata names each key once, so this is the identity for
        // every non-Batch transaction.
        let net_mut: HashSet<(String, u8)> = xrpl_node::native_apply::fold_batch_mutset(
            &net_nodes
                .iter()
                .copied()
                .filter_map(|n| Some((n[0].as_str()?.to_string(), n[1].as_u64()? as u8)))
                .filter(|(k, b)| {
                    !touched_only.contains(k) && !(*b == 1 && thread_touched.contains(k))
                })
                .collect::<Vec<(String, u8)>>(),
        );

        let e = agg.entry(tx_type.clone()).or_insert_with(TypeAgg::new);

        if get_transactor(&tx_type).is_none() {
            e.skip_unsupported += 1;
            per_tx.push(json!({"hash": h, "type": tx_type, "verdict": "SKIP-UNSUPPORTED"}));
            continue;
        }
        if STUB_TYPES.contains(&tx_type.as_str()) {
            e.skip_stub += 1;
            per_tx.push(json!({"hash": h, "type": tx_type, "verdict": "SKIP-STUB"}));
            continue;
        }
        let Some(txf) = build_txfields(txj) else {
            e.skip_unsupported += 1;
            per_tx.push(json!({"hash": h, "type": tx_type, "verdict": "SKIP-PARSE"}));
            continue;
        };

        // Engine traces (DX_AMM, DX_BRIDGE) are emitted deep in the ledger
        // crate with no tx context; this marks which tx they belong to.
        if std::env::var("DX_AMM").is_ok() || std::env::var("DX_BRIDGE").is_ok() {
            eprintln!("DX_TX {h} {tx_type}");
        }
        // Same per-tx receipt arming as state_replay: DX_REPLAY_TX prefix +
        // DX_REPLAY_SET list — receipts for ONE tx out of a whole fixture.
        let dx_armed = std::env::var("DX_REPLAY_TX")
            .map(|p| !p.is_empty() && h.starts_with(&p.to_uppercase()))
            .unwrap_or(false);
        if dx_armed {
            eprintln!("DX_REPLAY armed for {h} {tx_type}");
            if let Ok(list) = std::env::var("DX_REPLAY_SET") {
                for v in list.split(',').map(str::trim).filter(|v| !v.is_empty()) {
                    std::env::set_var(v, "1");
                }
            }
        }
        if let Some(ctx) = fuzz.as_mut() {
            if tx_type != "Batch" && !xrpl_ledger::tx::dispatch::is_pseudo(&tx_type) {
                let t = ctx.fuzz_tx(&mut state, txj, h, fuzz_idx, &fuzz_deleted);
                fuzz_tally.add(&t);
            }
        }
        fuzz_idx += 1;
        if inv_on {
            let mut txf_i = txf.clone();
            if txf_i.fields.get("hash").is_none() {
                txf_i.fields["hash"] = Value::String(h.to_uppercase());
            }
            let mut tc = xrpl_node::native_apply::native_apply_one_changes(&state, &txf_i, h, seq as u32);
            let fee = xrpl_ledger::ledger::transactor::fee_charged(&txf_i, &xrpl_ledger::ledger::sandbox::Sandbox::new(&state));
            let mut expect: Option<&str> = None;
            if let Some(kind) = plant.as_deref() {
                use xrpl_ledger::ledger::tx_meta::NodeKind;
                let ok = tc.result.starts_with("tes") || tc.result.starts_with("tec");
                let ty = |n: &xrpl_ledger::ledger::tx_meta::NodeChange| n.after["LedgerEntryType"].as_str().unwrap_or("").to_string();
                // Offers are mostly created or consumed whole, so the offer canary also takes a created one.
                let target = tc.changes.iter_mut().filter(|n| ok && n.written && (n.kind == NodeKind::Modified || (kind == "offer" && n.kind == NodeKind::Created))).find(|n| match kind {
                    "xrp" | "type" => ty(n) == "AccountRoot",
                    "offer" => ty(n) == "Offer",
                    "lptoken" => ty(n) == "AMM",
                    "nftcount" => ty(n) == "AccountRoot" && txf_i.tx_type != "NFTokenMint" && txf_i.tx_type != "NFTokenBurn",
                    _ => false,
                });
                if let Some(n) = target {
                    let a = &mut n.after;
                    match kind {
                        "xrp" => {
                            let b: i128 = a["Balance"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
                            a["Balance"] = Value::String((b + 1_000_000).to_string());
                            expect = Some("XRPNotCreated");
                        }
                        "type" => {
                            a["LedgerEntryType"] = Value::String("Offer".into());
                            expect = Some("LedgerEntryTypesMatch");
                        }
                        "offer" => {
                            a["TakerGets"] = Value::String("-1".into());
                            expect = Some("NoBadOffers");
                        }
                        "lptoken" => {
                            // A leading 9 multiplies it many times over (LP balances carry all 16 digits, so an
                            // appended digit would round away and change nothing).
                            if let Some(v) = a["LPTokenBalance"]["value"].as_str().map(str::to_string) {
                                a["LPTokenBalance"]["value"] = Value::String(format!("9{v}"));
                            }
                            expect = Some("ValidAMM");
                        }
                        "nftcount" => {
                            let m = a["MintedNFTokens"].as_u64().unwrap_or(0);
                            a["MintedNFTokens"] = Value::from(m + 1);
                            expect = Some("NFTokenCountTracking");
                        }
                        _ => {}
                    }
                }
            }
            let mut txv = txj.clone();
            txv["hash"] = Value::String(h.to_uppercase());
            let mut b = xrpl_node::invariant_watch::Batch::default();
            xrpl_node::invariant_watch::check(&mut b, &state, seq as u32, &txv, &txf_i, &tc, fee);
            inv_checked += b.txs_checked;
            if let Some(want) = expect {
                planted += 1;
                let hit = b.receipts.iter().any(|r| r["check"].as_str() == Some(want) && r["tx"].as_str().is_some_and(|t| t.eq_ignore_ascii_case(h)));
                if hit {
                    caught += 1;
                } else {
                    eprintln!("PLANT MISSED #{seq} {} {tx_type}: {want} did not fire", &h[..12.min(h.len())]);
                }
            }
            for r in &b.receipts {
                inv_failed += 1;
                eprintln!(
                    "INVARIANT #{seq} {} {} {}: {}{} — {}",
                    r["tx"].as_str().unwrap_or("").chars().take(12).collect::<String>(),
                    r["type"].as_str().unwrap_or(""),
                    r["result"].as_str().unwrap_or(""),
                    r["check"].as_str().unwrap_or(""),
                    if r["crashed"].as_bool().unwrap_or(false) { " CRASHED" } else { "" },
                    r["why"].as_str().unwrap_or("")
                );
            }
        }
        // Independence 2.6 (DX_META=<s2 store>): this transaction's metadata from our engine's own changes,
        // byte for byte against mainnet's; a Batch outer's own, and each inner mainnet filed under it.
        if let Some(key) = meta_key.as_ref() {
            if let Some(theirs) = key.get(&h.to_uppercase()) {
                use xrpl_node::meta_check::{compare_bytes, encode, inner_meta, our_meta, tx_index};
                // The fixture's tx_json carries no "hash"; the live feed's does, and the AccountTxnID stamp reads
                // it (stamp_account_txn_id).
                let mut txf_m = txf.clone();
                if txf_m.fields.get("hash").is_none() {
                    txf_m.fields["hash"] = Value::String(h.to_uppercase());
                }
                let tc = xrpl_node::native_apply::native_apply_one_changes(&state, &txf_m, h, seq as u32);
                let mut check = |ours: Value, id: &str, theirs: &[u8]| -> Result<(), String> {
                    let b = encode(&ours)?;
                    let r = compare_bytes(&b, theirs);
                    our_meta_bytes.insert(id.to_uppercase(), b);
                    r
                };
                let r = check(our_meta(&tc, tx_index(theirs).unwrap_or(0)), h, theirs);
                meta_tally.add(&tx_type, r.is_ok());
                if let Err(d) = r {
                    eprintln!("META-DIFF #{seq} {} {tx_type}: {d}", &h[..12.min(h.len())]);
                }
                for inner in &tc.inners {
                    let Some(theirs) = key.get(&inner.id.to_uppercase()) else { continue };
                    // Filed under another outer (finding 417): not this outer's record.
                    let parent = xrpl_core::codec::decode::decode_transaction_binary(theirs).ok().and_then(|m| m["ParentBatchID"].as_str().map(str::to_uppercase));
                    if parent.as_deref() != Some(h.to_uppercase().as_str()) {
                        continue;
                    }
                    let r = check(inner_meta(inner, tx_index(theirs).unwrap_or(0), h), &inner.id, theirs);
                    meta_tally.add("BatchInner", r.is_ok());
                    if let Err(d) = r {
                        eprintln!("META-DIFF #{seq} {} BatchInner of {}: {d}", &inner.id[..12.min(inner.id.len())], &h[..12.min(h.len())]);
                    }
                }
            }
        }
        let (our_ter, mut mods) = native_apply_one(&state, &txf);
        if dx_armed {
            if let Ok(list) = std::env::var("DX_REPLAY_SET") {
                for v in list.split(',').map(str::trim).filter(|v| !v.is_empty()) {
                    std::env::remove_var(v);
                }
            }
        }
        // Thread every materially-changed write with this tx's hash + the
        // ledger seq (rippled ApplyStateTable). The meta's FinalFields never
        // carry PreviousTxn*, so the per-tx compares are unaffected and the
        // truth-overlay below preserves the stamps; DX_THREADCHECK verifies
        // them against the real post-state at fixture end.
        //
        // A Batch is threaded PER INNER: rippled applies each inner as its own
        // transaction, so the objects an inner touched carry the INNER's hash
        // and only the outer's own changes (its fee and sequence) carry the
        // outer's. `batch_inners` holds every inner id in RawTransactions
        // order; an inner the ledger never filed has an empty touched set, so
        // nothing is stamped with its hash. Drain the sets on EVERY Batch
        // outer, for the same staleness reason the per-inner results below are
        // drained unconditionally — the cell is cleared at do_apply entry, so
        // an outer that never got there would otherwise leave the PREVIOUS
        // batch's sets for the next reader.
        let inner_ids: &[String] =
            batch_inners.get(&h.to_uppercase()).map(Vec::as_slice).unwrap_or(&[]);
        let mut inner_touched = if tx_type == "Batch" {
            xrpl_ledger::tx::batch::take_inner_touched()
        } else {
            Vec::new()
        };
        // One set per ATTEMPTED inner, one id per inner: pad so the pairing
        // lines up. A vector LONGER than the ids means an id could not be
        // recomputed — stamp_batch_threading's own guard then stamps the outer
        // alone, and the TER guard below withholds the inner verdicts.
        if inner_touched.len() < inner_ids.len() {
            inner_touched.resize(inner_ids.len(), Vec::new());
        }
        if std::env::var("DX_BATCH").is_ok() && !inner_ids.is_empty() {
            for (i, t) in inner_touched.iter().enumerate() {
                let ks: Vec<String> = t
                    .iter()
                    .map(|x| {
                        let k = x.key();
                        let state_has = state.state_map.lookup(&k).is_some();
                        format!("{}{}{}", hex::encode_upper(&k.0[..4]), if mods.contains_key(&k) { "" } else { "~" }, if state_has { "" } else { "!" })
                    })
                    .collect();
                eprintln!("DX_BATCH {} touched[{i}] {}", &h[..12], ks.join(" "));
            }
        }
        if inner_ids.is_empty() {
            xrpl_ledger::ledger::threading::stamp_threading(
                &mut mods,
                &|k| state.state_map.lookup(k).map(|b| b.to_vec()),
                h,
                seq as u32,
            );
        } else {
            xrpl_ledger::ledger::threading::stamp_batch_threading(
                &mut mods,
                &|k| state.state_map.lookup(k).map(|b| b.to_vec()),
                h,
                seq as u32,
                inner_ids,
                &inner_touched,
            );
        }
        // The inners ran inside our do_apply; their per-inner results come back
        // through the ledger crate's thread-local, in the same order. Drained
        // on EVERY Batch outer for the staleness reason above. A mismatch is
        // the outer's DIVERGE-TER — ledger ENTRIES are what the SUMMARY
        // counts, one per attempted outer, so an inner never opens its own
        // line in the accounting.
        let inner_results = if tx_type == "Batch" {
            xrpl_ledger::tx::batch::take_inner_results()
        } else {
            Vec::new()
        };
        let mut inner_ter: Vec<String> = Vec::new();
        if inner_results.len() > inner_ids.len() {
            // One result per ATTEMPTED inner can never outnumber the inners
            // themselves: more results than ids means an id could not be
            // recomputed from the outer's RawTransactions, and then NO pairing
            // is trustworthy. So no per-inner comparison is made — but the
            // outer still DIVERGEs, so a withheld comparison cannot pass as a
            // MATCH. The receipt mirrors stamp_batch_threading's fallback line
            // (threading.rs:289-296), which the same disagreement triggers.
            eprintln!(
                "  BATCH-INNER {h}: {} inner ids vs {} results — inner verdicts withheld",
                inner_ids.len(),
                inner_results.len()
            );
            inner_ter.push(format!(
                "withheld:{}ids-vs-{}results",
                inner_ids.len(),
                inner_results.len()
            ));
        } else {
            // Paired BY ID: the fixture's `ter` for every inner it carries,
            // and "not applied" for the inners the ledger never filed — for
            // which any tes or tec of ours is the mismatch.
            let filed: HashMap<String, String> = inner_ids
                .iter()
                .filter(|id| filed_under(id))
                .filter_map(|id| {
                    let t = txmap.get(id.as_str())?["ter"].as_str()?;
                    Some((id.clone(), t.to_string()))
                })
                .collect();
            for (i, ih, want, mismatch) in
                xrpl_node::native_apply::pair_inner_verdicts(
                    inner_ids,
                    &inner_results,
                    &filed,
                    xrpl_node::native_apply::batch_all_or_nothing(txj),
                )
            {
                if mismatch {
                    let got = inner_results
                        .get(i)
                        .map(String::as_str)
                        .unwrap_or(xrpl_node::native_apply::INNER_NOT_ATTEMPTED);
                    eprintln!(
                        "  DIVERGE-TER {tx_type} {} INNER[{i}] {}   our_ter={got} net_ter={want}",
                        &h[..12.min(h.len())],
                        &ih[..12.min(ih.len())]
                    );
                    inner_ter.push(format!("{i}:{ih}:{got}!={want}"));
                }
            }
        }
        if std::env::var("DX_THREADCHECK").is_ok() || std::env::var("DX_BYTECHECK").is_ok() {
            for (k, ent) in mods.iter() {
                if !matches!(ent, SandboxEntry::Deleted) {
                    thread_touched_keys.insert(*k);
                } else {
                    thread_touched_keys.remove(k);
                }
            }
        }
        let mut our_mut: HashSet<(String, u8)> = native_mutset(&state, &mods)
            .into_iter()
            .filter(|(k, _)| !touched_only.contains(k))
            .collect();
        // A key one inner materially changed and a later inner changed BACK
        // nets to a no-op across the batch, so `native_mutset` drops it. But
        // each inner's own table records it (and threads it, finding 392), so
        // both inners' metadata carry it as modified, and the expected side
        // keeps any key a source materially changed. Ours must too: mainnet
        // #107541023 10094F0E, the bot's FLIP line 0 → 0.3909 → 0.
        for t in inner_touched.iter().flatten() {
            let k = t.key();
            if matches!(mods.get(&k), Some(SandboxEntry::Modified(_))) {
                let kh = hex::encode_upper(k.0);
                if !touched_only.contains(&kh) {
                    our_mut.insert((kh, 1));
                }
            }
        }
        // DX_DUMP=<hash prefix>: print the VALUES this tx wrote. The mutation
        // set compares keys only, so a value-level divergence (an offer
        // residual, a line balance) is otherwise invisible — quality is the
        // only value that leaks into a key, via the book page.
        if let Ok(want) = std::env::var("DX_DUMP") {
            if !want.is_empty() && h.starts_with(&want) {
                eprintln!("=== DX_DUMP {h} ({tx_type}) our_ter={our_ter}");
                let mut ks: Vec<_> = mods.iter().collect();
                ks.sort_by_key(|(k, _)| hex::encode_upper(k.0));
                for (k, ent) in ks {
                    let (kind, bytes) = match ent {
                        SandboxEntry::Created(b) => ("CREATED", Some(b)),
                        SandboxEntry::Modified(b) => ("MODIFIED", Some(b)),
                        SandboxEntry::Deleted => ("DELETED", None),
                    };
                    let body = bytes
                        .and_then(|b| serde_json::from_slice::<Value>(b).ok())
                        .map(|v| serde_json::to_string(&v).unwrap_or_default())
                        .unwrap_or_default();
                    eprintln!("  {} {kind} {}", hex::encode_upper(k.0), &body[..body.len().min(420)]);
                }
            }
        }
        // DX_VALCHECK=<rel-tol|1>: compare the VALUES we wrote against
        // mainnet's FinalFields, for every node BOTH sides mutated.
        //
        // The mutation set compares KEYS ONLY, so a value violation is
        // invisible to it however severe. #106146362 75511674AD58 wrote a book
        // maker's trust line to -0.35248615830377 — a non-issuer minting the
        // currency it was selling — and the probe reported that as nothing more
        // than "5 missing nodes". The keys it DID emit were all correct.
        //
        // Opt-in, and it changes no verdict: this reports, it does not judge.
        // The engine has been calibrated against key-level matching throughout,
        // so switching the verdict to values would surface an unknown backlog
        // all at once. Measure the backlog first.
        if std::env::var("DX_VALCHECK").is_ok() {
            // EXACT, because the target is BYTE PARITY. A validator serialises
            // the stored decimal into the SLE and hashes it: one digit apart is
            // a different state hash and a diverged node, however small the
            // number. There is no economically-negligible difference here.
            //
            // This replaced an f64 comparison against a 1e-12 tolerance, which
            // could not certify that. Measured 2026-08-11 on ten ledgers the
            // census called CLEAN: tightening to 1e-18 surfaced three real
            // 1-ulp differences it had been hiding (e.g. 0.1141930002244327 vs
            // ...26). And f64 cannot go tighter — a 16-digit IOU mantissa sits
            // at its 2.2e-16 noise floor, and above 2^53 drops it is blind
            // outright: `9007199254740993 == 9007199254740992` in f64, so a
            // one-drop error on a >9e9 XRP balance was structurally invisible.
            //
            // `DX_VALCHECK_MIN=<rel>` still filters by relative size, for
            // triage only — it never widens what counts as a difference.
            let triage: Option<f64> =
                std::env::var("DX_VALCHECK_MIN").ok().and_then(|s| s.parse().ok());
            /// The stored value as an exact canonical (negative, mantissa,
            /// exponent), trailing zeros stripped so mainnet's
            /// "1373308620221269e-4" and our "137330862022.1269" — the same
            /// number, different serialisations — compare EQUAL.
            fn canon(v: &Value) -> Option<(bool, u128, i32)> {
                let s = match v {
                    Value::String(s) => s.as_str(),
                    Value::Object(_) => v.get("value")?.as_str()?,
                    _ => return None,
                };
                let s = s.trim();
                let (neg, s) = match s.strip_prefix('-') {
                    Some(r) => (true, r),
                    None => (false, s.strip_prefix('+').unwrap_or(s)),
                };
                let (mant_str, exp10) = match s.find(['e', 'E']) {
                    Some(i) => (&s[..i], s[i + 1..].parse::<i32>().ok()?),
                    None => (s, 0),
                };
                let (int_part, frac) = match mant_str.find('.') {
                    Some(i) => (&mant_str[..i], &mant_str[i + 1..]),
                    None => (mant_str, ""),
                };
                let digits = format!("{int_part}{frac}");
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let mut mant: u128 = digits.parse().ok()?;
                if mant == 0 {
                    return Some((false, 0, 0));
                }
                let mut exp = exp10 - frac.len() as i32;
                // Canonicalise to STAmount precision. An IOU mantissa is
                // EXACTLY 16 significant digits, so that is the form the SLE
                // serialises and the state hash covers — comparing raw JSON
                // instead reports differences the ledger cannot even represent.
                //
                // Our sandbox carries `Me` values wider than that: measured
                // 2026-08-11, five of six raw-string differences on
                // supposedly-clean ledgers were ours holding 17-20 digits
                // where mainnet holds 16, e.g. 1908.0660169997755673 against
                // 1908.066016999776 — the SAME STAmount. Only
                // 0.1141930002244327 vs ...26 was a real one-ulp difference.
                const HI: u128 = 10_000_000_000_000_000; // 1e16
                while mant >= HI {
                    let (q, r) = (mant / 10, mant % 10);
                    // half-even, matching Number's default rounding
                    mant = if r > 5 || (r == 5 && q % 2 == 1) { q + 1 } else { q };
                    exp += 1;
                }
                while mant % 10 == 0 && mant > 0 {
                    mant /= 10;
                    exp += 1;
                }
                if mant == 0 {
                    return Some((false, 0, 0));
                }
                Some((neg, mant, exp))
            }
            fn shown(v: &Value) -> String {
                match v {
                    Value::String(s) => s.clone(),
                    Value::Object(_) => {
                        v.get("value").and_then(|x| x.as_str()).unwrap_or("?").to_string()
                    }
                    _ => "?".to_string(),
                }
            }
            let mut net_fields: HashMap<String, &Value> = HashMap::new();
            // The outer's nodes followed by its inners' (see `net_nodes`): for
            // a key several entries wrote, the LAST is the post-batch image.
            for n in net_nodes.iter().copied() {
                if let (Some(k), Some(f)) = (n[0].as_str(), n.get(2)) {
                    if f.is_object() {
                        net_fields.insert(k.to_string(), f);
                    }
                }
            }
            for (k, ent) in mods.iter() {
                let bytes = match ent {
                    SandboxEntry::Created(b) | SandboxEntry::Modified(b) => b,
                    SandboxEntry::Deleted => continue,
                };
                let key = hex::encode_upper(k.0);
                let Some(nf) = net_fields.get(&key).copied() else { continue };
                let Ok(ours) = serde_json::from_slice::<Value>(bytes) else { continue };
                let kind = ours.get("LedgerEntryType").and_then(|v| v.as_str()).unwrap_or("");
                // Only the value-bearing fields. Pointers and flags are already
                // covered by the key-level compare and by `canon_ptrs`.
                let fields: &[&str] = match kind {
                    "RippleState" | "AccountRoot" => &["Balance"],
                    "Offer" => &["TakerGets", "TakerPays"],
                    _ => continue,
                };
                for f in fields {
                    let (Some(a), Some(b)) = (canon(&ours[*f]), canon(&nf[*f])) else { continue };
                    if a == b {
                        continue;
                    }
                    if let Some(min) = triage {
                        // Relative size, computed only to FILTER the report.
                        let val = |(n, m, e): (bool, u128, i32)| {
                            let x = m as f64 * 10f64.powi(e);
                            if n { -x } else { x }
                        };
                        let (x, y) = (val(a), val(b));
                        let scale = x.abs().max(y.abs()).max(1e-30);
                        if (x - y).abs() / scale < min {
                            continue;
                        }
                    }
                    eprintln!(
                        "DX_VALCHECK {h} {tx_type} {key} {kind}.{f} ours={} net={}",
                        shown(&ours[*f]),
                        shown(nf.get(*f).unwrap_or(&Value::Null))
                    );
                }
            }
        }
        // ORACLE THREADING: after committing native's mods (which keeps
        // directory Indexes continuity — meta FinalFields OMIT the Indexes
        // array), overlay mainnet's actual post-state (meta NewFields /
        // FinalFields from the fixture) MERGED over the current bytes:
        // oracle wins per-field, fields the meta doesn't carry survive.
        // Plain-replace would wipe no-op-touched nodes (whose meta has no
        // FinalFields at all) down to empty shells. This bounds cascade
        // contamination: every field the meta records is corrected to truth
        // before the next tx.
        if fuzz.is_some() {
            // Keys this ledger deleted so far: the parent ledger still has
            // them and the fuzz provider must not resurrect them.
            for (k, ent) in mods.iter() {
                match ent {
                    SandboxEntry::Deleted => {
                        fuzz_deleted.insert(k.0);
                    }
                    _ => {
                        fuzz_deleted.remove(&k.0);
                    }
                }
            }
        }
        let _ = apply_modifications(&mut state, mods);
        {
            let mut overlay: HashMap<Hash256, SandboxEntry> = HashMap::new();
            // Inners included, in TransactionIndex order: a key several entries
            // wrote ends at the LAST one's image, and without the inners'
            // post-state the ledger would carry a MID-batch image into the next
            // transaction.
            for n in net_nodes.iter().copied() {
                let (Some(key), Some(kind)) = (n[0].as_str(), n[1].as_u64()) else { continue };
                let Ok(kb) = hex::decode(key) else { continue };
                if kb.len() != 32 { continue; }
                let mut k = [0u8; 32];
                k.copy_from_slice(&kb);
                let hk = Hash256(k);
                if kind == 2 {
                    overlay.insert(hk, SandboxEntry::Deleted);
                    continue;
                }
                let Some(post) = n.get(2).filter(|v| v.is_object()) else { continue };
                let mut post = post.clone();
                hexify_addresses(&mut post);
                let mut base: Value = state.state_map.lookup(&hk)
                    .and_then(|b| serde_json::from_slice(b).ok())
                    .unwrap_or_else(|| json!({}));
                if let (Some(bo), Some(po)) = (base.as_object_mut(), post.as_object()) {
                    for (fk, fv) in po {
                        bo.insert(fk.clone(), fv.clone());
                    }
                }
                if let Ok(bytes) = serde_json::to_vec(&base) {
                    overlay.insert(hk, SandboxEntry::Modified(bytes));
                }
            }
            let _ = apply_modifications(&mut state, overlay);
        }

        e.attempted += 1;
        let ter_ok = our_ter == net_ter && inner_ter.is_empty();
        let mut_ok = our_mut == net_mut;
        let verdict = if ter_ok && mut_ok {
            e.matched += 1; "MATCH"
        } else if !ter_ok {
            e.diverge_ter += 1; any_diverge = true; "DIVERGE-TER"
        } else {
            e.diverge_mut += 1; any_diverge = true; "DIVERGE-MUT"
        };
        // FULL keys: book directory pages of one book share a 48-hex prefix
        // (book_base || quality), so a truncated key cannot distinguish a
        // page-quality shift from a delete/create of the same page.
        // The cap is a DISPLAY limit, and at 8 it SATURATES — #106348756 reports
        // "missing: 8" for a 16-node gap, which reads as a count and is not one.
        // DX_KEYS raises it for an investigation; the default keeps gate output
        // byte-identical.
        let kcap: usize = std::env::var("DX_KEYS").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
        let missing: Vec<String> = net_mut.difference(&our_mut)
            .map(|(k, b)| format!("{k}:{b}")).take(kcap).collect();
        let extra: Vec<String> = our_mut.difference(&net_mut)
            .map(|(k, b)| format!("{k}:{b}")).take(kcap).collect();
        let mut row = json!({
            "hash": h, "type": tx_type, "verdict": verdict,
            "our_ter": our_ter, "net_ter": net_ter,
            "our_muts": our_mut.len(), "net_muts": net_mut.len(),
            "missing_in_ours": missing, "extra_in_ours": extra,
        });
        if !inner_ter.is_empty() {
            // Only ever present on a Batch outer whose inners disagreed, so
            // every existing row is byte-identical to what it was.
            row["inner_ter"] = json!(inner_ter);
        }
        per_tx.push(row);
    }

    // Report
    if want_json {
        let types: Vec<Value> = agg.iter().map(|(t, a)| json!({
            "type": t, "attempted": a.attempted, "matched": a.matched,
            "diverge_ter": a.diverge_ter, "diverge_mut": a.diverge_mut,
            "skip_stub": a.skip_stub, "skip_unsupported": a.skip_unsupported,
        })).collect();
        println!("{}", json!({"ledger_seq": seq, "per_type": types, "per_tx": per_tx}));
    } else {
        println!("\n=== native conformance for #{seq} ===");
        if std::env::var("DX_THREADCHECK").is_ok() {
            // Compare our stamped threading against the REAL post-state at
            // this ledger — the fixture metas cannot carry it, ledger_entry
            // can. Objects overwritten by later txs hold the LAST stamp, the
            // same object the state hash serializes.
            let (mut checked, mut mismatch) = (0u32, 0u32);
            for k in &thread_touched_keys {
                let Some(bytes) = state.state_map.lookup(k) else { continue };
                let Ok(ours) = serde_json::from_slice::<Value>(&bytes) else { continue };
                let (Some(oid), Some(oseq)) = (
                    ours.get("PreviousTxnID").and_then(|v| v.as_str()),
                    ours.get("PreviousTxnLgrSeq").and_then(|v| v.as_u64()),
                ) else { continue };
                let khex = hex::encode_upper(k.0);
                let Some(res) = rpc(&rpc_url, "ledger_entry",
                    json!({"index": &khex, "ledger_index": seq})) else { continue };
                let Some(node) = res.get("node") else { continue };
                let (nid, nseq) = (
                    node.get("PreviousTxnID").and_then(|v| v.as_str()).unwrap_or(""),
                    node.get("PreviousTxnLgrSeq").and_then(|v| v.as_u64()).unwrap_or(0),
                );
                checked += 1;
                if !oid.eq_ignore_ascii_case(nid) || oseq != nseq {
                    mismatch += 1;
                    println!("THREADCHECK-MISMATCH {khex} ours=({oid},{oseq}) net=({nid},{nseq})");
                }
            }
            println!("THREADCHECK checked={checked} mismatch={mismatch}");
        }
        if std::env::var("DX_BYTECHECK").is_ok() {
            // BYTE census: serialize every surviving touched node through the
            // canonical codec and compare against the real post-state blob
            // (`ledger_entry binary=true`). The prep pass re-SPELLS values the
            // engine stores in tolerated-but-noncanonical JSON forms (numeric
            // dir pointers, unpadded/decimal u64s, hex account ids) without
            // changing any value — so a mismatch here is REAL drift: a wrong
            // value, a missing or extra field, a wrong flag.
            let (mut checked, mut mismatch, mut encfail) = (0u32, 0u32, 0u32);
            for k in &thread_touched_keys {
                let Some(bytes) = state.state_map.lookup(k) else { continue };
                let Ok(mut ours) = serde_json::from_slice::<Value>(&bytes) else { continue };
                canon_for_encode(&mut ours);
                let khex = hex::encode_upper(k.0);
                let Some(res) = rpc(&rpc_url, "ledger_entry",
                    json!({"index": &khex, "ledger_index": seq, "binary": true})) else { continue };
                let Some(net_hex) = res.get("node_binary").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Ok(net) = hex::decode(net_hex) else { continue };
                checked += 1;
                if let Ok(want) = std::env::var("DX_BYTEDUMP") {
                    if !want.is_empty() && khex.starts_with(&want.to_uppercase()) {
                        println!("BYTEDUMP-OURS {khex} {}", serde_json::to_string(&ours).unwrap_or_default());
                        if let Some(nj) = rpc(&rpc_url, "ledger_entry",
                            json!({"index": &khex, "ledger_index": seq})).and_then(|r| r.get("node").cloned()) {
                            println!("BYTEDUMP-NET  {khex} {}", serde_json::to_string(&nj).unwrap_or_default());
                        }
                    }
                }
                match xrpl_core::codec::encode::encode_transaction_json(&ours, false) {
                    Err(e) => {
                        encfail += 1;
                        println!("BYTECHECK-ENCODE-FAIL {khex} {e:?}");
                    }
                    Ok(enc) => {
                        if enc != net {
                            mismatch += 1;
                            let ofs = enc
                                .iter()
                                .zip(net.iter())
                                .position(|(a, b)| a != b)
                                .unwrap_or_else(|| enc.len().min(net.len()));
                            let ctx = |b: &[u8]| {
                                let lo = ofs.saturating_sub(8);
                                let hi = (ofs + 24).min(b.len());
                                hex::encode_upper(&b[lo.min(b.len())..hi])
                            };
                            let ty = ours
                                .get("LedgerEntryType")
                                .and_then(|v| v.as_str())
                                .unwrap_or("?");
                            println!(
                                "BYTECHECK-MISMATCH {khex} ty={ty} ofs={ofs} ours_len={} net_len={} ours=..{} net=..{}",
                                enc.len(), net.len(), ctx(&enc), ctx(&net)
                            );
                        }
                    }
                }
            }
            println!("BYTECHECK checked={checked} mismatch={mismatch} encfail={encfail}");
        }
        let mut names: Vec<&String> = agg.keys().collect();
        names.sort();
        for t in names {
            let a = &agg[t];
            println!("  {:<22} attempted={:<3} MATCH={:<3} DIVERGE-TER={:<3} DIVERGE-MUT={:<3} stub={:<3} unsup={}",
                t, a.attempted, a.matched, a.diverge_ter, a.diverge_mut, a.skip_stub, a.skip_unsupported);
        }
        println!("  --- per-tx divergences ---");
        for r in &per_tx {
            let v = r["verdict"].as_str().unwrap_or("");
            if v.starts_with("DIVERGE") {
                // A Batch outer's divergence can live entirely in its inners:
                // without them the line reads DIVERGE-TER with our_ter ==
                // net_ter and explains nothing. Present only on such an outer,
                // so every other line is byte-identical.
                let inner = match r.get("inner_ter") {
                    Some(t) => format!(" inner_ter={t}"),
                    None => String::new(),
                };
                println!("  {} {} {}   our_ter={} net_ter={} our_muts={} net_muts={} missing={:?} extra={:?}{}",
                    v, r["type"].as_str().unwrap_or(""), &r["hash"].as_str().unwrap_or("")[..12],
                    r["our_ter"].as_str().unwrap_or(""), r["net_ter"].as_str().unwrap_or(""),
                    r["our_muts"], r["net_muts"], r["missing_in_ours"], r["extra_in_ours"], inner);
            }
        }
    }

    let total_attempted: u32 = agg.values().map(|a| a.attempted).sum();
    let total_matched: u32 = agg.values().map(|a| a.matched).sum();
    if fuzz.is_some() {
        let t = &fuzz_tally;
        eprintln!(
            "FUZZ SUMMARY: attempted={} agree={} TER={} MUT={} BYTE={} NOOP={} ffi_null={} skipped={} bundles={}",
            t.attempted, t.agree, t.ter_mm, t.mut_mm, t.byte_mm, t.noop, t.ffi_null, t.skipped, t.written.len()
        );
        for w in &t.written {
            eprintln!("  {w}");
        }
    }
    if inv_on {
        eprintln!("INVARIANTS SUMMARY: {inv_checked} txs checked by all 32 · {inv_failed} failures");
        if let Some(k) = plant.as_deref() {
            eprintln!("PLANT SUMMARY {k}: {planted} planted · {caught} caught");
        }
    }
    eprintln!("SUMMARY: {total_matched}/{total_attempted} attempted txs MATCH mainnet (native engine)");
    if let Some(key) = meta_key.as_ref() {
        eprintln!("{}", meta_tally.summary());
        match key.our_tree_matches(&our_meta_bytes) {
            Some(true) => eprintln!("TXTREE #{seq}: our transaction tree root == the header's ({} transactions, every record ours)", key.blobs.len()),
            Some(false) => eprintln!("TXTREE #{seq}: our transaction tree root DIFFERS from the header's"),
            None => eprintln!("TXTREE #{seq}: not built: {} of {} records are ours", our_meta_bytes.len(), key.blobs.len()),
        }
    }
    let failed = RPC_FAILED.load(std::sync::atomic::Ordering::Relaxed);
    let code = exit_code(total_attempted, failed, any_diverge);
    if code == 3 {
        eprintln!(
            "PROBE: HYDRATION-FAILED ({failed} fetch(es) failed after retries) \
             — verdict withheld, the pre-state is incomplete"
        );
    }
    code
}

/// The probe's exit code, in this order: 2 nothing was attempted; 3
/// HYDRATION-FAILED (a fetch failed, so the pre-state is incomplete and a
/// divergence proves nothing: the verdict is withheld); 1 a divergence; 0 clean.
fn exit_code(total_attempted: u32, failed: u64, any_diverge: bool) -> i32 {
    if total_attempted == 0 {
        2
    } else if failed > 0 {
        3
    } else if any_diverge {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod cache_key_tests {
    use super::cache_key;
    use serde_json::json;

    /// The RPC server must be part of the cache key. One dxcache directory is
    /// shared by every probe run on the box and they do not all talk to the
    /// same node — the scout hydrates from .39, re-probes of older finds must
    /// use s2. Serving one server's answer for the other's question corrupts
    /// PAGINATED calls in particular, because `account_objects` markers are
    /// issued by a server and meaningless to another.
    #[test]
    fn cache_key_separates_servers() {
        let params = json!({"account": "rAAA", "ledger_index": 1, "type": "nft_page"});
        assert_ne!(
            cache_key("https://s2.ripple.com:51234", "account_objects", &params),
            cache_key("http://192.0.2.10:5005", "account_objects", &params),
            "two servers must not share a cache entry",
        );
        // Same server, different marker, still distinct.
        let mut p2 = params.clone();
        p2["marker"] = json!("abc");
        assert_ne!(
            cache_key("https://s2.ripple.com:51234", "account_objects", &params),
            cache_key("https://s2.ripple.com:51234", "account_objects", &p2),
        );
    }
}

/// A JSON error that is not a deterministic negative is a FAILED fetch, never
/// "absent". #107541732: an error answer to the PLX/mXRP pool's
/// `ledger_entry {amm}` was read as "no pool", and the replay reported a
/// phantom tecPATH_DRY instead of HYDRATION-FAILED.
#[cfg(test)]
mod rpc_failure_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// `RPC_FAILED` and `DX_CACHE` are process-wide: these tests run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    /// A JSON-RPC server on 127.0.0.1. `answer(method, params)` is the `result`
    /// of each reply. Returns its url and the calls it received.
    fn mock(answer: impl Fn(&str, &Value) -> Value + Send + 'static) -> (String, Calls) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls: Calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; len];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let method = req["method"].as_str().unwrap_or("").to_string();
                let params = req["params"][0].clone();
                let result = answer(&method, &params);
                seen.lock().unwrap().push((method, params));
                let reply = serde_json::to_vec(&json!({"result": result})).unwrap();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = stream.write_all(&reply);
            }
        });
        (url, calls)
    }

    fn error(name: &str) -> Value {
        json!({"error": name, "status": "error"})
    }

    fn failed() -> u64 {
        RPC_FAILED.load(Ordering::Relaxed)
    }

    fn count(calls: &Calls, method: &str, amm: bool) -> usize {
        calls.lock().unwrap().iter().filter(|(m, p)| m == method && p.get("amm").is_some() == amm).count()
    }

    fn empty_state() -> LedgerState {
        LedgerState::new_unverified(LedgerHeader {
            sequence: 107541731, total_coins: 100_000_000_000_000_000, parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
            parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
        })
    }

    /// #107541732's first hop: PLX.rGLEg -> mXRP.rfmS3z.
    fn plx() -> Value {
        json!({"currency": "PLX", "issuer": "rGLEgQdktoN4Be5thhk6seg1HifGPBxY5Q"})
    }
    fn mxrp() -> Value {
        json!({"currency": "6D58525000000000000000000000000000000000", "issuer": "rfmS3zqrQrka8wVyhXifEeyTwe8AMz2Yhw"})
    }

    #[test]
    fn an_amm_lookup_answering_internal_withholds_the_verdict() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("DX_CACHE", "");
        let (url, calls) = mock(|method, params| match method {
            "ledger_entry" if params.get("amm").is_some() => error("internal"),
            "book_offers" => json!({"offers": []}),
            _ => error("entryNotFound"),
        });
        let before = failed();
        let mut seen = HashSet::new();
        load_book_pair(&mut empty_state(), &url, &plx(), &mxrp(), 107541731, &mut seen);
        assert_eq!(count(&calls, "ledger_entry", true), 3, "an unsettled answer is retried: 3 tries");
        assert_eq!(failed() - before, 1, "the pool lookup that never settled is a failed fetch");
        // Without the pool the replay reads the hop as dry and diverges; the verdict is withheld instead.
        assert_eq!(exit_code(108, failed() - before, true), 3, "HYDRATION-FAILED, not a divergence");
    }

    #[test]
    fn an_amm_lookup_answering_entry_not_found_still_reads_as_absent() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("DX_CACHE", "");
        let (url, calls) = mock(|method, params| match method {
            "ledger_entry" if params.get("amm").is_some() => error("entryNotFound"),
            "book_offers" => json!({"offers": []}),
            _ => error("entryNotFound"),
        });
        let before = failed();
        let mut seen = HashSet::new();
        load_book_pair(&mut empty_state(), &url, &plx(), &mxrp(), 107541731, &mut seen);
        assert_eq!(count(&calls, "ledger_entry", true), 1, "a deterministic negative settles at once");
        assert_eq!(failed() - before, 0, "no pool is an answer, not a failure");
        let r = rpc(&url, "ledger_entry", json!({"amm": {"asset": plx(), "asset2": mxrp()}, "ledger_index": 107541731}))
            .expect("entryNotFound comes back as an answer");
        assert_eq!(r["error"], "entryNotFound");
        assert!(r.get("node").is_none(), "absent: nothing to load");
        assert_eq!(failed() - before, 0);
        assert_eq!(exit_code(108, failed() - before, true), 1, "a divergence stays a divergence");
    }

    #[test]
    fn an_account_info_answering_internal_loads_the_root_by_ledger_entry() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("DX_CACHE", "");
        // s2's answer for the PLX/mXRP pool's account, every time.
        let addr = "rhgzn5joWe4BpQunGZVJypT1T3aCGus8FK";
        let id = decode_address(addr).unwrap();
        let key = keylet::account_root_key(&id);
        let khex = hex::encode_upper(key.0);
        let k = khex.clone();
        let (url, calls) = mock(move |method, params| match method {
            "account_info" => error("internal"),
            "ledger_entry" if params["index"] == k.as_str() => json!({"index": k, "node": {
                "LedgerEntryType": "AccountRoot", "Account": addr, "Balance": "1000000", "Flags": 26214400,
                "OwnerCount": 1, "Sequence": 0, "AMMID": "37248E8FAC32BC65A06AB49E8E1EF3E0C1F94A6BE8A75D4B1B7C9A9F9F0E8D21",
                "index": k}}),
            _ => error("entryNotFound"),
        });
        let before = failed();
        let mut st = empty_state();
        load_account(&mut st, &url, addr, 107541731);
        assert_eq!(count(&calls, "account_info", false), 3, "account_info is retried before the fallback");
        assert_eq!(count(&calls, "ledger_entry", false), 1, "then the root is read by its ledger index");
        assert_eq!(failed() - before, 0, "the fallback loaded it: nothing to count");
        let root: Value = state_root(&st, &key);
        assert_eq!(root["Account"], hex::encode(id), "load_account's format: Account in hex");
        assert_eq!(root["Balance"], "1000000");
        assert_eq!(root["Flags"], 26214400);
    }

    #[test]
    fn a_transient_error_is_retried_and_not_counted() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("DX_CACHE", "");
        let tries = Arc::new(AtomicUsize::new(0));
        let t = tries.clone();
        let (url, _calls) = mock(move |method, _| {
            if method == "account_info" && t.fetch_add(1, Ordering::SeqCst) == 0 {
                error("tooBusy")
            } else {
                json!({"account_data": {"Account": "rGLEgQdktoN4Be5thhk6seg1HifGPBxY5Q", "Balance": "5"}})
            }
        });
        let before = failed();
        let r = rpc(&url, "account_info", json!({"account": "rGLEgQdktoN4Be5thhk6seg1HifGPBxY5Q", "ledger_index": 1}));
        assert_eq!(r.and_then(|v| v["account_data"]["Balance"].as_str().map(str::to_string)).as_deref(), Some("5"));
        assert_eq!(tries.load(Ordering::SeqCst), 2, "the second try settled");
        assert_eq!(failed() - before, 0);
    }

    fn state_root(st: &LedgerState, key: &Hash256) -> Value {
        let bytes = st.state_map.lookup(key).expect("the AccountRoot was loaded");
        serde_json::from_slice(&bytes).unwrap()
    }
}
