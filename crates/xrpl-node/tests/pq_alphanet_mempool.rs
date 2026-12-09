//! Branch `pq/alphanet-live`, merged into `pq/algorithms` on 2026-12-09: real transactions of XRPLF's public AlphaNet
//! (network 24100) through the engine's mempool (`mempool::validate_transaction`), each against AlphaNet's own state,
//! beside what AlphaNet did with it. 2026-12-09: the lab's `alphanet/soak-2026-12-09.md` (an eight-hour listen-only
//! soak, and a replay of ledgers still in AlphaNet's history); `docs/post-quantum/alphanet-soak-2026-12-09.md` here.
//! The soak ran `38bb3f31`'s mempool; where this branch judges differently on purpose, [`changed_since_live`] names why.
//!   cargo test -p xrpl-node --features pq --test pq_alphanet_mempool -- --nocapture --test-threads 1
//!
//! The vectors (`tests/vectors/pq_alphanet_mempool_2026-12-09.json`): each transaction's bytes, the ledger its check
//! was pinned to (the newest validated ledger when it arrived; for a replayed one, the ledger before the one that holds
//! it), every ledger entry that check read (as AlphaNet's RPC served it, binary; null where the ledger holds none), the
//! engine's verdict then, and AlphaNet's outcome (applied with its result, or never validated). AlphaNet had Quantum,
//! QuantumFalcon, QuantumUOV and OnChainManifests enabled throughout.
#![cfg(feature = "pq")]

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::Value;
use xrpl_node::mempool::pq_tx::held_no_pq_key;
use xrpl_node::mempool::validate::{transaction_hash, validate_transaction_with_state};
use xrpl_node::mempool::ValidationResult;
use xrpl_node::pq;

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    alphanet();
    g
}

/// AlphaNet's profile and network ID, and its four post-quantum amendments enabled, as every vector's ledger had them.
fn alphanet() {
    pq::force_profile(Some(pq::Profile::AlphaNet));
    pq::set_network_id(24_100);
    pq::force_quantum(Some(true));
    pq::force_quantum_falcon(Some(true));
    pq::force_quantum_uov(Some(true));
    pq::force_on_chain_manifests(Some(true));
}

fn vectors() -> Value {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/pq_alphanet_mempool_2026-12-09.json");
    serde_json::from_str(&std::fs::read_to_string(p).expect("vectors")).expect("json")
}

fn hx(v: &Value) -> Vec<u8> {
    hex::decode(v.as_str().expect("a hex string")).expect("hex")
}

type State = HashMap<[u8; 32], Vec<u8>>;

/// The entries a vector's check read, by key (an entry the ledger did not hold is left out: "not found").
fn state_of(v: &Value, t: &Value) -> State {
    let mut s = State::new();
    for (k, digest) in t["state"].as_object().expect("state") {
        if let Some(d) = digest.as_str() {
            let key: [u8; 32] = hex::decode(k).expect("key").try_into().expect("32 bytes");
            s.insert(key, hx(&v["entries"][d]));
        }
    }
    s
}

fn judge(blob: &[u8], s: &State) -> ValidationResult {
    validate_transaction_with_state(blob, &|k: &[u8; 32]| s.get(k).cloned()).0
}

/// The verdict the engine gave live.
fn recorded(t: &Value) -> ValidationResult {
    let reason = t["engine"]["reason"].as_str().unwrap_or_default().to_string();
    match t["engine"]["verdict"].as_str() {
        Some("Valid") => ValidationResult::Valid,
        Some("Invalid") => ValidationResult::Invalid(reason),
        Some("Held") => ValidationResult::Held(reason),
        other => panic!("{}: no verdict ({other:?})", t["name"]),
    }
}

