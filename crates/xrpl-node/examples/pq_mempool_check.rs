//! The engine's mempool check (`mempool::validate_transaction`, feature `pq`) on transactions a live `xrpld` network is
//! judging, against that network's state at that moment (test branch `pq/algorithms`).
//!
//! The mempool resolves account references (`F1`), prices a `SetManifest` envelope and reads the amendments from the
//! state the engine holds: `live_viewer` gives it the engine's RocksDB, which follows mainnet only. This tool gives it
//! another network's state instead, read over that network's admin JSON-RPC:
//! - **state**: every key the mempool asks for (`pq::set_state_reader`) is read with `ledger_entry {"index", "binary":
//!   true}` from the ledger named for the check, and handed over as the entry's binary bytes, exactly what the
//!   RocksDB reader hands over. An entry the ledger does not hold is "not found", as in RocksDB;
//! - **amendments**: the ledger's `Amendments` object is read (JSON) and given to `amendment_guard::observe`, as the
//!   native shadow gives it the object of each ledger it reads; so `Quantum`, `QuantumUOV`, `QuantumFalcon` and
//!   `OnChainManifests` are on exactly when that ledger enables them. No `XRPL_FEATURE_*` variable may be set (each
//!   would force its amendment on), and the tool refuses to start if one is;
//! - **the network**: `pq::set_network_id` from `--network-id` (else the server's `network_id`), and the profile from
//!   `--profile alphanet|quantum` (`pq::force_profile`) or `XRPL_PQ_PROFILE`. A private network of AlphaNet's code runs
//!   under its own ID (24199 here), which names no profile, so the drill says it explicitly.
//!
//! - **the numbering** (since 2026-12-09, the SDK's codec): the profile's (`xrpl_node::numbering::active`: AlphaNet's
//!   `server_definitions` under `--profile alphanet`, the develop definitions under `quantum`), or with `--definitions
//!   server` the node's own `server_definitions` answer (hash-checked), or `--definitions <file>` one saved. A private
//!   network of `xrplf/alphanet-uov-falcon` alone has fewer fields than AlphaNet's composed build: with its own answer
//!   the mempool knows exactly the fields that xrpld knows. The header line names the numbering and its hash.
//!
//! Nothing else differs from the mempool's own path: `validate_transaction` reads through `pq::read_state` as it does
//! in `live_viewer`. The tool submits nothing and changes nothing; it only reads, from 127.0.0.1 or wherever `--rpc`
//! points.
//!
//! Since 2026-12-09 the mempool also runs xrpld's multi-signature, role-signature and batch-signature checks, the
//! preflight subset and the preclaim subset (the account, a used sequence, the fee floor at the base load, the
//! balance): they read the same state and the same `Amendments` object, so nothing else changes here. The mempool's own
//! fee cap (a local policy, 10 XRP unless `XRPL_MEMPOOL_MAX_FEE_DROPS` says otherwise) can be set with
//! `--max-fee-drops <drops|off>`; the header line says which cap the run used.
//!
//! Input: one JSON object per line on stdin, `{"id": "<label>", "blob": "<hex>", "ledgers": ["validated", "current"]}`
//! (`ledgers` optional, default `["validated"]`; `"validated"` is the newest validated ledger, the closest thing to the
//! state the engine holds; `"current"` is xrpld's open ledger, which the engine does not have, recorded only to show
//! what an open ledger would change; a number names that ledger). Output: one JSON object per line on stdout, with the
//! verdict per ledger and every state read the mempool made. `--blob <hex>` checks one blob and exits.
//!
//! `--in-flight on` (L9, `docs/post-quantum/open-ledger-2026-12-15.md`): a transaction judged Valid or Held against the
//! validated ledger is kept as in flight until a validated ledger settles it, and later checks against a validated
//! ledger say when one of them changes what they read ("in_flight_note"). `--in-flight overlay` (L10b): also the
//! signing-authority check on the validated state plus the in-flight changes to who may sign, and (§10) the confidential
//! predictions on the entries the pending transactions leave. `--overlay-entries on` adds those entries to each check
//! against a validated ledger ("overlay_entries": the bytes, who wrote them, why one is unclear), for a drill to compare
//! with xrpld's open ledger. `--firewall-next on`: judge firewalls by the two branches XRPLF has published and AlphaNet does
//! not run yet (`docs/post-quantum/firewall-and-delegates-2026-12-23.md` §5).
//!
//!   cargo build -p xrpl-node --features pq --example pq_mempool_check
//!   pq_mempool_check --rpc http://127.0.0.1:15921 --network-id 24199 --profile alphanet < requests.jsonl

