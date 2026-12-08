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
//!
//! Falcon-512 (branch `pq/algorithms`; XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22, amendment QuantumFalcon):
//!   --algo falcon             require Falcon-512 keys (897 bytes, `0x09`) instead of ML-DSA-44 ones
//!   --quantum-falcon on|off   (default on) the engine's QuantumFalcon, as `[features] QuantumFalcon` would set it.
//!                             on: every Falcon proposal and validation Valid, from `--want-keys` keys; a flipped
//!                             signature byte Invalid; the unpadded (compressed) form of a real signature Invalid; the
//!                             same message judged with QuantumFalcon off, and with only Quantum on, Unsupported.
//!                             off: every Falcon proposal and validation Unsupported (xrpld drops them unverified),
//!                             a flipped byte too (refused before any signature is read)
//!   --expect-refused          require the handshake to refuse the peer's Falcon-512 identity (QuantumFalcon off);
//!                             the record is written and the exit is 0 only then
//!   --expect-no-falcon        require that no Falcon proposal or validation arrives (xrpld's validators do not sign
//!                             with a Falcon key before QuantumFalcon)
//!
//! UOV (branch `pq/algorithms`; the same AUF branch, amendment QuantumUOV): a UOV validator signs proposals and
//! validations by its 33-byte reference `F2 ‖ SHA-512Half(F0 01 ‖ key)`, which on AlphaNet's rules is its identity;
//! the key form comes from its manifest (`--manifests`: UOV manifests are 46,841 to 93,474 bytes, and no list carries
//! one), and the engine checks the 135-byte signature over the 32-byte signing hash.
//!   --algo uov                require UOV validator references, resolved through `--manifests`
//!   --profile alphanet|quantum (default alphanet with --algo uov, else quantum) the engine's post-quantum profile
//!                             (`pq::force_profile`): which branch's rules name what an F2 reference is
//!   --quantum-uov on|off      (default on) the engine's QuantumUOV, as `[features] QuantumUOV` would set it.
//!                             on: every UOV proposal and validation Valid, from `--want-keys` validators; a flipped
//!                             signature byte Invalid; a proposal's signature cut to 134 bytes Invalid; a flipped byte
//!                             inside a validation's reference Unsupported; the same message with its validator's
//!                             manifest left out of the map Unsupported (xrpld drops it without a charge); judged with
//!                             QuantumUOV off, or under the quantum profile (where an F2 names an ML-DSA-44 key),
//!                             Unsupported.
//!                             off: every UOV proposal and validation Unsupported (xrpld refuses them before
//!                             QuantumUOV), a flipped byte too
//!   --expect-no-uov           require that no UOV proposal or validation arrives (xrpld's validators do not sign with a
//!                             UOV key before QuantumUOV)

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
    /// An 897-byte Falcon-512 key (always written in full: Falcon has no reference form).
    Falcon,
    /// A 33-byte validator reference that the manifests we hold resolve to an ML-DSA-44 key.
    Reference,
    /// A 33-byte validator reference that the manifests we hold resolve to a UOV key form (AlphaNet's rules).
    Uov,
    /// A 33-byte validator reference that they do not resolve.
    Unresolved,
    /// Any other key (secp256k1, Ed25519, malformed).
    Classic,
}

impl Form {
    fn of(key: &[u8]) -> Self {
        if pq::is_validator_reference(key) {
            match pq::resolve_validator_reference(key) {
                Some(k) if pq::is_uov_key_form(&k) => Form::Uov,
                Some(_) => Form::Reference,
                None => Form::Unresolved,
            }
        } else if pq::is_dilithium_key(key) {
            Form::Full
        } else if pq::is_falcon_key(key) {
            Form::Falcon
        } else {
            Form::Classic
        }
    }
    fn name(self) -> &'static str {
        match self {
            Form::Full => "full key",
            Form::Falcon => "Falcon-512",
            Form::Reference => "F2 reference",
            Form::Uov => "UOV F2 reference",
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
        // A UOV validator is named by its reference (its key forms all start F0 01).
        Form::Unresolved | Form::Uov => key.get(1..).unwrap_or_default().to_vec(),
        _ => key.to_vec(),
    };
    let kind = match form {
        Form::Full | Form::Reference => "ML-DSA-44",
        Form::Uov => "UOV",
        Form::Falcon => "Falcon-512",
        Form::Unresolved => "ref",
        Form::Classic => "classic",
    };
    (form, format!("{kind} {}…", hex::encode_upper(&named[..named.len().min(6)])))
}

