//! A listen-only peer for the post-quantum private network (test branch `pq/verify-dilithium`, feature `pq`).
//!
//! Connects to one xrpld through the engine's own peer handshake, answers pings, sends nothing else, and runs
//! every proposal and validation it receives through the engine's own checks (`verify_proposal`,
//! `verify_validation_blob`) for `--secs` seconds, or until `--stop-file` exists. Writes what it saw (`--out`),
//! with each distinct proposal and validation as received, so the offline tests can replay them.
//!   cargo run -p xrpl-node --features pq --example pq_peer_listen -- \
//!     --peer 127.0.0.1:15911 --network-id 24199 --secs 60 --out pq-peer-capture.json
//! Exit 0 only when every ML-DSA-44 proposal and validation verified, each kind came from at least `--want-keys`
//! distinct ML-DSA-44 keys, and a one-byte forgery of each kind was refused. `--want-pq-identity` also requires the
//! peer's own node identity to be ML-DSA-44 (the handshake verified its ML-DSA session signature).
//!
//! Validator references (`F2` ‖ SHA-512Half(`F0 02` ‖ signing key), 33 bytes, xrplf/quantum @683bd971f0): a
//! validator writes one in place of its ML-DSA-44 signing key once its manifest sits in a validated ledger
//! (`OnChainManifests.cpp:61-87`). The engine resolves them through the manifests it holds; this listener holds no
//! validator list and does not keep `TMManifests` gossip, so `--manifests FILE` loads the validators' manifests
//! (hex, one per line), each verified with `unl_verify::verify_manifest`, into the engine's reference map
//! (`pq::set_validator_references`), as `live_viewer` does from a verified list.
//!   --expect-f2 yes   also require references: from `--want-keys` validators, all Valid; a flipped signature byte
//!                     Invalid; a flipped byte inside the reference Unsupported; the same message with that
//!                     validator's manifest left out of the map Unsupported (xrpld drops it without a charge)
//!   --expect-f2 no    require that no reference arrived (a network without OnChainManifests)
//!   --expect-f2 any   (default) count them, require nothing of them
//! The record keeps, per validator, the runs of ledgers it signed with its full key and by reference.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio_util::codec::Framed;
use xrpl_node::consensus::sig_verify::{
    signing_key_of, split_validation_blob, verify_proposal, verify_validation_blob, SigOutcome,
};
use xrpl_node::peer::{codec::MessageCodec, handshake::outbound_handshake, identity::NodeIdentity, message::PeerMessage, protocol};
use xrpl_node::pq;

/// How a message names its signing key.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Form {
    /// The 1312-byte ML-DSA-44 key, written in full.
    Full,
    /// A 33-byte validator reference that the manifests we hold resolve.
    Reference,
    /// A 33-byte validator reference that they do not resolve.
    Unresolved,
    /// Any other key (secp256k1, Ed25519, malformed).
    Classic,
}

impl Form {
    fn of(key: &[u8]) -> Self {
        if pq::is_validator_reference(key) {
            if pq::resolve_validator_reference(key).is_some() {
                Form::Reference
            } else {
                Form::Unresolved
            }
        } else if pq::is_dilithium_key(key) {
            Form::Full
        } else {
            Form::Classic
        }
    }
    fn name(self) -> &'static str {
        match self {
            Form::Full => "full key",
            Form::Reference => "F2 reference",
            Form::Unresolved => "F2 unresolved",
            Form::Classic => "classic",
        }
    }
    fn is_pq(self) -> bool {
        self != Form::Classic
    }
}

/// The label a message is counted under: its form and the first bytes of the key it resolves to (of the
/// reference itself when unresolved), so one validator's full-key and reference messages share the key part.
fn key_label(key: &[u8]) -> (Form, String) {
    let form = Form::of(key);
    let named = match form {
        Form::Reference => pq::resolve_validator_reference(key).unwrap_or_default(),
        Form::Unresolved => key.get(1..).unwrap_or_default().to_vec(),
        _ => key.to_vec(),
    };
    let kind = match form {
        Form::Full | Form::Reference => "ML-DSA-44",
        Form::Unresolved => "ref",
        Form::Classic => "classic",
    };
    (form, format!("{kind} {}…", hex::encode_upper(&named[..named.len().min(6)])))
}