use std::io::{BufRead, Write};
use std::sync::Mutex;

use serde_json::{json, Value};
use xrpl_node::mempool::{Prediction, ValidationResult};
use xrpl_node::{amendment_guard, pq};

/// The `Amendments` object's ledger key (`keylet::amendments`, SHA-512Half of `00 66`).
const AMENDMENTS_KEY: &str = "7DB0788C020F02780A673DC74757F23823FA3014C1866E72CC4CD8B226CD6EF4";

/// `--overlay-entries on`.
static OVERLAY_ENTRIES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The amendments the drill reports by name (their IDs are SHA-512Half of the name).
const NAMES: [&str; 18] = [
    "ConfidentialTransfer",
    "ConfidentialTransferLattice",
    "ConfidentialMPTKeyRotation",
    "MPTokensV1",
    "Credentials",
    "Passkey",
    "Quantum",
    "QuantumUOV",
    "QuantumFalcon",
    "QuantumMLDSA65",
    "QuantumSphincs",
    "QuantumShrincs",
    "OnChainManifests",
    "BatchV1_1",
    "fixBatchV1_2",
    "fixCleanup3_4_0",
    "Sponsor",
    "WitnessSeparation",
];

/// The ledger the current check reads ("validated" resolved to its number, or "current"), and what it read.
static LEDGER: Mutex<String> = Mutex::new(String::new());
static READS: Mutex<Vec<Value>> = Mutex::new(Vec::new());

struct Rpc {
    url: String,
    client: reqwest::blocking::Client,
}

impl Rpc {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let body = json!({"method": method, "params": [params]});
        let answer: Value = self
            .client
            .post(&self.url)
            .json(&body)
            .send()
            .and_then(|r| r.json())
            .map_err(|e| format!("{method}: {e}"))?;
        Ok(answer.get("result").cloned().unwrap_or(answer))
    }

    /// An entry's binary bytes in `ledger`, None when the ledger holds none (or the answer is not one).
    fn entry_binary(&self, key: &str, ledger: &str) -> Result<Option<Vec<u8>>, String> {
        let r = self.call("ledger_entry", json!({"index": key, "binary": true, "ledger_index": ledger_param(ledger)}))?;
        if r.get("error").and_then(Value::as_str) == Some("entryNotFound") {
            return Ok(None);
        }
        match r.get("node_binary").and_then(Value::as_str) {
            Some(h) => hex::decode(h).map(Some).map_err(|e| format!("node_binary: {e}")),
            None => Err(format!("ledger_entry {key} in {ledger}: {}", short(&r))),
        }
    }
}

fn short(v: &Value) -> String {
    let s = v.to_string();
    s.chars().take(300).collect()
}

/// A ledger named as JSON-RPC takes it: a number, or "current"/"validated"/"closed".
fn ledger_param(ledger: &str) -> Value {
    ledger.parse::<u64>().map_or_else(|_| json!(ledger), |n| json!(n))
}

fn verdict(r: &ValidationResult) -> (&'static str, String) {
    match r {
        ValidationResult::Valid => ("Valid", String::new()),
        ValidationResult::Invalid(why) => ("Invalid", why.clone()),
        ValidationResult::Held(why) => ("Held", why.clone()),
    }
}

