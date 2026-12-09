//! Every ledger object and transaction this repository has recorded from the networks, through the codec the engine
//! builds with (2026-12-09: the SDK's 0.9 core, from its 0.1) and the engine's own spelling for it
//! (`canon_for_encode`). Production's test of branch `codec/halcyon-0.9` (4824728), ported (that branch is not merged);
//! this branch's vectors are its base's (06e348b), fewer than production's.
//!
//! - **Objects.** Each vector's pre-state and expected objects are the bytes rippled (or libxrpl) held. Decoded,
//!   re-spelled and encoded again they must be the same bytes: an object's state-tree leaf is SHA-512Half of its bytes
//!   and its key, so a byte-exact round trip of every object leaves every state hash as it was. The MPT objects among
//!   them are the ones the old canon broke under the new codec (`MaximumAmount` 100 written back as 64).
//! - **Transactions.** Mainnet's own transaction blobs (`tests/data`, 1,528) and every vector transaction that carries
//!   its signature and hash: the codec writes the network's bytes (the transaction ID is the recorded one), and the
//!   mempool finds each signature genuine and no field unknown.

use serde_json::Value;
use xrpl_core::codec::{decode_transaction_binary, encode_transaction_json};
use xrpl_node::mempool::{validate_transaction, ValidationResult};
use xrpl_node::native_apply::canon_for_encode;

fn dir(sub: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join(sub)
}

fn files(sub: &str, ext: &str) -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir(sub))
        .expect("the directory")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == ext))
        .collect();
    v.sort();
    v
}

fn round_trip(bytes: &[u8]) -> Result<(), String> {
    let mut v = decode_transaction_binary(bytes).map_err(|e| format!("decode: {e:?}"))?;
    canon_for_encode(&mut v);
    let back = encode_transaction_json(&v).map_err(|e| format!("encode: {e:?}"))?;
    if back != bytes {
        return Err(format!("encodes to other bytes: {}", hex::encode_upper(&back)));
    }
    Ok(())
}

#[test]
fn every_recorded_ledger_object_round_trips_byte_exactly() {
    let (mut objects, mut mpt) = (0usize, 0usize);
    let mut bad = Vec::new();
    for path in files("vectors", "json") {
        let text = std::fs::read_to_string(&path).expect("vector");
        let Ok(Value::Object(v)) = serde_json::from_str::<Value>(&text) else { continue };
        for section in ["pre", "expect"] {
            let Some(Value::Object(map)) = v.get(section) else { continue };
            for (key, hexed) in map {
                let Some(bytes) = hexed.as_str().filter(|s| !s.is_empty()).and_then(|s| hex::decode(s).ok()) else {
                    continue;
                };
                objects += 1;
                // MPTokenIssuance (0x007E) and MPToken (0x007F): LedgerEntryType 0x11 first.
                if bytes.starts_with(&[0x11, 0x00, 0x7E]) || bytes.starts_with(&[0x11, 0x00, 0x7F]) {
                    mpt += 1;
                }
                if let Err(e) = round_trip(&bytes) {
                    bad.push(format!("{} {section} {key}: {e}", path.file_name().unwrap_or_default().to_string_lossy()));
                }
            }
        }
    }
    println!("{objects} recorded objects ({mpt} MPTokenIssuance/MPToken) round-trip byte-exactly; {} do not", bad.len());
    assert!(objects > 100_000 && mpt > 100, "the corpus: {objects} objects, {mpt} MPT objects");
    assert!(bad.is_empty(), "{} objects do not round-trip, e.g.\n{}", bad.len(), bad[..bad.len().min(20)].join("\n"));
}

/// A refusal the mempool gives a genuine transaction on purpose: its local fee cap (10 XRP).
fn local_policy(reason: &str) -> bool {
    reason.starts_with("fee too high")
}

#[test]
fn every_recorded_transaction_is_the_networks_and_valid_in_the_mempool() {
    let mut bad = Vec::new();
    let (mut mainnet, mut vectors, mut capped) = (0usize, 0usize, 0usize);
    let mut judge = |what: String, blob: &[u8], bad: &mut Vec<String>| match validate_transaction(blob).0 {
        ValidationResult::Valid => {}
        ValidationResult::Invalid(r) if local_policy(&r) => capped += 1,
        ValidationResult::Invalid(r) => bad.push(format!("{what}: {r}")),
        // This branch's mempool can hold a transaction (a ter/tel result); with no state reader nothing should be.
        ValidationResult::Held(r) => bad.push(format!("{what}: held, {r}")),
    };
    for path in files("data", "txt").into_iter().filter(|p| p.to_string_lossy().ends_with("_blobs.txt")) {
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        for line in std::fs::read_to_string(&path).expect("blobs").lines().filter(|l| !l.trim().is_empty()) {
            let blob = hex::decode(line.split_whitespace().last().unwrap_or("")).expect("hex");
            mainnet += 1;
            if let Err(e) = round_trip(&blob) {
                bad.push(format!("{name}: {e}"));
            }
            judge(name.clone(), &blob, &mut bad);
        }
    }
    for path in files("vectors", "json") {
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let Ok(v) = serde_json::from_str::<Value>(&std::fs::read_to_string(&path).expect("vector")) else { continue };
        let Some(mut tx) = v.get("tx").filter(|t| t.get("TxnSignature").is_some()).cloned() else { continue };
        let Some(hash) = tx.as_object_mut().and_then(|o| o.remove("hash")) else { continue };
        let blob = match encode_transaction_json(&tx) {
            Ok(b) => b,
            Err(e) => {
                bad.push(format!("{name}: encode {e:?}"));
                continue;
            }
        };
        // A mutant (a factor applied to its amounts, run unsigned) is not the network's: its ID differs.
        if xrpl_node::mempool::validate::transaction_hash(&blob).0 != hex::decode(hash.as_str().unwrap_or("")).unwrap_or_default()[..] {
            continue;
        }
        vectors += 1;
        judge(name, &blob, &mut bad);
    }
    println!("{mainnet} mainnet blobs and {vectors} vector transactions: the network's bytes, Valid ({capped} over the local fee cap); {} not", bad.len());
    assert!(mainnet > 1_000 && vectors > 1_000, "the corpus: {mainnet} mainnet blobs, {vectors} vector transactions");
    assert!(bad.is_empty(), "{} refused or not the network's, e.g.\n{}", bad.len(), bad[..bad.len().min(20)].join("\n"));
}