/// The verdict the engine gives now held against the one it gave live (the soak ran `38bb3f31`'s mempool): None when
/// they are the same, else the change this branch made on purpose, named. Any other change fails the test.
///
/// Merged into `pq/algorithms` (2026-12-09), the mempool there (`b9da35c1`, the mempool against xrpld) refuses what
/// xrpld refuses when it builds the transaction, before any signature: a type the branch does not have ("Invalid
/// transaction type N", AUF `STTx.cpp:57-69`; live, with every field known to the codec, such a transaction was
/// `Valid`), and a `CounterpartySignature` on any type but `LoanSet` (the template, `STTx.cpp:71-94`). Both meet only
/// types the codec does not know (AlphaNet's feature branches: not in AUF either).
fn changed_since_live(t: &Value, now: &ValidationResult) -> Option<&'static str> {
    let live = recorded(t);
    if *now == live {
        return None;
    }
    if t["engine_knows_type"] == false {
        let code = t["type_code"].as_u64().unwrap();
        if live == ValidationResult::Valid && *now == ValidationResult::Invalid(format!("invalidTransaction: Invalid transaction type {code}")) {
            return Some("b9da35c1: a type the branch does not have");
        }
        if *now == ValidationResult::Invalid("invalidTransaction: CounterpartySignature is not a field of this transaction type".into()) {
            return Some("b9da35c1: a CounterpartySignature outside LoanSet");
        }
    }
    panic!("{}: the engine now {now:?}, live {live:?}", t["name"]);
}

/// A transaction the engine can judge: a type its codec knows (or one of the two post-quantum types it reads from their
/// bytes), and no field its codec does not know.
fn judged(t: &Value) -> bool {
    t["engine_knows_type"] == Value::Bool(true) && t["fields_the_engine_does_not_know"].as_array().is_none_or(|a| a.is_empty())
}

fn applied(t: &Value) -> bool {
    t["alphanet"]["outcome"] == "applied"
}

fn flip(b: &[u8], at: usize) -> Vec<u8> {
    let mut b = b.to_vec();
    b[at] ^= 0x01;
    b
}

/// Where the transaction's own `TxnSignature` sits in its bytes (read without the codec, which cannot decode a
/// `PQKeySet`: [`key_signature_unsigned`]).
fn txn_signature_at(blob: &[u8]) -> Option<(usize, usize)> {
    let (_, sig, _) = key_signature_unsigned(blob)?;
    let at = blob.windows(sig.len()).position(|w| w == sig.as_slice())?;
    Some((at, sig.len()))
}

/// Every vector: AlphaNet's ID, and the engine's verdict as it gave it live or changed on purpose since
/// ([`changed_since_live`]).
#[test]
fn every_vector_is_judged_as_it_was_live() {
    let _g = serial();
    let v = vectors();
    let txs = v["transactions"].as_array().expect("transactions");
    let mut by_set: HashMap<String, (usize, usize, usize)> = HashMap::new();
    let mut changed: HashMap<&str, usize> = HashMap::new();
    for t in txs {
        let name = t["name"].as_str().unwrap();
        let blob = hx(&t["tx_blob"]);
        assert_eq!(hex::encode_upper(transaction_hash(&blob).0), t["hash"].as_str().unwrap(), "{name}: AlphaNet's ID");
        let now = judge(&blob, &state_of(&v, t));
        if let Some(why) = changed_since_live(t, &now) {
            *changed.entry(why).or_default() += 1;
        }
        let e = by_set.entry(t["set"].as_str().unwrap().to_string()).or_default();
        e.0 += 1;
        // What the engine judges, it judges as AlphaNet did: Valid exactly when AlphaNet applied it, but for finding 1
        // (an MPTokenIssuanceCreate with a MaximumAmount, which the codec cannot re-encode) and finding 4 (a PQKeySet
        // inside a Batch).
        if judged(t) {
            e.1 += 1;
            if (now == ValidationResult::Valid) != applied(t) {
                assert!(finding_1(t) || finding_4(t), "{name}: engine {now:?}, AlphaNet {}", t["alphanet"]);
                e.2 += 1;
            }
        }
    }
    println!("vectors by set (all, judged, findings 1 and 4): {by_set:?}; changed since the soak, on purpose: {changed:?}");
    assert_eq!(changed.get("b9da35c1: a type the branch does not have"), Some(&12));
    assert_eq!(changed.get("b9da35c1: a CounterpartySignature outside LoanSet"), Some(&2));
    assert_eq!(changed.values().sum::<usize>(), 14);
}

