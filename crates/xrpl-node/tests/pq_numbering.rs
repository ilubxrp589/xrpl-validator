//! Feature `pq`: the numbering the mempool reads a transaction with, per profile (2026-12-09, the switch to the SDK's
//! codec; `src/numbering.rs`, `docs/post-quantum/codec-switch-2026-12-09.md`).
//!
//! - AlphaNet's numbering (its `server_definitions`, bundled in the SDK) holds every item of AUF's (`xrplf/alphanet-uov-
//!   falcon` @8b755aec22, the one post-quantum branch in AlphaNet's composed build) at the same number, and 241 fields
//!   more: those of the other 24 branches composed into AlphaNet. `tests/vectors/server_definitions_auf_8b755ae_
//!   2026-12-09.json` is AUF's own answer (`server_definitions` of a standalone xrpld built from 8b755aec22, run by the
//!   SDK's end-to-end tests on 2026-12-09), hash `9A4F67BD…6C17`.
//! - The mempool refuses a field its numbering does not hold, as xrpld refuses a field it does not know: with AlphaNet's
//!   numbering a field of AlphaNet's other branches (`VoteLockedAmount`, UInt64 253) is read; with AUF's own, given as
//!   the network's numbering (`numbering::set`), it is "Unknown field", as an xrpld of AUF refuses it. rippled 3.5.0's
//!   own fields (`IssuerEncryptionKey`, Blob 35; `SubscriptionDate`, UInt32 75: the AlphaNet soak's findings 2 and 3)
//!   are in every numbering now.
//! - Under the Quantum profile the develop numbering: AlphaNet's post-quantum fields are no fields there (VL 246), the
//!   develop ones are (VL 52).
//!   cargo test -p xrpl-node --features pq --test pq_numbering -- --test-threads 1
#![cfg(feature = "pq")]

use std::sync::{Mutex, MutexGuard};

use serde_json::Value;
use xrpl_core::crypto::secp256k1;
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_node::mempool::{validate_transaction_with_state, ValidationResult};
use xrpl_node::{numbering, pq};

static SERIAL: Mutex<()> = Mutex::new(());
fn serial(profile: pq::Profile) -> MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    pq::force_profile(Some(profile));
    pq::set_network_id(0);
    numbering::set(None);
    g
}

fn auf_path() -> String {
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/server_definitions_auf_8b755ae_2026-12-09.json").to_string()
}

const AUF_HASH: &str = "9A4F67BD40583847054D372621B19705DE02DEF479BA644F8B2FCA5B597E6C17";

