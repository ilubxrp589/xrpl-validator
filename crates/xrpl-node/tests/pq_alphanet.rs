//! Branch `pq/algorithms`: XRPLF's public AlphaNet (network 24100), heard by the engine's own peer code as a listen-only
//! peer on 2026-12-08 (`examples/pq_peer_listen.rs`, the lab's `alphanet/listen.sh`). AlphaNet's six validators sign
//! with Falcon-512 master and signing keys; its list publisher signs with Falcon-512 too.
//!   cargo test -p xrpl-node --features pq --test pq_alphanet -- --nocapture --test-threads 1
//! Real data (`tests/vectors/pq_alphanet_live_2026-12-08.json`): AlphaNet's validator list as its site served it during
//! the run, ten consecutive ledgers' validations from all six validators and thirty of their proposals as the engine
//! received them, and AlphaNet's own RPC `ledger` hash for each of those ledgers.
//!
//! The whole capture (about 45 minutes) is checked by the ignored test, given its path:
//!   PQ_ALPHANET_CAPTURE=/path/capture.json cargo test -p xrpl-node --features pq --test pq_alphanet -- --ignored --nocapture
#![cfg(feature = "pq")]

use std::sync::Mutex;

use serde_json::Value;
use xrpl_node::consensus::sig_verify::{split_validation_blob, verify_proposal, verify_validation_blob, SigOutcome};
use xrpl_node::consensus_record::parse_validation;
use xrpl_node::own_validated::Tally;
use xrpl_node::pq;
use xrpl_node::unl_verify::verify_vl_at;

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    rules(None);
    g
}

/// AlphaNet's amendments, as its validated ledger enables them (the run read them from its Amendments object): Quantum,
/// QuantumFalcon, QuantumUOV, OnChainManifests; `None` follows the ledger again.
fn rules(on: Option<bool>) {
    pq::force_quantum(on);
    pq::force_quantum_falcon(on);
    pq::force_quantum_uov(on);
    pq::force_on_chain_manifests(on);
    pq::force_profile(on.map(|_| pq::Profile::AlphaNet));
    xrpl_node::manifests::reset();
}

fn hx(v: &Value) -> Vec<u8> {
    hex::decode(v.as_str().expect("a hex string")).expect("hex")
}

fn flip(b: &[u8], at: usize) -> Vec<u8> {
    let mut b = b.to_vec();
    b[at] ^= 0x01;
    b
}

fn at(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).position(|w| w == needle).expect("present")
}

fn proposal(p: &Value, sig: &[u8], seq_delta: u32) -> SigOutcome {
    verify_proposal(
        &hx(&p["node_pub_key"]),
        sig,
        p["propose_seq"].as_u64().unwrap() as u32 + seq_delta,
        p["close_time"].as_u64().unwrap() as u32,
        &hx(&p["previous_ledger"]),
        &hx(&p["tx_set_hash"]),
    )
}

/// Every message of a capture (`validations`, `proposals`): Valid, and Invalid with one byte flipped in its signature,
/// in the ledger hash it names (validations) or with another sequence (proposals), and in its signing key. Returns the
/// numbers checked.
fn check_messages(vals: &[Value], props: &[Value]) -> (usize, usize) {
    for v in vals {
        let blob = hx(&v["data"]);
        assert_eq!(verify_validation_blob(&blob), SigOutcome::Valid, "ledger {}", v["ledger_seq"]);
        let s = split_validation_blob(&blob).unwrap();
        assert!(pq::is_falcon_key(&s.signing_pub_key) && s.signature.len() == 666);
        let ledger_hash = parse_validation(&blob, 0).unwrap().ledger_hash;
        for (what, i) in [("signature", at(&blob, &s.signature) + 333), ("ledger hash", at(&blob, &ledger_hash) + 7), ("signing key", at(&blob, &s.signing_pub_key) + 400)] {
            assert_eq!(verify_validation_blob(&flip(&blob, i)), SigOutcome::Invalid, "a flipped {what} byte");
        }
    }
    for p in props {
        let sig = hx(&p["signature"]);
        assert_eq!(proposal(p, &sig, 0), SigOutcome::Valid);
        assert!(pq::is_falcon_key(&hx(&p["node_pub_key"])) && sig.len() == 666);
        assert_eq!(proposal(p, &flip(&sig, 333), 0), SigOutcome::Invalid, "a flipped signature byte");
        assert_eq!(proposal(p, &sig, 1), SigOutcome::Invalid, "another sequence");
        let mut key = hx(&p["node_pub_key"]);
        key[400] ^= 1;
        let o = verify_proposal(&key, &sig, p["propose_seq"].as_u64().unwrap() as u32, p["close_time"].as_u64().unwrap() as u32, &hx(&p["previous_ledger"]), &hx(&p["tx_set_hash"]));
        assert_eq!(o, SigOutcome::Invalid, "a flipped key byte");
    }
    (vals.len(), props.len())
}

/// The engine's tally over `vals`, against the list's validators.
fn tally(list: &Value, vals: &[Value], fetched: u64) -> Tally {
    let v = verify_vl_at(list, Some(list["public_key"].as_str().unwrap()), fetched).expect("the list verifies");
    let mut t = Tally::default();
    t.set_unl(&v.entries.iter().map(|e| (e.public_key.clone(), e.signing_key.clone())).collect::<Vec<_>>());
    for x in vals {
        let blob = hx(&x["data"]);
        if verify_validation_blob(&blob) == SigOutcome::Valid {
            let p = parse_validation(&blob, 0).unwrap();
            t.vote(&p.signing_key, p.ledger_seq, p.ledger_hash, p.full, 0);
        }
    }
    t
}