#[test]
fn alphanets_post_quantum_signatures_verify_and_forgeries_do_not() {
    let _g = serial();
    let v = vectors();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for t in v["transactions"].as_array().unwrap().iter().filter(|t| judged(t) && applied(t) && !finding_1(t) && !finding_4(t)) {
        let name = t["name"].as_str().unwrap();
        let own = t["own_key"].as_str().unwrap_or_default();
        if !["Falcon-512", "ML-DSA-44", "UOV (F1 reference)"].contains(&own) {
            continue;
        }
        let blob = hx(&t["tx_blob"]);
        let state = state_of(&v, t);
        assert_eq!(judge(&blob, &state), ValidationResult::Valid, "{name}");
        // One byte flipped in the middle of its own signature: a forgery.
        let (at, len) = txn_signature_at(&blob).unwrap_or_else(|| panic!("{name}: a TxnSignature"));
        assert_eq!(judge(&flip(&blob, at + len / 2), &state), ValidationResult::Invalid("signature verification failed".into()), "{name}: forged");
        // Before its algorithm's amendment: refused without verifying anything (xrpld's gates, AUF apply.cpp:149-186).
        let gate = match own {
            "Falcon-512" => {
                pq::force_quantum_falcon(Some(false));
                ValidationResult::Invalid(pq::BEFORE_QUANTUM_FALCON.into())
            }
            "ML-DSA-44" => {
                pq::force_quantum(Some(false));
                ValidationResult::Invalid("ML-DSA-44 (dilithium) key before Quantum".into())
            }
            _ => {
                pq::force_quantum_uov(Some(false));
                ValidationResult::Invalid(pq::BEFORE_QUANTUM_UOV.into())
            }
        };
        assert_eq!(judge(&blob, &state), gate, "{name}: before its amendment");
        alphanet();
        // A UOV reference with no PQPublicKey entry in the state: held (terNO_PQ_KEY), not called a forgery. (A PQKeySet
        // signed by the reference it publishes carries its key: no entry needed, AUF STTx.cpp:281-296.)
        if own == "UOV (F1 reference)" && t["type"] != "PQKeySet" {
            assert_eq!(judge(&blob, &State::new()), ValidationResult::Held(held_no_pq_key().into()), "{name}: no entry");
        }
        *seen.entry(if t["set"] == "drill" { "ours" } else { "AlphaNet's users'" }).or_default() += 1;
        *seen.entry(match own {
            "Falcon-512" => "Falcon-512",
            "ML-DSA-44" => "ML-DSA-44",
            _ => "UOV",
        })
        .or_default() += 1;
    }
    println!("post-quantum-signed transactions checked: {seen:?}");
    for algo in ["Falcon-512", "ML-DSA-44", "UOV", "AlphaNet's users'"] {
        assert!(seen.get(algo).copied().unwrap_or(0) > 0, "no {algo} vector");
    }
}

/// The transaction's own `SigningPubKey` and `TxnSignature`, read from its bytes without the codec: a 33-byte or longer
/// key (`73` + length) followed by the signature (`74` + length), as canonical order puts them; and the bytes without
/// the signature field (what the signature covers, after `STX\0`).
fn key_signature_unsigned(blob: &[u8]) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let vl = |b: &[u8], i: usize| -> Option<(usize, usize)> {
        let b0 = *b.get(i)? as usize;
        match b0 {
            0..=192 => Some((b0, 1)),
            193..=240 => Some((193 + (b0 - 193) * 256 + *b.get(i + 1)? as usize, 2)),
            _ => Some((12_481 + (b0 - 241) * 65_536 + *b.get(i + 1)? as usize * 256 + *b.get(i + 2)? as usize, 3)),
        }
    };
    for i in 0..blob.len().saturating_sub(40) {
        if blob[i] != 0x73 {
            continue;
        }
        let Some((klen, kh)) = vl(blob, i + 1) else { continue };
        let s = i + 1 + kh + klen;
        if !(21..=1312).contains(&klen) || blob.get(s) != Some(&0x74) {
            continue;
        }
        let Some((slen, sh)) = vl(blob, s + 1) else { continue };
        if s + 1 + sh + slen > blob.len() {
            continue;
        }
        let key = blob[i + 1 + kh..s].to_vec();
        let sig = blob[s + 1 + sh..s + 1 + sh + slen].to_vec();
        let mut unsigned = blob[..s].to_vec();
        unsigned.extend_from_slice(&blob[s + 1 + sh + slen..]);
        return Some((key, sig, unsigned));
    }
    None
}

