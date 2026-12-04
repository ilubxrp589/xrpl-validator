//! A listen-only peer for the post-quantum private network (test branch `pq/verify-dilithium`, feature `pq`).
//!
//! Connects to one xrpld through the engine's own peer handshake, answers pings, sends nothing else, and runs
//! every proposal and validation it receives through the engine's own checks (`verify_proposal`,
//! `verify_validation_blob`) for `--secs` seconds. Writes what it saw (`--out`), with each distinct proposal and
//! validation as received, so the offline tests can replay them.
//!   cargo run -p xrpl-node --features pq --example pq_peer_listen -- \
//!     --peer 127.0.0.1:15911 --network-id 24199 --secs 60 --out pq-peer-capture.json
//! Exit 0 only when every ML-DSA-44 proposal and validation verified, each kind came from at least `--want-keys`
//! distinct ML-DSA-44 keys, and a one-byte forgery of each kind was refused. `--want-pq-identity` also requires the
//! peer's own node identity to be ML-DSA-44 (the handshake verified its ML-DSA session signature).

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio_util::codec::Framed;
use xrpl_node::consensus::sig_verify::{split_validation_blob, verify_proposal, verify_validation_blob, SigOutcome};
use xrpl_node::peer::{codec::MessageCodec, handshake::outbound_handshake, identity::NodeIdentity, message::PeerMessage, protocol};
use xrpl_node::pq;

fn key_label(key: &[u8]) -> String {
    let kind = if pq::is_dilithium_key(key) { "ML-DSA-44" } else { "classic" };
    format!("{kind} {}…", hex::encode_upper(&key[..key.len().min(6)]))
}

