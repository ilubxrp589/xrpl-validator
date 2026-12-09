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

/// A ledger entry's `PreviousTxnLgrSeq` (UInt32 5), read from the fixed-size fields at its start (canonical order puts
/// it among the first ones).
fn previous_txn_lgr_seq(e: &[u8]) -> Option<u32> {
    let mut i = 0;
    while i < e.len() {
        let n = match e[i] >> 4 {
            1 => 2,
            2 => 4,
            _ => return None,
        };
        if e[i] == 0x25 {
            return Some(u32::from_be_bytes(e.get(i + 1..i + 5)?.try_into().ok()?));
        }
        i += 1 + n;
    }
    None
}

/// The state a vector is judged against now: the entries its check read live ([`state_of`]), and every `PQPublicKey`
/// entry (AlphaNet's type 0x0214) another vector's check read in a later (or the same) ledger whose `PreviousTxnLgrSeq`
/// is at or below this vector's ledger: xrpld threads every change of an entry, so such an entry was unchanged from its
/// `PreviousTxnLgrSeq` to that later read, and is the one this ledger held (the soak's own rule for the Amendments
/// object). Live, a check that failed before it resolved its key reference read no entry (finding 1: the codec's
/// re-encoding failed first); judged now, it needs one.
fn state_now(v: &Value, t: &Value) -> State {
    let ledger_of = |x: &Value| x["ledger"].as_u64().or_else(|| x["ledger"].as_str().and_then(|l| l.parse().ok())).unwrap_or(0);
    let mut s = state_of(v, t);
    let ledger = ledger_of(t);
    for other in v["transactions"].as_array().unwrap().iter().filter(|o| ledger_of(o) >= ledger) {
        for (k, digest) in other["state"].as_object().unwrap() {
            let (Some(d), false) = (digest.as_str(), t["state"].as_object().unwrap().contains_key(k)) else { continue };
            let e = hx(&v["entries"][d]);
            if e.starts_with(&[0x11, 0x02, 0x14]) && previous_txn_lgr_seq(&e).is_some_and(|p| u64::from(p) <= ledger) {
                s.insert(hex::decode(k).unwrap().try_into().unwrap(), e);
            }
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
/// - **b9da35c1** (the mempool against xrpld, merged here): a type the branch does not have is refused as xrpld refuses
///   it when it builds the transaction ("Invalid transaction type N", AUF `STTx.cpp:57-69`); live, with every field
///   known to the codec, such a transaction was `Valid`. Only AlphaNet's feature-branch types (not in AUF either).
/// - **Finding 1, fixed**: an `MPTokenIssuanceCreate` with a `MaximumAmount` is `Valid`: the transaction's own signature
///   is checked over its bytes, not over the codec's re-encoding (which still reads the field base 10 and writes hex).
/// - **Finding 4, fixed**: a `Batch` holding a `PQKeySet` is `Valid`: the outer signature over the bytes, the inner
///   `PQKeySet`'s preflight and `PQKeySignature` checked as xrpld checks them.
/// - **Finding 2, refused as xrpld refuses it**: a transaction carrying a field the engine cannot read (its codec does
///   not know it, and it is not one of the profile's post-quantum fields) is `invalidTransaction: Unknown field`,
///   before any signature, as xrpld refuses a field it does not know (AUF `STObject.cpp:246-251`); live, the codec
///   skipped it and the signature failed, or the codec stopped ("decode failed": finding 3, which this now covers).
///   Two of AlphaNet's feature-branch transactions that b9da35c1 refused for a `CounterpartySignature` outside
///   `LoanSet` meet an unknown field first now.
fn changed_since_live(t: &Value, now: &ValidationResult) -> Option<&'static str> {
    let live = recorded(t);
    if *now == live {
        return None;
    }
    if t["engine_knows_type"] == false && live == ValidationResult::Valid {
        let code = t["type_code"].as_u64().unwrap();
        if *now == ValidationResult::Invalid(format!("invalidTransaction: Invalid transaction type {code}")) {
            return Some("b9da35c1: a type the branch does not have");
        }
    }
    if finding_1(t) && *now == ValidationResult::Valid {
        return Some("finding 1 fixed: Valid");
    }
    if finding_4(t) && live == ValidationResult::Invalid("signature verification failed".into()) && *now == ValidationResult::Valid {
        return Some("finding 4 fixed: Valid");
    }
    let unknown = t["fields_the_engine_does_not_know"].as_array().is_some_and(|a| !a.is_empty());
    if unknown && matches!(live, ValidationResult::Invalid(_)) && matches!(now, ValidationResult::Invalid(r) if r.starts_with("invalidTransaction: Unknown field (")) {
        return Some("finding 2: an unknown field refused as xrpld refuses it");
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
/// ([`changed_since_live`]); every transaction the engine judges (its type and every field ones it can read) judged as
/// AlphaNet did: `Valid` exactly when AlphaNet applied it. Live, findings 1 and 4 were the exceptions; both are fixed.
#[test]
fn every_vector_is_judged_as_it_was_live() {
    let _g = serial();
    let v = vectors();
    let txs = v["transactions"].as_array().expect("transactions");
    let mut by_set: HashMap<String, (usize, usize)> = HashMap::new();
    let mut changed: HashMap<&str, usize> = HashMap::new();
    for t in txs {
        let name = t["name"].as_str().unwrap();
        let blob = hx(&t["tx_blob"]);
        assert_eq!(hex::encode_upper(transaction_hash(&blob).0), t["hash"].as_str().unwrap(), "{name}: AlphaNet's ID");
        let now = judge(&blob, &state_now(&v, t));
        if let Some(why) = changed_since_live(t, &now) {
            *changed.entry(why).or_default() += 1;
        }
        let e = by_set.entry(t["set"].as_str().unwrap().to_string()).or_default();
        e.0 += 1;
        if judged(t) {
            e.1 += 1;
            assert_eq!(now == ValidationResult::Valid, applied(t), "{name}: engine {now:?}, AlphaNet {}", t["alphanet"]);
        }
    }
    println!("vectors by set (all, judged: every one as AlphaNet): {by_set:?}; changed since the soak, on purpose: {changed:?}");
    assert_eq!(changed.get("b9da35c1: a type the branch does not have"), Some(&12));
    assert_eq!(changed.get("finding 1 fixed: Valid"), Some(&10));
    assert_eq!(changed.get("finding 4 fixed: Valid"), Some(&1));
    assert_eq!(changed.get("finding 2: an unknown field refused as xrpld refuses it"), Some(&70));
    assert_eq!(changed.values().sum::<usize>(), 93);
}

#[test]
fn alphanets_post_quantum_signatures_verify_and_forgeries_do_not() {
    let _g = serial();
    let v = vectors();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    // Findings 1 and 4 included since they are fixed (finding 1 has two of each post-quantum algorithm).
    for t in v["transactions"].as_array().unwrap().iter().filter(|t| judged(t) && applied(t)) {
        let name = t["name"].as_str().unwrap();
        let own = t["own_key"].as_str().unwrap_or_default();
        if !["Falcon-512", "ML-DSA-44", "UOV (F1 reference)"].contains(&own) {
            continue;
        }
        let blob = hx(&t["tx_blob"]);
        let state = state_now(&v, t);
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

/// Finding 1 (2026-12-09), **fixed: `MPTokenIssuanceCreate` with a `MaximumAmount` is `Valid`**, as AlphaNet applied
/// every one. Live, the engine refused them: its codec (the SDK 0.8.1 it builds with) decodes `MaximumAmount` as a
/// base-10 string, as rippled renders it (`kSmdBaseTen`), and encodes every UInt64 as hex, and the mempool checked the
/// transaction's own signature over that re-encoding ("invalid hex: Odd number of digits" for 1000000; for
/// 1000000000000000, 16 digits, eight bytes of hex that are another number, so a genuine signature was "forged"). The
/// codec still does both (shown here), but the mempool now builds the signing data from the transaction's own bytes, as
/// xrpld does (`STTx::getSigningData`). Not AlphaNet-specific: `MPTokensV1` is enabled on mainnet.
#[test]
fn finding_1_fixed_an_mptoken_issuance_create_with_a_maximum_amount_is_valid() {
    let _g = serial();
    let v = vectors();
    let creates: Vec<&Value> = of_type(&v, "MPTokenIssuanceCreate").into_iter().filter(|t| finding_1(t)).collect();
    assert_eq!(creates.len(), 10, "ten per key type in the burst's vectors");
    let mut keys = Vec::new();
    let mut digits_seen = std::collections::BTreeSet::new();
    for t in &creates {
        let name = t["name"].as_str().unwrap();
        let blob = hx(&t["tx_blob"]);
        assert!(judged(t), "{name}: a type and fields the codec knows");
        // The codec, unchanged: MaximumAmount decoded as a base-10 string, and not written back as it was.
        let decoded = xrpl_core::codec::decode_transaction_binary(&blob).expect("decodes");
        let digits = decoded["MaximumAmount"].as_str().expect("decoded as a string").to_string();
        assert!(digits.chars().all(|c| c.is_ascii_digit()), "{name}: decoded as a base-10 string ({digits})");
        assert_ne!(xrpl_core::codec::encode_transaction_json(&decoded, false).ok(), Some(blob.clone()), "{name}: the codec does not write it back");
        digits_seen.insert(digits.len());
        // The mempool: Valid, as AlphaNet applied it; a flipped byte of its signature is still a forgery.
        let state = state_now(&v, t);
        assert_eq!(judge(&blob, &state), ValidationResult::Valid, "{name}: MaximumAmount {digits}");
        let (at, len) = txn_signature_at(&blob).expect("a TxnSignature");
        assert_eq!(judge(&flip(&blob, at + len / 2), &state), ValidationResult::Invalid("signature verification failed".into()), "{name}");
        assert_eq!(t["alphanet"]["result"], "tesSUCCESS", "{name}");
        assert_ne!(genuine(&blob), Some(false), "{name}: the signature is genuine");
        keys.push(t["own_key"].as_str().unwrap().to_string());
    }
    assert_eq!(digits_seen, [7, 16].into_iter().collect(), "both faces of the finding");
    println!("MPTokenIssuanceCreate with MaximumAmount (7 and 16 digits): all Valid, as AlphaNet applied them; signed with: {keys:?}");
}

/// Finding 2 (2026-12-09), **refused as xrpld refuses it**: a field the engine cannot read is refused before any
/// signature, `invalidTransaction: Unknown field`, as an xrpld that does not know a field refuses it when it
/// deserializes the transaction (AUF `STObject.cpp:246-251`; its `submit` answers `invalidTransaction`). Live, the codec
/// skipped such a field when it could size it and kept going, the signature was checked over the transaction without
/// it, and a genuine signature was called forged. AlphaNet's `MPTokenIssuanceSet` carries `IssuerEncryptionKey` (a Blob,
/// VL 35, in rippled 3.5.0's `sfields.macro`), which the engine's codec does not know: the engine and AlphaNet still
/// disagree (AlphaNet knows the field; the codec is behind rippled 3.5.0), but the engine now says why, as xrpld would.
#[test]
fn finding_2_a_field_the_engine_cannot_read_is_refused_as_xrpld_refuses_it() {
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
        // The codec, unchanged: it drops the field.
        let decoded = xrpl_core::codec::decode_transaction_binary(&blob).expect("decodes, without the field");
        assert!(decoded.get("IssuerEncryptionKey").is_none(), "{name}");
        let re = xrpl_core::codec::encode_transaction_json(&decoded, false).expect("encodes");
        assert!(re.len() < blob.len(), "{name}: the field is gone from the re-encoded bytes");
        // The mempool: refused for the field (Blob 35), not for the signature.
        assert_eq!(judge(&blob, &state_now(&v, t)), ValidationResult::Invalid("invalidTransaction: Unknown field (type 7, field 35)".into()), "{name}");
        assert_eq!(t["alphanet"]["result"], "tesSUCCESS", "{name}");
        if let Some(ok) = genuine(&blob) {
            assert!(ok, "{name}: the signature verifies over the transaction's real bytes");
            checked += 1;
        }
    }
    assert!(checked > 0);
}

/// Finding 3 (2026-12-09): `VaultCreate` with `VaultKind`, `SubscriptionDate` and `RedemptionDate` (rippled 3.5.0-rc1
/// `transactions.macro:788-790`). Live, the codec skipped the two UInt32 dates (finding 2) and stopped at `VaultKind`, a
/// UInt8 it cannot size: "decode failed". Now the first field the engine cannot read refuses it, as finding 2:
/// `SubscriptionDate` (UInt32 75), first in canonical order. AlphaNet applied every one.
#[test]
fn finding_3_vault_create_fields_of_rippled_3_5_0_are_unknown_fields() {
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
        assert!(xrpl_core::codec::decode_transaction_binary(&blob).is_err(), "{name}: the codec, unchanged, cannot decode it");
        assert_eq!(judge(&blob, &state_now(&v, t)), ValidationResult::Invalid("invalidTransaction: Unknown field (type 2, field 75)".into()), "{name}");
        assert_eq!(t["alphanet"]["result"], "tesSUCCESS", "{name}");
        assert_ne!(genuine(&blob), Some(false), "{name}");
    }
}

/// The five `Batch` transactions the soak heard live, each holding a `PQKeySet` (a UOV key form and its
/// `PQKeySignature`) and a `SetRegularKey` from the outer account: `soak-191-Batch` of the main vectors and the four of
/// `pq_alphanet_batch_pq_key_set_2026-12-09.json`.
fn live_batches_with_a_pq_key_set() -> Vec<Value> {
    let v = vectors();
    let mut out: Vec<Value> = v["transactions"].as_array().unwrap().iter().filter(|t| finding_4(t)).cloned().collect();
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/pq_alphanet_batch_pq_key_set_2026-12-09.json");
    let more: Value = serde_json::from_str(&std::fs::read_to_string(p).expect("vectors")).expect("json");
    out.extend(more["transactions"].as_array().unwrap().iter().cloned());
    out
}

/// FeeSettings (XRPFees: base `base` drops, reserve 1 XRP, increment 0.2 XRP) and the account `id` at `sequence`.
fn fees_and_account(base: u64, id: &[u8; 20], sequence: u32) -> State {
    let drops = |d: u64| (0x4000_0000_0000_0000u64 | d).to_be_bytes();
    let keylet = |space: u8, id: &[u8]| xrpl_core::crypto::signing::sha512_half(&[&[0x00, space][..], id].concat());
    let mut fees = vec![0x11, 0x00, 0x73, 0x22, 0, 0, 0, 0];
    for (f, d) in [(0x16, base), (0x17, 1_000_000), (0x18, 200_000)] {
        fees.extend_from_slice(&[0x60, f]);
        fees.extend_from_slice(&drops(d));
    }
    let mut root = vec![0x11, 0x00, 0x61, 0x22, 0, 0, 0, 0, 0x24];
    root.extend_from_slice(&sequence.to_be_bytes());
    root.push(0x62);
    root.extend_from_slice(&drops(100_000_000_000));
    root.extend_from_slice(&[0x81, 0x14]);
    root.extend_from_slice(id);
    State::from([(keylet(0x65, &[]), fees), (keylet(0x61, id), root)])
}

/// Finding 4 (2026-12-09, post-quantum), **fixed: a `Batch` whose inner transaction is a `PQKeySet` is judged as xrpld
/// judges it**, on the five AlphaNet transactions of the soak (all applied, `tesSUCCESS`). Live, the engine called each
/// forged: the mempool read a `PQKeySet` from its bytes only at the top level; inside a `Batch` the codec skipped its
/// `PQPublicKey` (VL 246 on AlphaNet's numbers) and `PQKeySignature` (VL 247), and the outer signature was checked over
/// bytes without them. Now the outer signature is checked over the bytes, and the inner `PQKeySet` goes through its own
/// preflight and its `PQKeySignature` check inside the Batch's preflight, as xrpld runs them (AUF `Batch.cpp:375-391`,
/// `PQKeySet.cpp:62-128`; any failure `temINVALID_INNER_BATCH`). The fee floor counts the inner key's bytes: 46,633
/// drops at base 10, exactly what each paid. Forged inner signatures, both profiles: `tests/mempool_pq.rs`.
#[test]
fn finding_4_fixed_a_pq_key_set_inside_a_batch_is_judged_as_xrpld_judges_it() {
    let _g = serial();
    let batches = live_batches_with_a_pq_key_set();
    assert_eq!(batches.len(), 5);
    for t in &batches {
        let name = t["name"].as_str().unwrap();
        let blob = hx(&t["tx_blob"]);
        assert_eq!(hex::encode_upper(transaction_hash(&blob).0), t["hash"].as_str().unwrap(), "{name}: AlphaNet's ID");
        assert_eq!(recorded(t), ValidationResult::Invalid("signature verification failed".into()), "{name}: live");
        assert_eq!(t["alphanet"]["result"], "tesSUCCESS", "{name}");
        assert_eq!(genuine(&blob), Some(true), "{name}: the outer signature verifies over the real bytes");
        // The inner PQKeySet's two post-quantum fields (headers 70 F6, 70 F7; the signature 135 bytes: 87).
        let pks = blob.windows(3).position(|w| w == [0x70, 0xF7, 0x87]).expect("an inner PQKeySignature") + 3;
        assert!(blob.windows(2).any(|w| w == [0x70, 0xF6]), "{name}");
        // Now: Valid, with no ledger entry needed (the outer signer is secp256k1, the inner key is carried).
        assert_eq!(judge(&blob, &State::new()), ValidationResult::Valid, "{name}");
        // With a ledger: the fee floor, base 10 + the Batch's own 10 + the PQKeySet's 10 + 46,593 + the SetRegularKey's
        // 10 = 46,633, exactly the fee; at base 11 the floor is 46,637: held.
        let d = xrpl_core::codec::decode_transaction_binary(&blob).expect("decodes");
        let id = xrpl_core::address::decode_account_id(d["Account"].as_str().unwrap()).unwrap();
        let seq = d["Sequence"].as_u64().unwrap() as u32;
        assert_eq!(d["Fee"], "46633", "{name}");
        assert_eq!(judge(&blob, &fees_and_account(10, &id, seq)), ValidationResult::Valid, "{name}: at the floor");
        assert!(matches!(judge(&blob, &fees_and_account(11, &id, seq)), ValidationResult::Held(ref r) if r.starts_with("telINSUF_FEE_P")), "{name}");
        // The outer signature flipped: a forgery. The inner PQKeySignature flipped: the outer signature covers it, so
        // that is a forgery too (a forger without the outer key is caught there first).
        let (at, len) = txn_signature_at(&blob).expect("the outer TxnSignature");
        assert_eq!(judge(&flip(&blob, at + len / 2), &State::new()), ValidationResult::Invalid("signature verification failed".into()), "{name}");
        assert_eq!(judge(&flip(&blob, pks + 60), &State::new()), ValidationResult::Invalid("signature verification failed".into()), "{name}");
        // The inner PQKeySet's own preflight runs: before QuantumUOV it is temDISABLED there, so the Batch is
        // temINVALID_INNER_BATCH (not a forgery, not Valid).
        pq::force_quantum_uov(Some(false));
        assert!(matches!(judge(&blob, &State::new()), ValidationResult::Invalid(ref r) if r.starts_with("temINVALID_INNER_BATCH")), "{name}");
        alphanet();
        // Under xrplf/quantum's numbers VL 246 is no field: refused as xrpld there refuses it.
        pq::force_profile(Some(pq::Profile::Quantum));
        assert_eq!(judge(&blob, &State::new()), ValidationResult::Invalid("invalidTransaction: Unknown field (type 7, field 246)".into()), "{name}");
        alphanet();
    }
    println!("five live AlphaNet Batches with an inner UOV PQKeySet: Valid, at the 46,633-drop floor; forged outer or inner signature refused; before QuantumUOV temINVALID_INNER_BATCH; under the quantum profile an unknown field");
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
        let now = judge(&blob, &state_now(&v, t));
        let why = changed_since_live(t, &now);
        println!("{} (type {code}, {}): engine {now:?} (live {:?}{}), AlphaNet {}", t["type"], t["own_key"], recorded(t),
            why.map(|w| format!("; changed: {w}")).unwrap_or_default(), t["alphanet"]);
    }
}