/// One check of `blob` against `spec` ("validated", "current" or a number).
fn check(rpc: &Rpc, blob: &[u8], spec: &str) -> Result<Value, String> {
    // Pin the ledger first, so every read of this check sees one state.
    let ledger = match spec {
        "validated" | "closed" => {
            let r = rpc.call("ledger", json!({"ledger_index": spec}))?;
            let n = r
                .get("ledger_index")
                .or_else(|| r.pointer("/ledger/ledger_index"))
                .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .ok_or_else(|| format!("no {spec} ledger: {}", short(&r)))?;
            n.to_string()
        }
        other => other.to_string(),
    };
    let ledger_seq: u32 = match ledger.parse() {
        Ok(n) => n,
        Err(_) => rpc
            .call("ledger_current", json!({}))?
            .get("ledger_current_index")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0),
    };
    // The ledger's amendments, as the native shadow observes them (an empty object when it has none).
    let amendments = rpc.call("ledger_entry", json!({"index": AMENDMENTS_KEY, "ledger_index": ledger_param(&ledger)}))?;
    let node = amendments.get("node").cloned().unwrap_or_else(|| json!({"Amendments": []}));
    let sle = serde_json::to_vec(&node).map_err(|e| e.to_string())?;
    amendment_guard::observe(ledger_seq, Some(&sle));
    let enabled: Vec<String> = amendment_guard::enabled().map(|(_, ids)| ids.iter().map(hex::encode_upper).collect()).unwrap_or_default();
    let named: serde_json::Map<String, Value> = NAMES
        .iter()
        .map(|n| (n.to_string(), json!(enabled.contains(&amendment_guard::amendment_id(n)))))
        .collect();

    // L7: the parent close time of the ledger the transaction would apply in, for a credential's Expiration: a closed
    // ledger's close_time (the next ledger's parent), the open ledger's parent_close_time.
    let header = rpc.call("ledger", json!({"ledger_index": ledger_param(&ledger)}))?;
    let closed = header.pointer("/ledger/closed").and_then(Value::as_bool).unwrap_or(false);
    let close_time = header
        .pointer(if closed { "/ledger/close_time" } else { "/ledger/parent_close_time" })
        .and_then(Value::as_u64)
        .and_then(|t| u32::try_from(t).ok());
    xrpl_node::mempool::set_parent_close_time(close_time);
    *LEDGER.lock().unwrap_or_else(|e| e.into_inner()) = ledger.clone();
    // L9 (`--in-flight on`): what this tool judged and kept that no validated ledger holds yet. A closed ledger settles
    // what it applied, and a check against it consults the rest; xrpld's open ledger already holds them, so a check
    // against it does not.
    xrpl_node::mempool::set_in_flight_considered(closed);
    if closed {
        xrpl_node::mempool::prune_in_flight(ledger_seq, &xrpl_node::mempool::context::read_state);
    }
    let in_flight = xrpl_node::mempool::in_flight_count();
    READS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // With the predicted result (Lether L2): what the engine says xrpld will apply to a confidential transaction it
    // calls Valid ("code"), or why it cannot say ("unknown"); null for any other.
    // Since L4 the prediction verifies a lattice proof; "verify_us" is that verification's time, measured inside the
    // check (null when none was made). The first one in a process also builds the relation's tables.
    let timing_before = xrpl_node::mempool::lattice_verify_timing();
    let (result, hash, fields, predicted) =
        xrpl_node::mempool::validate_transaction_predicted(blob, &xrpl_node::mempool::context::read_state);
    let timing = xrpl_node::mempool::lattice_verify_timing();
    let verify_us = (timing.count > timing_before.count).then(|| timing.last_ns / 1000);
    let reads = std::mem::take(&mut *READS.lock().unwrap_or_else(|e| e.into_inner()));
    let (name, reason) = verdict(&result);
    let note = xrpl_node::mempool::in_flight_note();
    let mut overlay = Vec::new();
    if OVERLAY_ENTRIES.load(std::sync::atomic::Ordering::Relaxed) {
        let keys: std::collections::BTreeSet<&str> = reads.iter().filter_map(|r| r["key"].as_str()).collect();
        for k in keys {
            let Some(key) = hex::decode(k).ok().and_then(|b| <[u8; 32]>::try_from(b).ok()) else { continue };
            if let Some(o) = xrpl_node::mempool::overlay_entry(&key, &xrpl_node::mempool::context::read_state) {
                overlay.push(json!({"key": k, "bytes": o.bytes.map(hex::encode_upper), "by": o.by, "unclear": o.unclear}));
            }
        }
    }
    let mut out = json!({
        "ledger": spec,
        "ledger_index": ledger_seq,
        "amendments": named,
        "engine_flags": {
            "quantum": pq::quantum_enabled(),
            "quantum_uov": pq::quantum_uov_enabled(),
            "quantum_falcon": pq::quantum_falcon_enabled(),
            "quantum_mldsa65": pq::quantum_mldsa65_enabled(),
            "quantum_sphincs": pq::quantum_sphincs_enabled(),
            "quantum_shrincs": pq::quantum_shrincs_enabled(),
            "on_chain_manifests": pq::on_chain_manifests_enabled(),
        },
        "verdict": name,
        "reason": reason,
        "hash": hex::encode_upper(hash.0),
        "fields": fields.map(|f| json!({"account": f.account, "fee": f.fee, "sequence": f.sequence,
                                         "last_ledger_seq": f.last_ledger_seq})),
        "state_reads": reads,
        "predicted": match predicted {
            Prediction::None => Value::Null,
            Prediction::Code(c) => json!({"code": c}),
            Prediction::Unknown(w) => json!({"unknown": w}),
        },
        "verify_us": verify_us,
        "parent_close_time": close_time,
        // L8: why the signing-authority check (`--signing-authority on`) could not decide, when it could not.
        "authority_note": xrpl_node::mempool::authority_note(),
        // L9: how many transactions were in flight, and the one this check's verdict or prediction names.
        "in_flight": in_flight,
        "in_flight_note": note,
        // AlphaNet c755b98: the image IDs the receipt checks used (XRPLF's unless a lab build was given its own).
        "receipt_image_ids": {
            "recover": hex::encode_upper(xrpl_node::mempool::image_ids().0),
            "migrate": hex::encode_upper(xrpl_node::mempool::image_ids().1),
            "xrplf": xrpl_node::mempool::image_ids().2,
        },
    });
    if OVERLAY_ENTRIES.load(std::sync::atomic::Ordering::Relaxed) {
        out["overlay_entries"] = json!(overlay);
    }
    Ok(out)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut rpc_url = "http://127.0.0.1:15921".to_string();
    let (mut network_id, mut profile, mut one, mut definitions) = (None, None, None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().cloned().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--rpc" => rpc_url = value(),
            "--network-id" => network_id = Some(value().parse::<u32>().unwrap_or_else(|e| die(&e.to_string()))),
            "--profile" => profile = Some(value()),
            "--blob" => one = Some(value()),
            "--definitions" => definitions = Some(value()),
            // L8: who may sign (xrpld's checkSingleSign / checkMultiSign); off unless asked for.
            "--signing-authority" => match value().as_str() {
                "on" => xrpl_node::mempool::set_signing_authority(true),
                "off" => xrpl_node::mempool::set_signing_authority(false),
                v => die(&format!("--signing-authority is on or off, got {v}")),
            },
            // What XRPLF has published of the Firewall and AlphaNet does not run yet (`authority/firewall.rs`).
            "--firewall-next" => match value().as_str() {
                "on" => xrpl_node::mempool::set_firewall_next(true),
                "off" => xrpl_node::mempool::set_firewall_next(false),
                v => die(&format!("--firewall-next is on or off, got {v}")),
            },
            // L9: note what was judged and kept until a validated ledger settles it; off unless asked for.
            // L10b: `overlay`: the record, and the signing-authority check on its in-flight changes to who may sign.
            "--in-flight" => match value().as_str() {
                "on" => xrpl_node::mempool::set_in_flight(true),
                "off" => xrpl_node::mempool::set_in_flight(false),
                "overlay" => {
                    xrpl_node::mempool::set_in_flight(true);
                    xrpl_node::mempool::set_in_flight_overlay(true);
                }
                v => die(&format!("--in-flight is on, off or overlay, got {v}")),
            },
            "--overlay-entries" => match value().as_str() {
                v @ ("on" | "off") => OVERLAY_ENTRIES.store(v == "on", std::sync::atomic::Ordering::Relaxed),
                v => die(&format!("--overlay-entries is on or off, got {v}")),
            },
            "--max-fee-drops" => {
                let v = value();
                xrpl_node::mempool::context::set_max_fee_drops(Some(if v == "off" {
                    None
                } else {
                    Some(v.parse::<u64>().unwrap_or_else(|e| die(&format!("--max-fee-drops: {e}"))))
                }));
            }
            // LAB ONLY (feature `lab-image-ids`, never in a normal build): `<recover hex>,<migrate hex>`, the image IDs of
            // a lab server's own guests; `-` keeps XRPLF's for that one.
            #[cfg(feature = "lab-image-ids")]
            "--lab-image-ids" => {
                let v = value();
                let id = |h: &str| -> Option<[u8; 32]> {
                    (h != "-").then(|| {
                        hex::decode(h).ok().and_then(|b| b.try_into().ok()).unwrap_or_else(|| die("--lab-image-ids: 64 hex digits each"))
                    })
                };
                let (r, m) = v.split_once(',').unwrap_or_else(|| die("--lab-image-ids <recover hex>,<migrate hex>"));
                xrpl_node::mempool::set_lab_image_ids(id(r), id(m));
            }
            other => die(&format!("unknown argument {other}")),
        }
    }
    for v in [
        "XRPL_FEATURE_QUANTUM",
        "XRPL_FEATURE_QUANTUM_UOV",
        "XRPL_FEATURE_QUANTUM_FALCON",
        "XRPL_FEATURE_QUANTUM_MLDSA65",
        "XRPL_FEATURE_QUANTUM_SPHINCS",
        "XRPL_FEATURE_QUANTUM_SHRINCS",
        "XRPL_FEATURE_ON_CHAIN_MANIFESTS",
    ] {
        if std::env::var_os(v).is_some() {
            die(&format!("{v} is set: it would force its amendment on; the ledger's Amendments object decides here"));
        }
    }
    match profile.as_deref() {
        Some("alphanet") => pq::force_profile(Some(pq::Profile::AlphaNet)),
        Some("quantum") => pq::force_profile(Some(pq::Profile::Quantum)),
        Some(other) => die(&format!("--profile is alphanet or quantum, got {other}")),
        None => {}
    }
    let rpc = Rpc {
        url: rpc_url,
        client: reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|e| die(&e.to_string())),
    };
    let server = rpc.call("server_info", json!({})).unwrap_or_else(|e| die(&e));
    let info = server.get("info").cloned().unwrap_or_default();
    let network_id = network_id.unwrap_or_else(|| info.get("network_id").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0));
    pq::set_network_id(network_id);
    match definitions.as_deref() {
        Some("server") => {
            let answer = rpc.call("server_definitions", json!({})).unwrap_or_else(|e| die(&e));
            let defs = xrpl_core::codec::definitions::Definitions::from_server_definitions(&answer)
                .unwrap_or_else(|e| die(&format!("the node's server_definitions: {e}")));
            xrpl_node::numbering::set(Some(defs));
        }
        Some(path) => {
            xrpl_node::numbering::set(Some(xrpl_node::numbering::from_server_definitions_file(path).unwrap_or_else(|e| die(&e))));
        }
        None => {}
    }
    let numbering = xrpl_node::numbering::active();

    // The mempool's state reader: the ledger this check pinned, over RPC, every read recorded.
    let reader = Rpc { url: rpc.url.clone(), client: rpc.client.clone() };
    pq::set_state_reader(Some(Box::new(move |key: &[u8; 32]| {
        let ledger = LEDGER.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let k = hex::encode_upper(key);
        let got = reader.entry_binary(&k, &ledger);
        let entry_type = got.as_ref().ok().and_then(|b| b.as_ref()).and_then(|b| match b.as_slice() {
            [0x11, x, y, ..] => Some(format!("{:04X}", u16::from_be_bytes([*x, *y]))),
            _ => None,
        });
        READS.lock().unwrap_or_else(|e| e.into_inner()).push(json!({
            "key": k,
            "found": matches!(got, Ok(Some(_))),
            "entry_type": entry_type,
            "bytes": got.as_ref().ok().and_then(|b| b.as_ref()).map(Vec::len),
            "error": got.as_ref().err(),
        }));
        got.ok().flatten()
    })));

    let header = json!({
        "tool": "pq_mempool_check",
        "profile": format!("{:?}", pq::profile()),
        "network_id": network_id,
        "server": info.get("build_version"),
        "fee_cap_drops": xrpl_node::mempool::context::max_fee_drops(),
        "numbering": {"name": numbering.name(), "hash": numbering.hash(), "profile": format!("{:?}", numbering.profile()),
                      "from": definitions.as_deref().unwrap_or("the profile")},
    });
    eprintln!("{header}");
    let run = |id: Value, blob_hex: &str, ledgers: Vec<String>| -> Value {
        let blob = match hex::decode(blob_hex.trim()) {
            Ok(b) => b,
            Err(e) => return json!({"id": id, "error": format!("blob: {e}")}),
        };
        let checks: Vec<Value> = ledgers
            .iter()
            .map(|l| check(&rpc, &blob, l).unwrap_or_else(|e| json!({"ledger": l, "error": e})))
            .collect();
        // L9: a transaction judged Valid or Held against the validated ledger is in flight from now on.
        let kept = checks
            .iter()
            .any(|c| c["ledger"] == "validated" && matches!(c["verdict"].as_str(), Some("Valid" | "Held")));
        let noted = kept && xrpl_node::mempool::note_in_flight(&blob);
        json!({"id": id, "profile": format!("{:?}", pq::profile()), "network_id": pq::network_id(), "checks": checks,
               "in_flight_noted": noted})
    };
    if let Some(b) = one {
        println!("{}", run(Value::Null, &b, vec!["validated".into()]));
        return;
    }
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.unwrap_or_else(|e| die(&e.to_string()));
        if line.trim().is_empty() {
            continue;
        }
        let answer = match serde_json::from_str::<Value>(&line) {
            Ok(req) => {
                let ledgers = req
                    .get("ledgers")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned).or_else(|| v.as_u64().map(|n| n.to_string()))).collect())
                    .unwrap_or_else(|| vec!["validated".to_string()]);
                run(req.get("id").cloned().unwrap_or(Value::Null), req.get("blob").and_then(Value::as_str).unwrap_or(""), ledgers)
            }
            Err(e) => json!({"error": format!("request: {e}")}),
        };
        let _ = writeln!(out, "{answer}");
        let _ = out.flush();
    }
}

fn die(msg: &str) -> ! {
    eprintln!("pq_mempool_check: {msg}");
    std::process::exit(2)
}