/// `sig` with one byte flipped in its middle (byte 1000 of an ML-DSA-44 signature, 333 of a Falcon one).
fn flip_middle(sig: &[u8]) -> Vec<u8> {
    let mut bad = sig.to_vec();
    if !bad.is_empty() {
        let at = (bad.len() / 2).min(1000);
        bad[at] ^= 0x01;
    }
    bad
}

/// `blob` (a validation) with one byte flipped in the middle of its signature.
fn flip_validation_signature(blob: &[u8]) -> Vec<u8> {
    let mut bad = blob.to_vec();
    if let Some(sig) = split_validation_blob(blob).map(|s| s.signature).filter(|s| !s.is_empty()) {
        if let Some(at) = blob.windows(sig.len()).position(|w| w == sig.as_slice()) {
            bad[at + (sig.len() / 2).min(1000)] ^= 0x01;
        }
    }
    bad
}

/// A Falcon signature's unpadded (compressed) form: the 666 bytes without their trailing zero padding. PQClean's own
/// verifier takes it; xrpld (and the engine) must not.
fn compressed(sig: &[u8]) -> Vec<u8> {
    sig[..sig.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1)].to_vec()
}

/// Judge `check` again with QuantumUOV forced to `uov_on` and the profile to `profile`, then put both back.
fn judged_uov(uov_on: bool, profile: pq::Profile, uov_was: bool, profile_was: pq::Profile, check: impl FnOnce() -> SigOutcome) -> SigOutcome {
    pq::force_quantum_uov(Some(uov_on));
    pq::force_profile(Some(profile));
    let o = check();
    pq::force_quantum_uov(Some(uov_was));
    pq::force_profile(Some(profile_was));
    o
}