/// AUF's answer, hash-checked; every item of it is AlphaNet's at the same number; AlphaNet has more.
#[test]
fn aufs_numbering_is_alphanets_less_the_other_branches() {
    let _g = serial(pq::Profile::AlphaNet);
    let auf = numbering::from_server_definitions_file(&auf_path()).expect("AUF's answer, hash-checked");
    assert_eq!(auf.hash(), Some(AUF_HASH));
    assert_eq!(auf.profile(), Some(xrpl_core::codec::definitions::Profile::AlphaNet), "PQKeySet 242");
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(auf_path()).unwrap()).unwrap();
    let r = &raw["result"];
    let alphanet = numbering::alphanet();
    let mut no_code = Vec::new();
    for f in r["FIELDS"].as_array().unwrap() {
        let name = f[0].as_str().unwrap();
        // `Invalid` (nth -1) and `Generic` (type Unknown) are no wire fields: the codec keeps no code for them.
        let Some(a) = auf.field(name) else {
            no_code.push(name);
            continue;
        };
        let b = alphanet.field(name).unwrap_or_else(|| panic!("{name} in AlphaNet's"));
        assert_eq!((a.type_code, a.field_code, a.is_signing, a.is_vl_encoded), (b.type_code, b.field_code, b.is_signing, b.is_vl_encoded), "{name}");
    }
    assert_eq!(no_code, ["Invalid", "Generic"]);
    for (name, code) in r["TRANSACTION_TYPES"].as_object().unwrap() {
        if let Some(c) = code.as_i64().filter(|c| *c >= 0) {
            assert_eq!(i64::from(alphanet.transaction_type_code(name).unwrap()), c, "{name}");
        }
    }
    for (name, code) in r["TRANSACTION_RESULTS"].as_object().unwrap() {
        assert_eq!(i64::from(alphanet.transaction_result_code(name).unwrap()), code.as_i64().unwrap(), "{name}");
    }
    let an: Value = serde_json::from_str(xrpl_core::codec::definitions::ALPHANET_DEFINITIONS_JSON).unwrap();
    let (n_auf, n_an) = (r["FIELDS"].as_array().unwrap().len(), an["FIELDS"].as_array().unwrap().len());
    println!("AUF {n_auf} fields, AlphaNet {n_an}: {} more", n_an - n_auf);
    // The SDK's copy is AlphaNet's build c755b98 since its commit 8b14d3a (2026-12-23): the same fields as the engine's own.
    assert_eq!(n_an - n_auf, 244, "the fields of AlphaNet's 24 other branches");
    let own: Value = serde_json::from_str(numbering::ALPHANET_C755B98_JSON).unwrap();
    assert_eq!(own.get("result").unwrap_or(&own)["FIELDS"].as_array().unwrap().len(), n_an);
    // The two the soak found, in both; AlphaNet's other branches' field in AlphaNet's only.
    for defs in [&auf, alphanet] {
        assert_eq!(defs.field_by_id(7, 35).map(|f| f.name.as_str()), Some("IssuerEncryptionKey"));
        assert_eq!(defs.field_by_id(2, 75).map(|f| f.name.as_str()), Some("SubscriptionDate"));
    }
    assert_eq!(alphanet.field_by_id(3, 253).map(|f| f.name.as_str()), Some("VoteLockedAmount"));
    assert!(auf.field_by_id(3, 253).is_none());
}

/// A field's header (`STObject` field ID): type and field codes, each in the low nibble or a byte of its own.
fn header(t: u8, f: u8) -> Vec<u8> {
    match (t < 16, f < 16) {
        (true, true) => vec![(t << 4) | f],
        (false, true) => vec![f, t],
        (true, false) => vec![t << 4, f],
        (false, false) => vec![0, t, f],
    }
}