fn outcome(o: SigOutcome) -> &'static str {
    match o {
        SigOutcome::Valid => "Valid",
        SigOutcome::Invalid => "Invalid",
        SigOutcome::Unsupported => "Unsupported",
    }
}

/// A validation's `Flags` and `LedgerSequence`: in canonical field order an STValidation starts with `sfFlags`
/// (`22`, required) and then `sfLedgerSequence` (`26`). (0, 0) for anything else.
fn validation_flags_seq(blob: &[u8]) -> (u32, u32) {
    let u32_at = |at: usize| blob.get(at..at + 4).and_then(|b| <[u8; 4]>::try_from(b).ok()).map(u32::from_be_bytes);
    match (blob.first(), blob.get(5), u32_at(1), u32_at(6)) {
        (Some(0x22), Some(0x26), Some(flags), Some(seq)) => (flags, seq),
        _ => (0, 0),
    }
}

/// Load `--manifests`: hex manifests, one per line. Returns the signing keys of those that verified, and a line
/// per manifest for the log.
fn load_manifests(path: &str) -> Result<(Vec<Vec<u8>>, Vec<String>), Box<dyn std::error::Error>> {
    let (mut keys, mut log) = (Vec::new(), Vec::new());
    for line in std::fs::read_to_string(path)?.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let bytes = hex::decode(line)?;
        match xrpl_node::unl_verify::verify_manifest(&bytes) {
            Ok(m) => {
                let signing = m.signing_key.clone().unwrap_or_default();
                log.push(format!(
                    "manifest verified: master {} ({} bytes), sequence {}, signing key {} ({} bytes), reference {}",
                    hex::encode_upper(&m.master_key[..m.master_key.len().min(6)]),
                    m.master_key.len(),
                    m.sequence,
                    hex::encode_upper(&signing[..signing.len().min(6)]),
                    signing.len(),
                    pq::validator_reference(&signing).map_or("none".into(), |r| hex::encode_upper(&r[..7])),
                ));
                keys.push(signing);
            }
            Err(e) => log.push(format!("manifest REFUSED ({} bytes): {e}", bytes.len())),
        }
    }
    Ok((keys, log))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str, d: &str| -> String {
        args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| d.to_string())
    };
    let peer = arg("--peer", "127.0.0.1:15911");
    let network_id: u32 = arg("--network-id", "24199").parse()?;
    let secs: u64 = arg("--secs", "60").parse()?;
    let out = arg("--out", "pq-peer-capture.json");
    let want_keys: usize = arg("--want-keys", "3").parse()?;
    // --want-pq-identity: also require the peer's own node identity (its Public-Key) to be ML-DSA-44.
    let want_pq_identity = args.iter().any(|a| a == "--want-pq-identity");
    let expect_f2 = arg("--expect-f2", "any");
    if !["yes", "no", "any"].contains(&expect_f2.as_str()) {
        return Err(format!("--expect-f2 is yes, no or any, not {expect_f2}").into());
    }
    let manifests_path = arg("--manifests", "");
    let stop_file = arg("--stop-file", "");

    // This listener holds no ledger, so it cannot read Quantum from an Amendments object. Like rippled's
    // `[features] Quantum` (or XRPL_FEATURE_QUANTUM=1 here), it is told Quantum is on.
    // `--quantum off` shows the other side: before Quantum the handshake refuses an ML-DSA-44 peer identity.
    pq::force_quantum(Some(arg("--quantum", "on") != "off"));

    // The manifests we hold (verified with Quantum as set above: an ML-DSA-44 manifest verifies only with it).
    let (signing_keys, manifest_log) =
        if manifests_path.is_empty() { (Vec::new(), Vec::new()) } else { load_manifests(&manifests_path)? };
    let held = pq::set_validator_references(&signing_keys);
    for l in &manifest_log {
        println!("{l}");
    }
    if !manifests_path.is_empty() {
        println!("validator references held: {held} (from {} manifests in {manifests_path})", manifest_log.len());
    }

    // The node identity builds rustls configs: pick the process-wide provider first, as the engine does.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let identity = NodeIdentity::generate()?;
    let hs = outbound_handshake(&peer, &identity, network_id).await?;
    let peer_identity = hs.peer_public_key.clone();
    println!(
        "connected to {peer} (network {network_id}) through the engine's handshake; the peer's identity is {} ({} bytes)",
        key_label(&peer_identity).1,
        peer_identity.len()
    );
    let mut framed = Framed::new(hs.stream, MessageCodec);
    framed.read_buffer_mut().extend_from_slice(&hs.remaining_bytes);

    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(secs);
    let mut counts: BTreeMap<(&'static str, Form, String, &'static str), u64> = BTreeMap::new();
    let mut other: BTreeMap<&'static str, u64> = BTreeMap::new();
    let (mut proposals, mut validations) = (Vec::new(), Vec::new());
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let (mut forged_proposal, mut forged_validation) = (None, None);
    // For references: a flipped signature byte, a flipped byte inside the reference (validations), and the
    // message checked again with this validator's manifest left out of the map.
    let (mut forged_ref_proposal, mut forged_ref_validation, mut flipped_ref_byte) = (None, None, None);
    let (mut missing_manifest_proposal, mut missing_manifest_validation) = (None, None);
    // (resolved key label) -> (ledger seq, form) of each distinct full validation.
    let mut timeline: BTreeMap<String, BTreeMap<u32, Form>> = BTreeMap::new();
    let mut stopped_by_file = false;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        if !stop_file.is_empty() && std::path::Path::new(&stop_file).exists() {
            stopped_by_file = true;
            break;
        }
        let tick = (now + Duration::from_secs(1)).min(deadline);
        let next = match tokio::time::timeout_at(tick, framed.next()).await {
            Ok(n) => n,
            Err(_) => continue,
        };
        let Some(frame) = next else {
            println!("the peer closed the connection");
            break;
        };
        let msg = frame?;
        match &msg {
            PeerMessage::Ping(p) if p.r#type == protocol::tm_ping::PingType::PtPing as i32 => {
                framed
                    .send(PeerMessage::Ping(protocol::TmPing {
                        r#type: protocol::tm_ping::PingType::PtPong as i32,
                        seq: p.seq,
                        ping_time: p.ping_time,
                        net_time: None,
                    }))
                    .await?;
            }
            PeerMessage::ProposeSet(p) => {
                let check = |key: &[u8], sig: &[u8]| {
                    verify_proposal(key, sig, p.propose_seq, p.close_time, &p.previousledger, &p.current_tx_hash)
                };
                let o = check(&p.node_pub_key, &p.signature);
                let (form, label) = key_label(&p.node_pub_key);
                *counts.entry(("proposal", form, label, outcome(o))).or_default() += 1;
                if o == SigOutcome::Valid && form == Form::Full && forged_proposal.is_none() {
                    let mut bad = p.signature.clone();
                    bad[1000] ^= 0x01;
                    forged_proposal = Some(check(&p.node_pub_key, &bad));
                }
                if o == SigOutcome::Valid && form == Form::Reference && forged_ref_proposal.is_none() {
                    let mut bad = p.signature.clone();
                    bad[1000] ^= 0x01;
                    forged_ref_proposal = Some(check(&p.node_pub_key, &bad));
                    let resolved = signing_key_of(&p.node_pub_key).map(|k| k.into_owned()).unwrap_or_default();
                    pq::set_validator_references(signing_keys.iter().filter(|k| **k != resolved));
                    missing_manifest_proposal = Some(check(&p.node_pub_key, &p.signature));
                    pq::set_validator_references(&signing_keys);
                }
                if seen.insert(p.signature.clone()) {
                    proposals.push(json!({
                        "node_pub_key": hex::encode_upper(&p.node_pub_key),
                        "signature": hex::encode_upper(&p.signature),
                        "propose_seq": p.propose_seq,
                        "close_time": p.close_time,
                        "previous_ledger": hex::encode_upper(&p.previousledger),
                        "tx_set_hash": hex::encode_upper(&p.current_tx_hash),
                        "form": form.name(),
                        "outcome": outcome(o),
                    }));
                }
            }
            PeerMessage::Validation(v) => {
                let o = verify_validation_blob(&v.validation);
                let key = split_validation_blob(&v.validation).map(|s| s.signing_pub_key).unwrap_or_default();
                let (form, label) = key_label(&key);
                *counts.entry(("validation", form, label.clone(), outcome(o))).or_default() += 1;
                if o == SigOutcome::Valid && form == Form::Full && forged_validation.is_none() {
                    let mut bad = v.validation.clone();
                    let at = bad.len() - 1000;
                    bad[at] ^= 0x01;
                    forged_validation = Some(verify_validation_blob(&bad));
                }
                if o == SigOutcome::Valid && form == Form::Reference && forged_ref_validation.is_none() {
                    let mut bad = v.validation.clone();
                    let at = bad.len() - 1000;
                    bad[at] ^= 0x01;
                    forged_ref_validation = Some(verify_validation_blob(&bad));
                    if let Some(at) = v.validation.windows(key.len()).position(|w| w == key.as_slice()) {
                        let mut bad = v.validation.clone();
                        bad[at + 5] ^= 0x01;
                        flipped_ref_byte = Some(verify_validation_blob(&bad));
                    }
                    let resolved = signing_key_of(&key).map(|k| k.into_owned()).unwrap_or_default();
                    pq::set_validator_references(signing_keys.iter().filter(|k| **k != resolved));
                    missing_manifest_validation = Some(verify_validation_blob(&v.validation));
                    pq::set_validator_references(&signing_keys);
                }
                if seen.insert(v.validation.clone()) {
                    let (flags, seq) = validation_flags_seq(&v.validation);
                    // Full validations only (vfFullValidation, 0x00000001): partial ones never count toward quorum.
                    if form.is_pq() && flags & 1 == 1 {
                        timeline.entry(label).or_default().insert(seq, form);
                    }
                    validations.push(json!({"data": hex::encode_upper(&v.validation), "ledger_seq": seq, "form": form.name(), "outcome": outcome(o)}));
                }
            }
            m => *other.entry(m.name()).or_default() += 1,
        }
    }

    let ran = started.elapsed().as_secs();
    println!("\nwhat arrived in {ran} s{}, as the engine judged it:", if stopped_by_file { " (stopped by the stop file)" } else { "" });
    for ((kind, form, key, o), n) in &counts {
        println!("  {kind:<10} {:<13} {key:<24} {o:<11} {n}", form.name());
    }
    println!("  other messages: {other:?}");

    // Per validator: runs of consecutive ledgers signed in one form.
    let mut runs_json = Vec::new();
    println!("  full validations by ledger, per validator (form: first-last):");
    for (label, by_seq) in &timeline {
        let mut runs: Vec<(Form, u32, u32)> = Vec::new();
        for (&seq, &form) in by_seq {
            match runs.last_mut() {
                Some((f, _, last)) if *f == form => *last = seq,
                _ => runs.push((form, seq, seq)),
            }
        }
        let text: Vec<String> = runs.iter().map(|(f, a, b)| format!("{}: {a}-{b}", f.name())).collect();
        println!("    {label:<24} {}", text.join(", "));
        runs_json.push(json!({"key": label, "runs": runs.iter().map(|(f, a, b)| json!({"form": f.name(), "first": a, "last": b})).collect::<Vec<_>>()}));
    }

    let validators_with = |kind: &str, forms: &[Form]| -> usize {
        counts
            .keys()
            .filter(|(k, f, _, o)| *k == kind && forms.contains(f) && *o == "Valid")
            .map(|(_, _, key, _)| key)
            .collect::<HashSet<_>>()
            .len()
    };
    let seen_form = |form: Form| counts.keys().any(|(_, f, _, _)| *f == form);
    let bad_pq = counts.iter().filter(|((_, f, _, o), _)| f.is_pq() && *o != "Valid").map(|(_, n)| n).sum::<u64>();
    let n_ref = counts.iter().filter(|((_, f, _, _), _)| matches!(f, Form::Reference | Form::Unresolved)).map(|(_, n)| n).sum::<u64>();
    let pq_forms = [Form::Full, Form::Reference];
    let mut checks = vec![
        (bad_pq == 0, format!("every ML-DSA-44 proposal and validation verified, full key or reference ({bad_pq} did not)")),
        (validators_with("proposal", &pq_forms) >= want_keys, format!("proposals from {} ML-DSA-44 keys (want {want_keys})", validators_with("proposal", &pq_forms))),
        (validators_with("validation", &pq_forms) >= want_keys, format!("validations from {} ML-DSA-44 keys (want {want_keys})", validators_with("validation", &pq_forms))),
    ];
    if expect_f2 != "yes" || seen_form(Form::Full) {
        checks.push((forged_proposal == Some(SigOutcome::Invalid), format!("a full-key proposal with one signature byte flipped: {forged_proposal:?}")));
        checks.push((forged_validation == Some(SigOutcome::Invalid), format!("a full-key validation with one signature byte flipped: {forged_validation:?}")));
    }
    match expect_f2.as_str() {
        "yes" => {
            let (p, v) = (validators_with("proposal", &[Form::Reference]), validators_with("validation", &[Form::Reference]));
            checks.push((p >= want_keys, format!("proposals by reference from {p} validators, Valid (want {want_keys})")));
            checks.push((v >= want_keys, format!("validations by reference from {v} validators, Valid (want {want_keys})")));
            checks.push((forged_ref_proposal == Some(SigOutcome::Invalid), format!("a proposal by reference with one signature byte flipped: {forged_ref_proposal:?}")));
            checks.push((forged_ref_validation == Some(SigOutcome::Invalid), format!("a validation by reference with one signature byte flipped: {forged_ref_validation:?}")));
            checks.push((flipped_ref_byte == Some(SigOutcome::Unsupported), format!("a validation with one byte of its reference flipped (names no manifest we hold): {flipped_ref_byte:?}")));
            checks.push((missing_manifest_proposal == Some(SigOutcome::Unsupported), format!("a proposal by reference with its validator's manifest left out: {missing_manifest_proposal:?}")));
            checks.push((missing_manifest_validation == Some(SigOutcome::Unsupported), format!("a validation by reference with its validator's manifest left out: {missing_manifest_validation:?}")));
        }
        "no" => checks.push((n_ref == 0, format!("no proposal or validation by reference ({n_ref} arrived)"))),
        _ => {}
    }
    if want_pq_identity {
        checks.push((
            pq::is_dilithium_key(&peer_identity),
            format!("the peer's own identity is ML-DSA-44, and its session signature verified ({})", key_label(&peer_identity).1),
        ));
    }
    let mut failed = 0;
    for (ok, what) in &checks {
        println!("  {} {what}", if *ok { "ok  " } else { "FAIL" });
        failed += usize::from(!ok);
    }
    let opt = |o: Option<SigOutcome>| o.map(outcome);
    let record = json!({
        "what": "ML-DSA-44 proposals and validations received by the engine's own peer code from XRPLF's xrpld (xrplf/quantum @683bd971f0) on the private network, full keys and 33-byte validator references (F2)",
        "peer": peer, "network_id": network_id, "secs": secs, "ran_secs": ran, "stopped_by_file": stopped_by_file,
        "expect_f2": expect_f2,
        "peer_identity": hex::encode_upper(&peer_identity),
        "manifests": manifest_log, "references_held": held,
        "counts": counts.iter().map(|((k, f, key, o), n)| json!({"kind": k, "form": f.name(), "key": key, "outcome": o, "n": n})).collect::<Vec<_>>(),
        "forgeries": {
            "full_key_proposal_signature_flipped": opt(forged_proposal),
            "full_key_validation_signature_flipped": opt(forged_validation),
            "reference_proposal_signature_flipped": opt(forged_ref_proposal),
            "reference_validation_signature_flipped": opt(forged_ref_validation),
            "reference_validation_reference_byte_flipped": opt(flipped_ref_byte),
            "reference_proposal_manifest_missing": opt(missing_manifest_proposal),
            "reference_validation_manifest_missing": opt(missing_manifest_validation),
        },
        "validator_runs": runs_json,
        "checks": checks.iter().map(|(ok, what)| json!({"ok": ok, "what": what})).collect::<Vec<_>>(),
        "proposals": proposals, "validations": validations, "failed_checks": failed,
    });
    std::fs::write(&out, serde_json::to_string_pretty(&record)?)?;
    println!(
        "{}: {} distinct proposals, {} distinct validations → {out}",
        if failed == 0 { "PASS" } else { "FAIL" },
        record["proposals"].as_array().map_or(0, Vec::len),
        record["validations"].as_array().map_or(0, Vec::len)
    );
    std::process::exit(i32::from(failed != 0));
}
