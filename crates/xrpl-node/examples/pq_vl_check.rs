//! The engine's validator-list check (`unl_verify`, feature `pq`) on list documents as a site serves them (`vl.json`,
//! version 1), in the order a node reads them (GAP A, `docs/post-quantum/publisher-keys-2026-12-17.md`).
//!
//! For each document, in order:
//! - `unl_verify::verify_vl_at` under the profile and the key-type amendments given here, at `--now`, with `--pin` (the
//!   node's `[validator_list_keys]`): the publisher's manifest (both signatures), the blob's signature by the
//!   manifest's signing key, the expiration, each listed validator;
//! - then, for a list that verified, the fetcher's sequence gate for its publisher (`unl_verify::sequence_acceptable`,
//!   as `unl_fetch` applies it): a sequence below the last good one is refused.
//!
//! Each verdict is also given in xrpld's word for it (`ValidatorList::verify`, `ValidatorList.cpp:1620-1717` of xrpld
//! 5f17c29): `accepted`, `invalid`, `untrusted` (not a pinned publisher), `expired` or `stale`. The engine's own
//! reason is kept beside it.
//!
//! ```text
//! pq_vl_check [--profile alphanet|quantum] [--key-types on|off] [--quantum on|off] [--quantum-falcon on|off]
//!             [--quantum-uov on|off] [--quantum-shrincs on|off] [--quantum-sphincs on|off]
//!             [--quantum-mldsa65 on|off] [--pin HEX[,HEX...]] [--now RIPPLE_SECONDS]
//!             [--last-good HEX=SEQUENCE ...] FILE...
//! ```
//! - `--profile`: default `alphanet`.
//! - `--key-types`: all six key-type amendments at once, as a node's `[features]` would set them (default `on`); each
//!   of the six may then be set apart.
//! - `--pin`: default none (any publisher). `--now`: default the clock.
//! - `--last-good`: a publisher's last good sequence before the first document, as the fetcher would hold it.
//!
//! Prints one JSON object: the switches, the pin, `now`, and one verdict per document. It reads files and nothing
//! else: no network, no state.

use std::collections::HashMap;

use serde_json::{json, Value};
use xrpl_node::{pq, unl_verify};

/// Seconds between the Unix and Ripple epochs (2000-01-01).
const RIPPLE_EPOCH: u64 = 946_684_800;

/// The six key-type amendments, as a node's `[features]` (or its validated ledger) sets them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Switches {
    quantum: bool,
    falcon: bool,
    uov: bool,
    shrincs: bool,
    sphincs: bool,
    mldsa65: bool,
}

impl Switches {
    fn all(on: bool) -> Self {
        Switches { quantum: on, falcon: on, uov: on, shrincs: on, sphincs: on, mldsa65: on }
    }

    /// Force the engine's switches to these (process-wide).
    fn apply(&self) {
        pq::force_quantum(Some(self.quantum));
        pq::force_quantum_falcon(Some(self.falcon));
        pq::force_quantum_uov(Some(self.uov));
        pq::force_quantum_shrincs(Some(self.shrincs));
        pq::force_quantum_sphincs(Some(self.sphincs));
        pq::force_quantum_mldsa65(Some(self.mldsa65));
    }

    fn to_json(self) -> Value {
        json!({"Quantum": self.quantum, "QuantumFalcon": self.falcon, "QuantumUOV": self.uov,
               "QuantumShrincs": self.shrincs, "QuantumSphincs": self.sphincs, "QuantumMLDSA65": self.mldsa65})
    }
}

/// The command line, read.
#[derive(Debug, PartialEq)]
struct Options {
    profile: pq::Profile,
    switches: Switches,
    pin: Option<String>,
    now: Option<u64>,
    last_good: Vec<(String, u64)>,
    files: Vec<String>,
}