/// Whether a transaction's own signature is genuine over every one of its bytes, checked without the engine's codec:
/// secp256k1 over SHA-512Half(`STX\0` ‖ fields), Ed25519, Falcon-512 and ML-DSA-44 over the raw `STX\0` ‖ fields.
/// None for a UOV reference (its key is in the ledger; AlphaNet applying it is the proof).
fn genuine(blob: &[u8]) -> Option<bool> {
    let (key, sig, unsigned) = key_signature_unsigned(blob)?;
    let mut msg = b"STX\0".to_vec();
    msg.extend_from_slice(&unsigned);
    match (key.len(), key[0]) {
        (33, 0x02 | 0x03) => Some(xrpl_core::crypto::secp256k1::verify(&key, &xrpl_core::crypto::signing::sha512_half(&msg), &sig).unwrap_or(false)),
        (33, 0xED) => Some(xrpl_core::crypto::ed25519::verify(&key, &msg, &sig).unwrap_or(false)),
        _ if pq::is_falcon_key(&key) => Some(pq::falcon_verify(&key, &msg, &sig)),
        _ if pq::is_dilithium_key(&key) => Some(pq::verify(&key, &msg, &sig)),
        _ => None,
    }
}

fn of_type<'a>(v: &'a Value, ty: &str) -> Vec<&'a Value> {
    v["transactions"].as_array().unwrap().iter().filter(|t| t["type"] == ty && t["set"] != "drill").collect()
}

/// Finding 1's class: an MPTokenIssuanceCreate the codec knows field by field, refused while AlphaNet applied it.
fn finding_1(t: &Value) -> bool {
    t["type"] == "MPTokenIssuanceCreate" && judged(t) && t["engine"]["verdict"] == "Invalid" && applied(t)
}

/// Finding 4's class: a transaction carrying post-quantum fields below its top level (a PQKeySet inside a Batch).
fn finding_4(t: &Value) -> bool {
    t["post_quantum_fields_inside"].as_array().is_some_and(|a| !a.is_empty())
}

/// Finding 1 (2026-12-09): **`MPTokenIssuanceCreate` with a `MaximumAmount` is refused by the engine's mempool**, though
/// its type and every field are ones the engine's codec knows, and AlphaNet applied every one. The codec (the SDK 0.8.1
/// the engine builds with) decodes `MaximumAmount` as a base-10 string, as rippled renders it (`kSmdBaseTen`), and then
/// encodes every UInt64 as hex: re-encoding the transaction for its signature check fails ("invalid hex: Odd number of
/// digits" for 1000000; for 1000000000000000, 16 digits, eight bytes of hex that are another number, so the signature is
/// checked over other bytes and a genuine one is called forged). Not AlphaNet-specific: `MPTokensV1` is
/// enabled on mainnet and rippled 3.5.0 has the field (`sfields.macro`, UINT64 24). The SDK's newer codec reads the
/// base-10 UInt64 fields both ways (`UINT64_BASE_TEN`).
#[test]
fn finding_mptoken_issuance_create_with_a_maximum_amount_is_refused() {
    let _g = serial();
    let v = vectors();
    let creates: Vec<&Value> = of_type(&v, "MPTokenIssuanceCreate").into_iter().filter(|t| finding_1(t)).collect();
    assert!(!creates.is_empty());
    let mut keys = Vec::new();
    let mut faces = std::collections::BTreeSet::new();
    for t in &creates {
        let name = t["name"].as_str().unwrap();
        let blob = hx(&t["tx_blob"]);
        assert!(judged(t), "{name}: a type and fields the codec knows");
        let decoded = xrpl_core::codec::decode_transaction_binary(&blob).expect("decodes");
        let digits = decoded["MaximumAmount"].as_str().expect("decoded as a string").to_string();
        assert!(digits.chars().all(|c| c.is_ascii_digit()), "{name}: decoded as a base-10 string ({digits})");
        // Re-encoded as hex: an odd number of digits is no hex; 16 digits are 8 bytes of hex, another value, so the
        // signature is checked over other bytes and the genuine one is called forged; any other count is a wrong length.
        let want = match digits.len() {
            n if n % 2 == 1 => "encode_for_signing failed: invalid hex",
            16 => "signature verification failed",
            _ => "encode_for_signing failed: codec error: UInt64 hex must be 8 bytes",
        };
        let ValidationResult::Invalid(why) = judge(&blob, &state_of(&v, t)) else { panic!("{name}: not Invalid") };
        assert!(why.starts_with(want), "{name}: MaximumAmount {digits}: {why}");
        faces.insert((digits.len(), want));
        assert_eq!(t["alphanet"]["result"], "tesSUCCESS", "{name}");
        assert_ne!(genuine(&blob), Some(false), "{name}: the signature is genuine");
        keys.push(t["own_key"].as_str().unwrap().to_string());
    }
    println!("MPTokenIssuanceCreate refused, all applied by AlphaNet, signed with: {keys:?}; (digits, verdict): {faces:?}");
}