/// Judge `check` again with QuantumFalcon forced to `falcon` and Quantum to `quantum`, then put both back.
fn judged_with(falcon: bool, quantum: bool, falcon_was: bool, quantum_was: bool, check: impl FnOnce() -> SigOutcome) -> SigOutcome {
    pq::force_quantum_falcon(Some(falcon));
    pq::force_quantum(Some(quantum));
    let o = check();
    pq::force_quantum_falcon(Some(falcon_was));
    pq::force_quantum(Some(quantum_was));
    o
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
                // A UOV master is named by its reference (its key form starts F0 01 like every other).
                let master_name = pq::manifest_key_name(&m.master_key);
                log.push(format!(
                    "manifest verified ({} bytes): master {} ({} bytes), sequence {}, signing key {} ({} bytes), reference {}",
                    bytes.len(),
                    hex::encode_upper(&master_name[..master_name.len().min(7)]),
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
    let algo = arg("--algo", "ml-dsa");
    if !["ml-dsa", "falcon", "uov"].contains(&algo.as_str()) {
        return Err(format!("--algo is ml-dsa, falcon or uov, not {algo}").into());
    }
    let falcon = algo == "falcon";
    let uov = algo == "uov";
    let expect_refused = args.iter().any(|a| a == "--expect-refused");
    let expect_no_falcon = args.iter().any(|a| a == "--expect-no-falcon");
    let expect_no_uov = args.iter().any(|a| a == "--expect-no-uov");
    // The post-quantum profile (which branch's rules and numbers): AlphaNet's for UOV, the only branch that has it.
    let profile = match arg("--profile", if uov { "alphanet" } else { "quantum" }).as_str() {
        "alphanet" => pq::Profile::AlphaNet,
        "quantum" => pq::Profile::Quantum,
        other => return Err(format!("--profile is alphanet or quantum, not {other}").into()),
    };
    pq::force_profile(Some(profile));

    // This listener holds no ledger, so it cannot read Quantum from an Amendments object. Like rippled's
    // `[features] Quantum` (or XRPL_FEATURE_QUANTUM=1 here), it is told Quantum is on.
    // `--quantum off` shows the other side: before Quantum the handshake refuses an ML-DSA-44 peer identity.
    let quantum_on = arg("--quantum", "on") != "off";
    pq::force_quantum(Some(quantum_on));
    // The same for QuantumFalcon (`[features] QuantumFalcon`): `--quantum-falcon off` shows the engine before it.
    let falcon_on = arg("--quantum-falcon", "on") != "off";
    pq::force_quantum_falcon(Some(falcon_on));
    // And QuantumUOV (`[features] QuantumUOV`). The manifests below are verified with it as set: a UOV manifest
    // verifies only with it, as xrpld takes none before it.
    let uov_on = arg("--quantum-uov", "on") != "off";
    pq::force_quantum_uov(Some(uov_on));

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
    let hs = match outbound_handshake(&peer, &identity, network_id).await {
        Ok(hs) => hs,
        Err(e) if expect_refused || falcon => {
            // Written down either way: with --expect-refused this is the result the run wants.
            let refused = e.to_string();
            let ok = expect_refused && refused.contains("before QuantumFalcon");
            println!("the engine's handshake refused {peer}: {refused}");
            println!("  {} the peer's Falcon-512 identity refused before QuantumFalcon, as xrpld refuses it", if ok { "ok  " } else { "FAIL" });
            let record = json!({
                "what": "the engine's own handshake with XRPLF's xrpld (xrplf/alphanet-uov-falcon @8b755aec22) on the private network",
                "peer": peer, "network_id": network_id, "algo": algo,
                "quantum": quantum_on, "quantum_falcon": falcon_on,
                "handshake_refused": refused, "expect_refused": expect_refused,
                "failed_checks": u8::from(!ok),
            });
            std::fs::write(&out, serde_json::to_string_pretty(&record)?)?;
            println!("{}: handshake refused → {out}", if ok { "PASS" } else { "FAIL" });
            std::process::exit(i32::from(!ok));
        }
        Err(e) => return Err(e.into()),
    };
    if expect_refused {
        println!("FAIL: the handshake was expected to refuse the peer's identity, and it connected");
        std::process::exit(1);
    }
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
    // Falcon-512: a flipped signature byte, the compressed form, and the same message before QuantumFalcon (and with
    // only Quantum on).
    let (mut forged_falcon_proposal, mut forged_falcon_validation, mut compressed_falcon_proposal) = (None, None, None);
    let (mut falcon_off_proposal, mut falcon_off_validation) = (None, None);
    let (mut quantum_only_proposal, mut quantum_only_validation) = (None, None);
    // UOV: a flipped signature byte, a signature cut to 134 bytes, a flipped reference byte, the manifest left out,
    // QuantumUOV off, the quantum profile.
    let (mut forged_uov_proposal, mut forged_uov_validation, mut short_uov_proposal) = (None, None, None);
    let (mut uov_ref_byte_flipped, mut uov_missing_proposal, mut uov_missing_validation) = (None, None, None);
    let (mut uov_off_proposal, mut uov_off_validation) = (None, None);
    let (mut uov_quantum_profile_proposal, mut uov_quantum_profile_validation) = (None, None);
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
                    forged_proposal = Some(check(&p.node_pub_key, &flip_middle(&p.signature)));
                }
                if form == Form::Falcon && forged_falcon_proposal.is_none() {
                    // QuantumFalcon on: the forgery must be Invalid; off: Unsupported like the message itself.
                    forged_falcon_proposal = Some(check(&p.node_pub_key, &flip_middle(&p.signature)));
                    compressed_falcon_proposal = Some(check(&p.node_pub_key, &compressed(&p.signature)));
                    falcon_off_proposal =
                        Some(judged_with(false, false, falcon_on, quantum_on, || check(&p.node_pub_key, &p.signature)));
                    quantum_only_proposal =
                        Some(judged_with(false, true, falcon_on, quantum_on, || check(&p.node_pub_key, &p.signature)));
                }
                if uov && pq::is_validator_reference(&p.node_pub_key) && forged_uov_proposal.is_none() {
                    // QuantumUOV on: the forgery must be Invalid; off: Unsupported like the message itself.
                    forged_uov_proposal = Some(check(&p.node_pub_key, &flip_middle(&p.signature)));
                    short_uov_proposal = Some(check(&p.node_pub_key, &p.signature[..p.signature.len().saturating_sub(1)]));
                    uov_off_proposal = Some(judged_uov(false, profile, uov_on, profile, || check(&p.node_pub_key, &p.signature)));
                    uov_quantum_profile_proposal =
                        Some(judged_uov(uov_on, pq::Profile::Quantum, uov_on, profile, || check(&p.node_pub_key, &p.signature)));
                    let resolved = signing_key_of(&p.node_pub_key).map(|k| k.into_owned()).unwrap_or_default();
                    pq::set_validator_references(signing_keys.iter().filter(|k| **k != resolved));
                    uov_missing_proposal = Some(check(&p.node_pub_key, &p.signature));
                    pq::set_validator_references(&signing_keys);
                }
                if o == SigOutcome::Valid && form == Form::Reference && forged_ref_proposal.is_none() {
                    forged_ref_proposal = Some(check(&p.node_pub_key, &flip_middle(&p.signature)));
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
                    forged_validation = Some(verify_validation_blob(&flip_validation_signature(&v.validation)));
                }
                if form == Form::Falcon && forged_falcon_validation.is_none() {
                    forged_falcon_validation = Some(verify_validation_blob(&flip_validation_signature(&v.validation)));
                    falcon_off_validation =
                        Some(judged_with(false, false, falcon_on, quantum_on, || verify_validation_blob(&v.validation)));
                    quantum_only_validation =
                        Some(judged_with(false, true, falcon_on, quantum_on, || verify_validation_blob(&v.validation)));
                }
                if uov && pq::is_validator_reference(&key) && forged_uov_validation.is_none() {
                    forged_uov_validation = Some(verify_validation_blob(&flip_validation_signature(&v.validation)));
                    if let Some(at) = v.validation.windows(key.len()).position(|w| w == key.as_slice()) {
                        let mut bad = v.validation.clone();
                        bad[at + 5] ^= 0x01;
                        uov_ref_byte_flipped = Some(verify_validation_blob(&bad));
                    }
                    uov_off_validation = Some(judged_uov(false, profile, uov_on, profile, || verify_validation_blob(&v.validation)));
                    uov_quantum_profile_validation =
                        Some(judged_uov(uov_on, pq::Profile::Quantum, uov_on, profile, || verify_validation_blob(&v.validation)));
                    let resolved = signing_key_of(&key).map(|k| k.into_owned()).unwrap_or_default();
                    pq::set_validator_references(signing_keys.iter().filter(|k| **k != resolved));
                    uov_missing_validation = Some(verify_validation_blob(&v.validation));
                    pq::set_validator_references(&signing_keys);
                }
                if o == SigOutcome::Valid && form == Form::Reference && forged_ref_validation.is_none() {
                    forged_ref_validation = Some(verify_validation_blob(&flip_validation_signature(&v.validation)));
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

    let keys_with = |kind: &str, forms: &[Form], want: &str| -> usize {
        counts
            .keys()
            .filter(|(k, f, _, o)| *k == kind && forms.contains(f) && *o == want)
            .map(|(_, _, key, _)| key)
            .collect::<HashSet<_>>()
            .len()
    };
    let validators_with = |kind: &str, forms: &[Form]| keys_with(kind, forms, "Valid");
    let seen_form = |form: Form| counts.keys().any(|(_, f, _, _)| *f == form);
    let n_ref = counts.iter().filter(|((_, f, _, _), _)| matches!(f, Form::Reference | Form::Unresolved)).map(|(_, n)| n).sum::<u64>();
    let mut checks = Vec::new();
    // UOV references: every message by an F2 key, resolved or not.
    let is_uov_form = |f: &Form| matches!(f, Form::Uov | Form::Unresolved);
    if uov && expect_no_uov {
        let n_uov = counts.iter().filter(|((_, f, _, _), _)| is_uov_form(f)).map(|(_, n)| n).sum::<u64>();
        let classic = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Classic).map(|(_, n)| n).sum::<u64>();
        checks.push((n_uov == 0, format!("no UOV proposal or validation arrived ({n_uov} did; {classic} classic messages did)")));
    } else if uov {
        let n_uov = counts.iter().filter(|((_, f, _, _), _)| is_uov_form(f)).map(|(_, n)| n).sum::<u64>();
        let want = if uov_on { "Valid" } else { "Unsupported" };
        let forged_want = if uov_on { SigOutcome::Invalid } else { SigOutcome::Unsupported };
        let not_want = counts.iter().filter(|((_, f, _, o), _)| is_uov_form(f) && *o != want).map(|(_, n)| n).sum::<u64>();
        let unresolved = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Unresolved).map(|(_, n)| n).sum::<u64>();
        let forms: &[Form] = &[Form::Uov, Form::Unresolved];
        let (p, v) = (keys_with("proposal", forms, want), keys_with("validation", forms, want));
        checks.push((n_uov > 0 && not_want == 0, format!("every UOV proposal and validation {want} ({n_uov} arrived, {not_want} were not)")));
        checks.push((p >= want_keys, format!("proposals from {p} UOV validators, {want} (want {want_keys})")));
        checks.push((v >= want_keys, format!("validations from {v} UOV validators, {want} (want {want_keys})")));
        if uov_on {
            checks.push((unresolved == 0, format!("every reference resolved through the manifests we hold ({unresolved} did not)")));
        }
        checks.push((forged_uov_proposal == Some(forged_want), format!("a UOV proposal with one signature byte flipped: {forged_uov_proposal:?}")));
        checks.push((forged_uov_validation == Some(forged_want), format!("a UOV validation with one signature byte flipped: {forged_uov_validation:?}")));
        checks.push((short_uov_proposal == Some(forged_want), format!("a UOV proposal with its signature cut to 134 bytes: {short_uov_proposal:?}")));
        checks.push((uov_ref_byte_flipped == Some(SigOutcome::Unsupported), format!("a UOV validation with one byte of its reference flipped (names no manifest we hold): {uov_ref_byte_flipped:?}")));
        checks.push((uov_missing_proposal == Some(SigOutcome::Unsupported), format!("a UOV proposal with its validator's manifest left out: {uov_missing_proposal:?}")));
        checks.push((uov_missing_validation == Some(SigOutcome::Unsupported), format!("a UOV validation with its validator's manifest left out: {uov_missing_validation:?}")));
        checks.push((uov_off_proposal == Some(SigOutcome::Unsupported), format!("the same UOV proposal judged with QuantumUOV off: {uov_off_proposal:?}")));
        checks.push((uov_off_validation == Some(SigOutcome::Unsupported), format!("the same UOV validation judged with QuantumUOV off: {uov_off_validation:?}")));
        checks.push((uov_quantum_profile_proposal == Some(SigOutcome::Unsupported), format!("the same UOV proposal under the quantum profile (an F2 names an ML-DSA-44 key there): {uov_quantum_profile_proposal:?}")));
        checks.push((uov_quantum_profile_validation == Some(SigOutcome::Unsupported), format!("the same UOV validation under the quantum profile: {uov_quantum_profile_validation:?}")));
        // A UOV key is never a node identity (no base58 form): the peer's is classic.
        checks.push((peer_identity.len() == 33, format!("the peer's own identity is a 33-byte classic key ({})", key_label(&peer_identity).1)));
    } else if falcon && expect_no_falcon {
        let n_falcon = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Falcon).map(|(_, n)| n).sum::<u64>();
        let classic = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Classic).map(|(_, n)| n).sum::<u64>();
        checks.push((n_falcon == 0, format!("no Falcon-512 proposal or validation arrived ({n_falcon} did; {classic} classic messages did)")));
    } else if falcon {
        let n_falcon = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Falcon).map(|(_, n)| n).sum::<u64>();
        let want = if falcon_on { "Valid" } else { "Unsupported" };
        let off_want = if falcon_on { SigOutcome::Invalid } else { SigOutcome::Unsupported };
        let not_want = counts.iter().filter(|((_, f, _, o), _)| *f == Form::Falcon && *o != want).map(|(_, n)| n).sum::<u64>();
        let (p, v) = (keys_with("proposal", &[Form::Falcon], want), keys_with("validation", &[Form::Falcon], want));
        checks.push((n_falcon > 0 && not_want == 0, format!("every Falcon-512 proposal and validation {want} ({n_falcon} arrived, {not_want} were not)")));
        checks.push((p >= want_keys, format!("proposals from {p} Falcon-512 keys, {want} (want {want_keys})")));
        checks.push((v >= want_keys, format!("validations from {v} Falcon-512 keys, {want} (want {want_keys})")));
        checks.push((forged_falcon_proposal == Some(off_want), format!("a Falcon proposal with one signature byte flipped: {forged_falcon_proposal:?}")));
        checks.push((forged_falcon_validation == Some(off_want), format!("a Falcon validation with one signature byte flipped: {forged_falcon_validation:?}")));
        checks.push((compressed_falcon_proposal == Some(off_want), format!("a Falcon proposal with its signature's unpadded (compressed) form: {compressed_falcon_proposal:?}")));
        checks.push((falcon_off_proposal == Some(SigOutcome::Unsupported), format!("the same Falcon proposal judged with QuantumFalcon off: {falcon_off_proposal:?}")));
        checks.push((falcon_off_validation == Some(SigOutcome::Unsupported), format!("the same Falcon validation judged with QuantumFalcon off: {falcon_off_validation:?}")));
        checks.push((quantum_only_proposal == Some(SigOutcome::Unsupported), format!("the same Falcon proposal with only Quantum (ML-DSA-44) on: {quantum_only_proposal:?}")));
        checks.push((quantum_only_validation == Some(SigOutcome::Unsupported), format!("the same Falcon validation with only Quantum (ML-DSA-44) on: {quantum_only_validation:?}")));
    } else {
        let bad_pq = counts.iter().filter(|((_, f, _, o), _)| f.is_pq() && *o != "Valid").map(|(_, n)| n).sum::<u64>();
        let pq_forms = [Form::Full, Form::Reference];
        checks.push((bad_pq == 0, format!("every ML-DSA-44 proposal and validation verified, full key or reference ({bad_pq} did not)")));
        checks.push((validators_with("proposal", &pq_forms) >= want_keys, format!("proposals from {} ML-DSA-44 keys (want {want_keys})", validators_with("proposal", &pq_forms))));
        checks.push((validators_with("validation", &pq_forms) >= want_keys, format!("validations from {} ML-DSA-44 keys (want {want_keys})", validators_with("validation", &pq_forms))));
    }
    if !falcon && !uov && (expect_f2 != "yes" || seen_form(Form::Full)) {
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
    if want_pq_identity && falcon {
        checks.push((
            pq::is_falcon_key(&peer_identity),
            format!("the peer's own identity is Falcon-512, and its session signature verified ({})", key_label(&peer_identity).1),
        ));
    } else if want_pq_identity {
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
        "what": if uov {
            "UOV proposals and validations (by 33-byte validator references) received by the engine's own peer code from XRPLF's xrpld (xrplf/alphanet-uov-falcon @8b755aec22) on the private network"
        } else if falcon {
            "Falcon-512 proposals and validations received by the engine's own peer code from XRPLF's xrpld (xrplf/alphanet-uov-falcon @8b755aec22) on the private network"
        } else {
            "ML-DSA-44 proposals and validations received by the engine's own peer code from XRPLF's xrpld (xrplf/quantum @683bd971f0) on the private network, full keys and 33-byte validator references (F2)"
        },
        "peer": peer, "network_id": network_id, "secs": secs, "ran_secs": ran, "stopped_by_file": stopped_by_file,
        "expect_f2": expect_f2, "algo": algo, "quantum": quantum_on, "quantum_falcon": falcon_on,
        "quantum_uov": uov_on, "profile": format!("{profile:?}"),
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
            "falcon_proposal_signature_flipped": opt(forged_falcon_proposal),
            "falcon_validation_signature_flipped": opt(forged_falcon_validation),
            "falcon_proposal_compressed_form": opt(compressed_falcon_proposal),
            "falcon_proposal_quantum_falcon_off": opt(falcon_off_proposal),
            "falcon_validation_quantum_falcon_off": opt(falcon_off_validation),
            "falcon_proposal_only_quantum_on": opt(quantum_only_proposal),
            "falcon_validation_only_quantum_on": opt(quantum_only_validation),
            "uov_proposal_signature_flipped": opt(forged_uov_proposal),
            "uov_validation_signature_flipped": opt(forged_uov_validation),
            "uov_proposal_signature_134_bytes": opt(short_uov_proposal),
            "uov_validation_reference_byte_flipped": opt(uov_ref_byte_flipped),
            "uov_proposal_manifest_missing": opt(uov_missing_proposal),
            "uov_validation_manifest_missing": opt(uov_missing_validation),
            "uov_proposal_quantum_uov_off": opt(uov_off_proposal),
            "uov_validation_quantum_uov_off": opt(uov_off_validation),
            "uov_proposal_quantum_profile": opt(uov_quantum_profile_proposal),
            "uov_validation_quantum_profile": opt(uov_quantum_profile_validation),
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