fn on_off(flag: &str, v: &str) -> Result<bool, String> {
    match v {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(format!("{flag} is on or off, not {other}")),
    }
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut profile = pq::Profile::AlphaNet;
    let mut all = true;
    let mut one: Vec<(String, bool)> = Vec::new();
    let (mut pin, mut now, mut last_good, mut files) = (None, None, Vec::new(), Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().cloned().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--profile" => {
                profile = match value()?.as_str() {
                    "alphanet" => pq::Profile::AlphaNet,
                    "quantum" => pq::Profile::Quantum,
                    other => return Err(format!("--profile is alphanet or quantum, not {other}")),
                }
            }
            "--key-types" => all = on_off(a, &value()?)?,
            "--quantum" | "--quantum-falcon" | "--quantum-uov" | "--quantum-shrincs" | "--quantum-sphincs"
            | "--quantum-mldsa65" => {
                let v = on_off(a, &value()?)?;
                one.push((a.clone(), v));
            }
            "--pin" => pin = Some(value()?),
            "--now" => now = Some(value()?.parse::<u64>().map_err(|e| format!("--now: {e}"))?),
            "--last-good" => {
                let v = value()?;
                let (key, seq) = v.split_once('=').ok_or("--last-good is HEX=SEQUENCE")?;
                let seq = seq.parse::<u64>().map_err(|e| format!("--last-good: {e}"))?;
                last_good.push((key.to_uppercase(), seq));
            }
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}")),
            file => files.push(file.to_string()),
        }
    }
    let mut switches = Switches::all(all);
    for (flag, v) in one {
        match flag.as_str() {
            "--quantum" => switches.quantum = v,
            "--quantum-falcon" => switches.falcon = v,
            "--quantum-uov" => switches.uov = v,
            "--quantum-shrincs" => switches.shrincs = v,
            "--quantum-sphincs" => switches.sphincs = v,
            _ => switches.mldsa65 = v,
        }
    }
    if files.is_empty() {
        return Err("no list document given".into());
    }
    Ok(Options { profile, switches, pin, now, last_good, files })
}

/// A key's type, by its length and first byte as xrpld's `publicKeyType` reads it.
fn algo_name(key: &[u8]) -> &'static str {
    match (key.len(), key.first().copied()) {
        (33, Some(0x02 | 0x03)) => "secp256k1",
        (33, Some(0xED)) => "ed25519",
        (33, Some(0xF5)) => "slh-dsa-sha2-128s",
        (33, Some(0xF2)) => "uov (F2 reference)",
        (1312, _) => "ml-dsa-44",
        (897, Some(0x09)) => "falcon-512",
        (49, Some(0xF7)) => "shrincs",
        (1952, _) => "ml-dsa-65",
        _ => "unknown",
    }
}

/// xrpld's word for an error of `verify_vl_at`.
fn word_of(error: &str) -> &'static str {
    if error.contains("does not match pinned key") {
        "untrusted"
    } else if error.contains("list expired") {
        "expired"
    } else {
        "invalid"
    }
}

/// The verdict on one document; `last_good` is the fetcher's gate, per publisher.
fn verdict(body: &Value, pin: Option<&str>, now: u64, last_good: &mut HashMap<String, u64>) -> Value {
    let publisher = body.get("public_key").and_then(Value::as_str).unwrap_or("").to_uppercase();
    let algo = hex::decode(&publisher).map_or("unknown", |k| algo_name(&k));
    let short = publisher.get(..12).unwrap_or(&publisher).to_string();
    // The blob's own sequence and expiration, read whether or not the list verifies.
    let blob = body
        .get("blob")
        .and_then(Value::as_str)
        .and_then(unl_verify::decode_b64)
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let field = |name: &str| blob.as_ref().and_then(|b| b.get(name)).and_then(Value::as_u64);
    let mut out = json!({"publisher": short, "publisher_algo": algo, "blob_sequence": field("sequence"),
                         "blob_expiration": field("expiration")});
    match unl_verify::verify_vl_at(body, pin, now) {
        Ok(v) => {
            let last = last_good.get(&v.publisher).copied();
            let fresh = unl_verify::sequence_acceptable(last, v.sequence);
            if fresh {
                last_good.insert(v.publisher.clone(), v.sequence);
            }
            out["verdict"] = json!(if fresh { "accepted" } else { "refused" });
            out["word"] = json!(if fresh { "accepted" } else { "stale" });
            out["reason"] = match (fresh, last) {
                (false, Some(l)) => json!(format!("sequence {} below the last good {l}", v.sequence)),
                _ => Value::Null,
            };
            out["same_sequence"] = json!(last == Some(v.sequence));
            out["validators"] = json!(v.entries.len());
            out["manifests_rejected"] = json!(v.manifests_rejected);
            out["masters_waiting"] = json!(v.masters_waiting);
        }
        Err(e) => {
            out["verdict"] = json!("refused");
            out["word"] = json!(word_of(&e));
            out["reason"] = json!(e);
        }
    }
    out
}