/// Finding 2 (2026-12-09): **the codec skips a field it does not know when its type has a fixed size or a length prefix,
/// and keeps going**, so the mempool re-encodes the transaction without it and checks the signature over the wrong
/// bytes: a genuine signature is called `"signature verification failed"`, a forger's verdict. AlphaNet's
/// `MPTokenIssuanceSet` carries `IssuerEncryptionKey` (a Blob, VL 35, in rippled 3.5.0's `sfields.macro`); the engine's
/// codec does not know it, drops it, and the engine calls every one forged, though each signature verifies over the
/// transaction's real bytes and AlphaNet applied each. xrpld refuses a field it does not know when it deserializes the
/// transaction ("Unknown field", AUF `STObject.cpp:246-251`), before any signature is read.
#[test]
fn finding_a_skipped_field_makes_a_genuine_signature_look_forged() {
    let _g = serial();
    let v = vectors();
    let sets: Vec<&Value> = of_type(&v, "MPTokenIssuanceSet")
        .into_iter()
        .filter(|t| t["fields_the_engine_does_not_know"] == serde_json::json!(["IssuerEncryptionKey"]))
        .collect();
    assert!(!sets.is_empty());
    let mut checked = 0;
    for t in &sets {
        let name = t["name"].as_str().unwrap();
        let blob = hx(&t["tx_blob"]);
        assert_eq!(t["fields_the_engine_does_not_know"], serde_json::json!(["IssuerEncryptionKey"]), "{name}");
        let decoded = xrpl_core::codec::decode_transaction_binary(&blob).expect("decodes, without the field");
        assert!(decoded.get("IssuerEncryptionKey").is_none(), "{name}");
        let re = xrpl_core::codec::encode_transaction_json(&decoded, false).expect("encodes");
        assert!(re.len() < blob.len(), "{name}: the field is gone from the re-encoded bytes");
        assert_eq!(judge(&blob, &state_of(&v, t)), ValidationResult::Invalid("signature verification failed".into()), "{name}");
        assert_eq!(t["alphanet"]["result"], "tesSUCCESS", "{name}");
        if let Some(ok) = genuine(&blob) {
            assert!(ok, "{name}: the signature verifies over the transaction's real bytes");
            checked += 1;
        }
    }
    assert!(checked > 0);
}

/// Finding 3 (2026-12-09): `VaultCreate` with `VaultKind`, `SubscriptionDate` and `RedemptionDate` (rippled 3.5.0-rc1
/// `transactions.macro:788-790`) is undecodable to the engine's codec: the two UInt32 dates are skipped (finding 2), and
/// at `VaultKind`, a UInt8 the codec cannot size, decoding stops short of the end. `Invalid("decode failed: …")`;
/// AlphaNet applied every one.
#[test]
fn finding_vault_create_fields_of_rippled_3_5_0_are_undecodable() {
    let _g = serial();
    let v = vectors();
    let vaults: Vec<&Value> = of_type(&v, "VaultCreate")
        .into_iter()
        .filter(|t| t["fields_the_engine_does_not_know"] == serde_json::json!(["RedemptionDate", "SubscriptionDate", "VaultKind"]))
        .collect();
    assert!(!vaults.is_empty());
    for t in &vaults {
        let name = t["name"].as_str().unwrap();
        let blob = hx(&t["tx_blob"]);
        let ValidationResult::Invalid(why) = judge(&blob, &state_of(&v, t)) else { panic!("{name}: not Invalid") };
        assert!(why.starts_with("decode failed: codec error: decoded "), "{name}: {why}");
        assert_eq!(t["alphanet"]["result"], "tesSUCCESS", "{name}");
        assert_ne!(genuine(&blob), Some(false), "{name}");
    }
}