/// A Payment of 1 XRP from the account of secp256k1 seed 0x31 with `extra` fields, single-signed, from its fields.
fn payment(extra: Vec<(u8, u8, Vec<u8>)>) -> Vec<u8> {
    let (sk, pk) = secp256k1::derive_keypair(&[0x31; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let id = public_key_to_account_id(&pk);
    let drops = |d: u64| (0x4000_0000_0000_0000u64 | d).to_be_bytes().to_vec();
    let mut fields = vec![
        (1, 2, 0u16.to_be_bytes().to_vec()),
        (2, 2, vec![0, 0, 0, 0]),
        (2, 4, 5u32.to_be_bytes().to_vec()),
        (6, 1, drops(1_000_000)),
        (6, 8, drops(12)),
        (8, 1, [vec![20], id.to_vec()].concat()),
        (8, 3, [vec![20], vec![0x99; 20]].concat()),
        (7, 3, [vec![33], pk.clone()].concat()),
    ];
    fields.extend(extra);
    let sorted = |f: &mut Vec<(u8, u8, Vec<u8>)>| {
        f.sort_by_key(|x| (x.0, x.1));
        f.iter().flat_map(|(t, n, v)| [header(*t, *n), v.clone()].concat()).collect::<Vec<u8>>()
    };
    let sig = secp256k1::sign(&sk, &sha512_half(&[&b"STX\0"[..], &sorted(&mut fields.clone())].concat())).unwrap();
    fields.push((7, 4, [vec![sig.len() as u8], sig].concat()));
    sorted(&mut fields)
}

fn judge(blob: &[u8]) -> ValidationResult {
    validate_transaction_with_state(blob, &|_: &[u8; 32]| None).0
}

/// The mempool reads with the network's numbering: a field AlphaNet's build has and AUF's does not is read under
/// AlphaNet's numbering and refused under AUF's own, as each xrpld does; rippled 3.5.0's fields are read under both.
#[test]
fn the_mempool_reads_with_the_networks_numbering() {
    let _g = serial(pq::Profile::AlphaNet);
    let vote = payment(vec![(3, 253, 5u64.to_be_bytes().to_vec())]);
    let key = payment(vec![(7, 35, [vec![33], vec![0x02; 33]].concat())]);
    let date = payment(vec![(2, 75, 7u32.to_be_bytes().to_vec())]);
    // AlphaNet's numbering (the profile's): every one read, the signature checked over the bytes.
    // xrpld c755b98's set since 2026-12-21 (`docs/post-quantum/key-moves-2026-12-21.md`); from 2026-12-14 (Lether L2)
    // 5f17c29's, the SDK's bundled one plus ConfidentialAdds, to which c755b98's only adds.
    assert_eq!(numbering::active().hash(), Some("2E6A6538037E37F408722A0553C1A120C6E38DFBB927886E1B99A0D1C1824065"));
    // Read, and named: a Payment has none of them (`applyTemplate`).
    for (b, name) in [(&vote, "VoteLockedAmount"), (&key, "IssuerEncryptionKey"), (&date, "SubscriptionDate")] {
        assert_eq!(judge(b), ValidationResult::Invalid(format!("invalidTransaction: Field '{name}' found in disallowed location.")));
    }
    // A field a Payment has, and a byte of it flipped (the signature covers it): a forgery, judged as one.
    let tagged = payment(vec![(2, 14, 7u32.to_be_bytes().to_vec())]);
    assert_eq!(judge(&tagged), ValidationResult::Valid);
    let mut other_tag = tagged.clone();
    let at = other_tag.windows(5).position(|w| w == [0x2E, 0, 0, 0, 7]).unwrap() + 4;
    other_tag[at] ^= 1;
    assert_eq!(judge(&other_tag), ValidationResult::Invalid("signature verification failed".into()));
    let mut forged = vote.clone();
    let at = forged.windows(2).position(|w| w == [0x30, 0xFD]).unwrap() + 9;
    forged[at] ^= 1;
    // AUF's own numbering, given as the network's: VoteLockedAmount is no field there.
    numbering::set(Some(numbering::from_server_definitions_file(&auf_path()).unwrap()));
    assert_eq!(numbering::active().hash(), Some(AUF_HASH));
    assert_eq!(judge(&vote), ValidationResult::Invalid("invalidTransaction: Unknown field (type 3, field 253)".into()));
    assert_eq!(judge(&forged), ValidationResult::Invalid("invalidTransaction: Unknown field (type 3, field 253)".into()));
    for b in [&key, &date] {
        assert_eq!(judge(b), ValidationResult::Valid);
    }
    numbering::set(None);
}

/// The Quantum profile reads with the develop numbering: AlphaNet's post-quantum field codes are no field there.
#[test]
fn the_quantum_profile_reads_with_the_develop_numbering() {
    let _g = serial(pq::Profile::Quantum);
    let d = numbering::active();
    assert_eq!(d.transaction_type_code("PQKeySet").unwrap(), 96);
    assert!(d.field_by_id(7, 52).is_some() && d.field_by_id(7, 246).is_none());
    let blob = payment(vec![(7, 246, vec![2, 0xF0, 0x01])]);
    assert_eq!(judge(&blob), ValidationResult::Invalid("invalidTransaction: Unknown field (type 7, field 246)".into()));
    for b in [payment(vec![(7, 35, [vec![33], vec![0x02; 33]].concat())]), payment(vec![(2, 75, 7u32.to_be_bytes().to_vec())])] {
        assert_eq!(judge(&b), ValidationResult::Valid);
    }
    pq::force_profile(None);
}