fn outcome(o: SigOutcome) -> &'static str {
    match o {
        SigOutcome::Valid => "Valid",
        SigOutcome::Invalid => "Invalid",
        SigOutcome::Unsupported => "Unsupported",
    }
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

    // This listener holds no ledger, so it cannot read Quantum from an Amendments object. Like rippled's
    // `[features] Quantum` (or XRPL_FEATURE_QUANTUM=1 here), it is told Quantum is on.
    // `--quantum off` shows the other side: before Quantum the handshake refuses an ML-DSA-44 peer identity.
    pq::force_quantum(Some(arg("--quantum", "on") != "off"));

    // The node identity builds rustls configs: pick the process-wide provider first, as the engine does.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let identity = NodeIdentity::generate()?;
    let hs = outbound_handshake(&peer, &identity, network_id).await?;
    let peer_identity = hs.peer_public_key.clone();
    println!("connected to {peer} (network {network_id}) through the engine's handshake; the peer's identity is {} ({} bytes)", key_label(&peer_identity), peer_identity.len());
    let mut framed = Framed::new(hs.stream, MessageCodec);
    framed.read_buffer_mut().extend_from_slice(&hs.remaining_bytes);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    let mut counts: BTreeMap<(&'static str, String, &'static str), u64> = BTreeMap::new();
    let mut other: BTreeMap<&'static str, u64> = BTreeMap::new();
    let (mut proposals, mut validations) = (Vec::new(), Vec::new());
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let (mut forged_proposal, mut forged_validation) = (None, None);

    while let Ok(next) = tokio::time::timeout_at(deadline, framed.next()).await {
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
                let o = verify_proposal(&p.node_pub_key, &p.signature, p.propose_seq, p.close_time, &p.previousledger, &p.current_tx_hash);
                *counts.entry(("proposal", key_label(&p.node_pub_key), outcome(o))).or_default() += 1;
                if o == SigOutcome::Valid && forged_proposal.is_none() && pq::is_dilithium_key(&p.node_pub_key) {
                    let mut bad = p.signature.clone();
                    bad[1000] ^= 0x01;
                    let f = verify_proposal(&p.node_pub_key, &bad, p.propose_seq, p.close_time, &p.previousledger, &p.current_tx_hash);
                    forged_proposal = Some(f);
                }
                if seen.insert(p.signature.clone()) {
                    proposals.push(json!({
                        "node_pub_key": hex::encode_upper(&p.node_pub_key),
                        "signature": hex::encode_upper(&p.signature),
                        "propose_seq": p.propose_seq,
                        "close_time": p.close_time,
                        "previous_ledger": hex::encode_upper(&p.previousledger),
                        "tx_set_hash": hex::encode_upper(&p.current_tx_hash),
                        "outcome": outcome(o),
                    }));
                }
            }
            PeerMessage::Validation(v) => {
                let o = verify_validation_blob(&v.validation);
                let key = split_validation_blob(&v.validation).map(|s| s.signing_pub_key).unwrap_or_default();
                *counts.entry(("validation", key_label(&key), outcome(o))).or_default() += 1;
                if o == SigOutcome::Valid && forged_validation.is_none() && pq::is_dilithium_key(&key) {
                    let mut bad = v.validation.clone();
                    let at = bad.len() - 1000;
                    bad[at] ^= 0x01;
                    forged_validation = Some(verify_validation_blob(&bad));
                }
                if seen.insert(v.validation.clone()) {
                    validations.push(json!({"data": hex::encode_upper(&v.validation), "outcome": outcome(o)}));
                }
            }
            m => *other.entry(m.name()).or_default() += 1,
        }
    }

    println!("\nwhat arrived in {secs} s, as the engine judged it:");
    for ((kind, key, o), n) in &counts {
        println!("  {kind:<10} {key:<24} {o:<11} {n}");
    }
    println!("  other messages: {other:?}");
    let pq_keys = |kind: &str| -> usize {
        counts.keys().filter(|(k, key, o)| *k == kind && key.starts_with("ML-DSA") && *o == "Valid").map(|(_, key, _)| key).collect::<HashSet<_>>().len()
    };
    let bad_pq = counts.iter().filter(|((_, key, o), _)| key.starts_with("ML-DSA") && *o != "Valid").map(|(_, n)| n).sum::<u64>();
    let mut checks = vec![
        (bad_pq == 0, format!("every ML-DSA-44 proposal and validation verified ({bad_pq} did not)")),
        (pq_keys("proposal") >= want_keys, format!("proposals from {} ML-DSA-44 keys (want {want_keys})", pq_keys("proposal"))),
        (pq_keys("validation") >= want_keys, format!("validations from {} ML-DSA-44 keys (want {want_keys})", pq_keys("validation"))),
        (forged_proposal == Some(SigOutcome::Invalid), format!("a proposal with one signature byte flipped: {forged_proposal:?}")),
        (forged_validation == Some(SigOutcome::Invalid), format!("a validation with one signature byte flipped: {forged_validation:?}")),
    ];
    if want_pq_identity {
        checks.push((
            pq::is_dilithium_key(&peer_identity),
            format!("the peer's own identity is ML-DSA-44, and its session signature verified ({})", key_label(&peer_identity)),
        ));
    }
    let mut failed = 0;
    for (ok, what) in &checks {
        println!("  {} {what}", if *ok { "ok  " } else { "FAIL" });
        failed += usize::from(!ok);
    }
    let record = json!({
        "what": "ML-DSA-44 proposals and validations received by the engine's own peer code from XRPLF's xrpld (xrplf/quantum @ee54310ad4) on the private Dilithium network",
        "peer": peer, "network_id": network_id, "secs": secs,
        "peer_identity": hex::encode_upper(&peer_identity),
        "counts": counts.iter().map(|((k, key, o), n)| json!({"kind": k, "key": key, "outcome": o, "n": n})).collect::<Vec<_>>(),
        "proposals": proposals, "validations": validations, "failed_checks": failed,
    });
    std::fs::write(&out, serde_json::to_string_pretty(&record)?)?;
    println!("{}: {} distinct proposals, {} distinct validations → {out}", if failed == 0 { "PASS" } else { "FAIL" }, record["proposals"].as_array().map_or(0, Vec::len), record["validations"].as_array().map_or(0, Vec::len));
    std::process::exit(i32::from(failed != 0));
}