#[test]
fn alphanet_live_messages_verify_and_the_tally_validates_alphanets_ledgers() {
    let _g = serial();
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/pq_alphanet_live_2026-12-08.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(p).expect("vectors")).expect("json");
    let list = &v["vl"];
    let fetched = v["fetched_ripple_time"].as_u64().unwrap();
    let vals = v["validations"].as_array().unwrap();
    let props = v["proposals"].as_array().unwrap();
    let ledgers = v["ledgers"].as_array().unwrap();
    rules(Some(true));
    let ok = verify_vl_at(list, Some(list["public_key"].as_str().unwrap()), fetched).expect("AlphaNet's list verifies");
    assert_eq!((ok.entries.len(), ok.manifests_rejected, ok.masters_waiting), (6, 0, 0));
    assert!(ok.entries.iter().all(|e| e.signing_key.is_some()));
    let (nv, np) = check_messages(vals, props);
    assert_eq!((nv, np), (60, 30));
    // Every validation's signing key is one the list's manifests give.
    let signing: Vec<Vec<u8>> = ok.entries.iter().map(|e| hex::decode(e.signing_key.as_ref().unwrap()).unwrap()).collect();
    assert!(vals.iter().all(|x| signing.contains(&split_validation_blob(&hx(&x["data"])).unwrap().signing_pub_key)));
    assert!(props.iter().all(|p| signing.contains(&hx(&p["node_pub_key"]))));
    // The tally: all six validators on each of the ten ledgers, on the hash AlphaNet's RPC gives.
    let t = tally(list, vals, fetched);
    assert_eq!(t.quorum(), 5, "6 validators: quorum 5, as AlphaNet's server_info says");
    for l in ledgers {
        let seq = l["ledger_index"].as_u64().unwrap() as u32;
        let rpc: [u8; 32] = hx(&l["rpc_ledger_hash"]).try_into().unwrap();
        assert_eq!(t.count(seq, &rpc), 6, "ledger {seq}: all six on AlphaNet's hash");
    }
    // Before QuantumFalcon: every message Unsupported, and the list refused.
    rules(Some(false));
    for x in vals {
        assert_eq!(verify_validation_blob(&hx(&x["data"])), SigOutcome::Unsupported);
    }
    for p in props {
        assert_eq!(proposal(p, &hx(&p["signature"]), 0), SigOutcome::Unsupported);
    }
    assert!(verify_vl_at(list, None, fetched).is_err());
    rules(None);
    println!("AlphaNet live: the list (6 Falcon validators) verifies; 60 validations and 30 proposals Valid, every flipped byte Invalid; the tally counts all 6 on each of the 10 ledgers, on AlphaNet's RPC hash; before QuantumFalcon all Unsupported");
}

/// The whole capture of the run (not in the repository: about 45 minutes, tens of MB): every message Valid, every
/// flipped byte Invalid, and the tally on every ledger the run's record says reached quorum, on that hash.
#[test]
#[ignore]
fn alphanet_whole_capture() {
    let _g = serial();
    let Ok(path) = std::env::var("PQ_ALPHANET_CAPTURE") else { panic!("set PQ_ALPHANET_CAPTURE to the run's capture.json") };
    let cap: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let list: Value = serde_json::from_str(&std::fs::read_to_string(std::env::var("PQ_ALPHANET_VL").expect("set PQ_ALPHANET_VL to the run's vl.json")).unwrap()).unwrap();
    rules(Some(true));
    let vals = cap["validations"].as_array().unwrap();
    let props = cap["proposals"].as_array().unwrap();
    let (nv, np) = check_messages(vals, props);
    // The tally keeps 256 ledgers, so each ledger's count is read as its validations arrive.
    let fetched = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 946_684_800;
    let v = verify_vl_at(&list, Some(list["public_key"].as_str().unwrap()), fetched).expect("the list verifies");
    let mut t = Tally::default();
    t.set_unl(&v.entries.iter().map(|e| (e.public_key.clone(), e.signing_key.clone())).collect::<Vec<_>>());
    let validated = cap["tally"]["validated"].as_array().unwrap();
    let want: std::collections::HashMap<u32, [u8; 32]> =
        validated.iter().map(|l| (l["ledger_index"].as_u64().unwrap() as u32, hx(&l["ledger_hash"]).try_into().unwrap())).collect();
    let mut best: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for x in vals {
        let p = parse_validation(&hx(&x["data"]), 0).unwrap();
        t.vote(&p.signing_key, p.ledger_seq, p.ledger_hash, p.full, 0);
        if let Some(h) = want.get(&p.ledger_seq) {
            let n = t.count(p.ledger_seq, h);
            let b = best.entry(p.ledger_seq).or_default();
            *b = (*b).max(n);
        }
    }
    assert!(want.keys().all(|s| best.get(s).is_some_and(|n| *n >= 5)), "every ledger the run validated reaches quorum again");
    rules(None);
    println!("the whole capture: {nv} validations and {np} proposals Valid, each with three flipped bytes Invalid; the tally at quorum on all {} ledgers", validated.len());
}