/// The verdicts on `docs` (name, body), in order.
fn check_lists(docs: &[(String, Value)], pin: Option<&str>, now: u64, last_good: &mut HashMap<String, u64>) -> Vec<Value> {
    docs.iter()
        .map(|(name, body)| {
            let mut v = verdict(body, pin, now, last_good);
            v["file"] = json!(name);
            v
        })
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let o = match parse(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("pq_vl_check: {e}");
            std::process::exit(2);
        }
    };
    pq::force_profile(Some(o.profile));
    o.switches.apply();
    let now = o.now.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs().saturating_sub(RIPPLE_EPOCH))
            .unwrap_or(0)
    });
    let docs: Vec<(String, Value)> = o
        .files
        .iter()
        .map(|f| {
            let name = std::path::Path::new(f).file_name().map_or(f.clone(), |n| n.to_string_lossy().into_owned());
            let body = std::fs::read_to_string(f)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(Value::Null);
            (name, body)
        })
        .collect();
    let mut last_good: HashMap<String, u64> = o.last_good.iter().cloned().collect();
    let lists = check_lists(&docs, o.pin.as_deref(), now, &mut last_good);
    let pin: Vec<String> = o
        .pin
        .as_deref()
        .map(|p| p.split(',').map(|k| k.trim().get(..12).unwrap_or(k.trim()).to_uppercase()).collect())
        .unwrap_or_default();
    let out = json!({
        "tool": "pq_vl_check",
        "profile": format!("{:?}", o.profile),
        "switches": o.switches.to_json(),
        "pin": pin,
        "now": now,
        "lists": lists,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
}

#[cfg(test)]
mod tests {
    //! `cargo test -p xrpl-node --features pq --example pq_vl_check`
    use super::*;

    const RIPPLE: &str = include_str!("../tests/vectors/vl_ripple_2026-08-31.json");
    const ALPHANET: &str = include_str!("../tests/vectors/alphanet_vl_2026-12-14.json");
    /// When AlphaNet's list was fetched, in seconds since the Ripple epoch.
    const ALPHANET_FETCHED: u64 = 850_572_847;

    fn ripple() -> (Value, String, u64) {
        let body: Value = serde_json::from_str(RIPPLE).expect("the vector parses");
        let publisher = body["public_key"].as_str().expect("a key").to_uppercase();
        let blob = unl_verify::decode_b64(body["blob"].as_str().expect("a blob")).expect("base64");
        let expiration = serde_json::from_slice::<Value>(&blob).expect("JSON")["expiration"].as_u64().expect("a number");
        (body, publisher, expiration)
    }

    fn run(docs: &[Value], pin: Option<&str>, now: u64, last_good: &mut HashMap<String, u64>) -> Vec<Value> {
        let named: Vec<(String, Value)> = docs.iter().enumerate().map(|(i, d)| (format!("d{i}.json"), d.clone())).collect();
        check_lists(&named, pin, now, last_good)
    }

    #[test]
    fn each_verdict_in_xrpld_words() {
        let (body, publisher, expiration) = ripple();
        let now = expiration - 1;

        // Accepted, then the same list again: the gate takes an equal sequence.
        let mut gate = HashMap::new();
        let out = run(&[body.clone(), body.clone()], Some(&publisher), now, &mut gate);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["word"], "accepted", "{}", out[0]);
        assert_eq!(out[0]["verdict"], "accepted");
        assert_eq!(out[0]["file"], "d0.json");
        assert_eq!(out[0]["publisher_algo"], "ed25519");
        assert_eq!(out[0]["blob_sequence"], 85);
        assert_eq!(out[0]["validators"], 35);
        assert_eq!(out[0]["same_sequence"], false);
        assert_eq!((out[1]["word"].clone(), out[1]["same_sequence"].clone()), (json!("accepted"), json!(true)));
        assert_eq!(gate.get(&publisher), Some(&85));

        // Untrusted: a pin that names another publisher.
        let other = "ED00000000000000000000000000000000000000000000000000000000000000FF";
        let out = run(&[body.clone()], Some(other), now, &mut HashMap::new());
        assert_eq!(out[0]["word"], "untrusted", "{}", out[0]);
        assert_eq!(out[0]["verdict"], "refused");

        // Expired: at its expiration.
        let out = run(&[body.clone()], Some(&publisher), expiration, &mut HashMap::new());
        assert_eq!(out[0]["word"], "expired", "{}", out[0]);

        // Invalid: one byte of the blob flipped.
        use base64::Engine;
        let mut blob = unl_verify::decode_b64(body["blob"].as_str().unwrap()).unwrap();
        let mid = blob.len() / 2;
        blob[mid] ^= 1;
        let mut flipped = body.clone();
        flipped["blob"] = json!(base64::engine::general_purpose::STANDARD.encode(&blob));
        let out = run(&[flipped], Some(&publisher), now, &mut HashMap::new());
        assert_eq!(out[0]["word"], "invalid", "{}", out[0]);
        assert!(out[0]["reason"].as_str().unwrap().contains("blob signature"), "{}", out[0]);

        // Stale: the gate already holds a later sequence; the gate keeps it.
        let mut gate = HashMap::from([(publisher.clone(), 86)]);
        let out = run(&[body.clone()], Some(&publisher), now, &mut gate);
        assert_eq!(out[0]["word"], "stale", "{}", out[0]);
        assert_eq!(gate.get(&publisher), Some(&86));

        // Not a list document at all.
        let out = run(&[Value::Null, json!({"public_key": publisher})], Some(&publisher), now, &mut HashMap::new());
        assert!(out.iter().all(|v| v["word"] == "invalid"), "{out:?}");
    }

    #[test]
    fn a_shrincs_publisher_waits_for_quantum_shrincs() {
        let v: Value = serde_json::from_str(ALPHANET).expect("the vector parses");
        let body = v["body"].clone();
        let publisher = body["public_key"].as_str().unwrap().to_uppercase();
        pq::force_profile(Some(pq::Profile::AlphaNet));
        Switches::all(true).apply();
        let on = run(&[body.clone()], Some(&publisher), ALPHANET_FETCHED, &mut HashMap::new());
        assert_eq!(on[0]["word"], "accepted", "{}", on[0]);
        assert_eq!(on[0]["publisher_algo"], "shrincs");
        assert_eq!(on[0]["validators"], 6);
        Switches { shrincs: false, ..Switches::all(true) }.apply();
        let off = run(&[body], Some(&publisher), ALPHANET_FETCHED, &mut HashMap::new());
        assert_eq!(off[0]["word"], "invalid", "{}", off[0]);
        Switches::all(true).apply();
    }

    #[test]
    fn the_command_line() {
        let args = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        let o = parse(&args("--key-types off --quantum on --pin AB,CD --now 5 --last-good ab=7 a.json b.json")).unwrap();
        assert_eq!(o.switches, Switches { quantum: true, ..Switches::all(false) });
        assert_eq!((o.pin.as_deref(), o.now), (Some("AB,CD"), Some(5)));
        assert_eq!(o.last_good, vec![("AB".to_string(), 7)]);
        assert_eq!(o.files, ["a.json", "b.json"]);
        assert_eq!(o.profile, pq::Profile::AlphaNet);
        assert_eq!(parse(&args("x.json")).unwrap().switches, Switches::all(true));
        assert!(parse(&args("--quantum maybe x.json")).is_err());
        assert!(parse(&args("--bogus x.json")).is_err());
        assert!(parse(&args("--key-types on")).is_err(), "no document");
    }

    #[test]
    fn key_types_by_shape() {
        let key = |len: usize, first: u8| {
            let mut k = vec![0u8; len];
            k[0] = first;
            algo_name(&k)
        };
        assert_eq!(key(33, 0x02), "secp256k1");
        assert_eq!(key(33, 0xED), "ed25519");
        assert_eq!(key(33, 0xF5), "slh-dsa-sha2-128s");
        assert_eq!(key(33, 0xF2), "uov (F2 reference)");
        assert_eq!(key(1312, 0x00), "ml-dsa-44");
        assert_eq!(key(897, 0x09), "falcon-512");
        assert_eq!(key(49, 0xF7), "shrincs");
        assert_eq!(key(1952, 0x00), "ml-dsa-65");
        assert_eq!(key(34, 0x02), "unknown");
    }
}