/// Finding 4 (2026-12-09, post-quantum): **a `Batch` whose inner transaction is a `PQKeySet` is refused as forged.** The
/// mempool reads `PQKeySet` and `SetManifest` from their bytes (`mempool::pq_tx`) only when the transaction itself is one;
/// inside a `Batch`'s `RawTransactions` the inner `PQKeySet` goes through the codec, which knows neither `PQPublicKey`
/// (VL 246 on AlphaNet's numbers) nor `PQKeySignature` (VL 247), skips both (finding 2), and the outer signature is
/// checked over bytes without them: `"signature verification failed"`. The outer signature verifies over the real bytes,
/// and AlphaNet applied each such Batch (`tesSUCCESS`): AUF's `Batch` takes a `PQKeySet` among its inner transactions.
#[test]
fn finding_a_pq_key_set_inside_a_batch_is_called_forged() {
    let _g = serial();
    let v = vectors();
    let batches: Vec<&Value> = v["transactions"].as_array().unwrap().iter().filter(|t| finding_4(t)).collect();
    assert!(!batches.is_empty(), "a Batch with an inner PQKeySet");
    for t in &batches {
        let name = t["name"].as_str().unwrap();
        let blob = hx(&t["tx_blob"]);
        assert_eq!(t["type"], "Batch", "{name}");
        // The inner PQKeySet's two post-quantum fields are in the bytes (VL 246 and 247: headers 70 F6 and 70 F7)...
        assert!(blob.windows(2).any(|w| w == [0x70, 0xF6]) && blob.windows(2).any(|w| w == [0x70, 0xF7]), "{name}");
        // ...and gone from what the codec decodes.
        let decoded = xrpl_core::codec::decode_transaction_binary(&blob).expect("decodes");
        let inner = decoded["RawTransactions"].as_array().expect("RawTransactions");
        assert!(inner.iter().all(|i| i["RawTransaction"].get("PQPublicKey").is_none() && i["RawTransaction"].get("PQKeySignature").is_none()));
        assert!(inner.iter().any(|i| i["RawTransaction"]["TransactionType"] == 242), "{name}: a PQKeySet (242) inside");
        assert_eq!(judge(&blob, &state_of(&v, t)), ValidationResult::Invalid("signature verification failed".into()), "{name}");
        assert_eq!(t["alphanet"]["result"], "tesSUCCESS", "{name}");
        assert_eq!(genuine(&blob), Some(true), "{name}: the outer signature verifies over the real bytes");
    }
}

/// What the engine does with a transaction type its codec does not know (AlphaNet's feature branches): the codec keeps
/// the type as a number and the mempool judges the signature anyway; since `b9da35c1`, a type the branch does not have
/// is then refused as xrpld refuses it ([`changed_since_live`]). Recorded, not judged: these are the "unknown type" row
/// of the soak's table.
#[test]
fn types_the_codec_does_not_know_are_recorded_not_judged() {
    let _g = serial();
    let v = vectors();
    let unknown: Vec<&Value> = v["transactions"].as_array().unwrap().iter().filter(|t| t["engine_knows_type"] == false).collect();
    assert!(!unknown.is_empty());
    for t in unknown {
        let blob = hx(&t["tx_blob"]);
        let decoded = xrpl_core::codec::decode_transaction_binary(&blob);
        let code = t["type_code"].as_u64().unwrap();
        if let Ok(d) = &decoded {
            assert_eq!(d["TransactionType"].as_u64(), Some(code), "{}: kept as a number", t["name"]);
        }
        let now = judge(&blob, &state_of(&v, t));
        let why = changed_since_live(t, &now);
        println!("{} (type {code}, {}): engine {now:?} (live {:?}{}), AlphaNet {}", t["type"], t["own_key"], recorded(t),
            why.map(|w| format!("; changed: {w}")).unwrap_or_default(), t["alphanet"]);
    }
}
