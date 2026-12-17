//! Branch `pq/alphanet-live`, merged into `pq/algorithms` on 2026-12-09: real transactions of XRPLF's public AlphaNet
//! (network 24100) through the engine's mempool (`mempool::validate_transaction`), each against AlphaNet's own state,
//! beside what AlphaNet did with it. 2026-12-09: the lab's `alphanet/soak-2026-12-09.md` (an eight-hour listen-only
//! soak, and a replay of ledgers still in AlphaNet's history); `docs/post-quantum/alphanet-soak-2026-12-09.md` here.
//! The soak ran `38bb3f31`'s mempool; where this branch judges differently on purpose, [`changed_since_live`] names why.
//! Since 2026-12-09 (`docs/post-quantum/codec-switch-2026-12-09.md`) the engine reads AlphaNet's transactions with
//! AlphaNet's own numbering (its `server_definitions`, through the SDK's codec): every field AlphaNet has is a field the
//! engine reads, and the vectors' `engine_knows_type` and `fields_the_engine_does_not_know` describe the old codec (the
//! forked 0.1 the soak ran), not today's.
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

/// AlphaNet's numbering, as the engine reads AlphaNet's transactions with it (`xrpl_node::numbering`).
fn an() -> &'static xrpl_core::codec::definitions::Definitions {
    xrpl_node::numbering::alphanet()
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

/// The verdict the engine gives now held against the one it gave live (the soak ran `38bb3f31`'s mempool, with the old
/// codec): None when they are the same, else the change this branch made on purpose, named. Any other change fails the
/// test.
///
/// - **b9da35c1** (the mempool against xrpld, merged here): a type the branch does not have is refused as xrpld refuses
///   it when it builds the transaction ("Invalid transaction type N", AUF `STTx.cpp:57-69`); live, with every field
///   known to the codec, such a transaction was `Valid`. Only AlphaNet's feature-branch types (not in AUF either).
/// - **Finding 1, fixed**: an `MPTokenIssuanceCreate` with a `MaximumAmount` is `Valid`: the transaction's own signature
///   is checked over its bytes (d7286d7e); the SDK's codec now also writes the field back as signed.
/// - **Finding 4, fixed**: a `Batch` holding a `PQKeySet` is `Valid`: the outer signature over the bytes, the inner
///   `PQKeySet`'s preflight and `PQKeySignature` checked as xrpld checks them.
/// - **The codec switch, read and `Valid`**: a transaction carrying a field the old codec did not know (findings 2 and
///   3 among them: `IssuerEncryptionKey`, `VaultCreate`'s `VaultKind` and dates; and rippled 3.5.0's and AlphaNet's
///   other fields on types AUF has), refused live (the signature "failed" or "decode failed") and at `900ca9ef` as an
///   unknown field, is read with AlphaNet's numbering and judged: `Valid`, as AlphaNet applied every one.
/// - **The codec switch, read and then a type the branch does not have**: the same, on a type of AlphaNet's other
///   branches: read now, then refused for its type (as b9da35c1 above), or, two of them, for a `CounterpartySignature`
///   outside `LoanSet` (b9da35c1's structure check), instead of for an unknown field.
/// - **Passkey (2026-12-14)**: a `PasskeyListSet` (type 201, xrpld 5f17c29), refused live for its unknown fields and
///   since b9da35c1 for its type, is read and judged: `Valid`, as AlphaNet applied it.
/// - **Ballots (2026-12-17)**: ConfidentialVoting's `BallotCreate`, `BallotCastVote`, `BallotFinalize` and
///   `BallotDelete` (214-217, xrpld 5f17c29; `docs/post-quantum/ballots-2026-12-17.md`), refused live for their unknown
///   fields and since b9da35c1 for their type, are read and judged: `Valid`, as AlphaNet applied each.
fn changed_since_live(t: &Value, now: &ValidationResult) -> Option<&'static str> {
    let live = recorded(t);
    if *now == live {
        return None;
    }
    if t["type_code"] == 201 && *now == ValidationResult::Valid && applied(t) {
        return Some("passkey (2026-12-14): PasskeyListSet, a type the engine now has, Valid");
    }
    if is_ballot(t) && *now == ValidationResult::Valid && applied(t) {
        return Some("ballots (2026-12-17): a ConfidentialVoting type the engine now has, Valid");
    }
    let type_refusal = |r: &ValidationResult| match r {
        ValidationResult::Invalid(why) => {
            why.starts_with("invalidTransaction: Invalid transaction type ")
                || why.starts_with("invalidTransaction: CounterpartySignature is not a field of")
        }
        _ => false,
    };
    if !judged(t) && live == ValidationResult::Valid && type_refusal(now) {
        return Some("b9da35c1: a type the branch does not have");
    }
    if finding_1(t) && *now == ValidationResult::Valid {
        return Some("finding 1 fixed: Valid");
    }
    if finding_4(t) && live == ValidationResult::Invalid("signature verification failed".into()) && *now == ValidationResult::Valid {
        return Some("finding 4 fixed: Valid");
    }
    let old_unknown = t["fields_the_engine_does_not_know"].as_array().is_some_and(|a| !a.is_empty());
    if old_unknown && matches!(live, ValidationResult::Invalid(_)) {
        if judged(t) && *now == ValidationResult::Valid {
            return Some("the codec switch: read with AlphaNet's numbering, Valid");
        }
        if !judged(t) && type_refusal(now) {
            return Some("the codec switch: read, then a type the branch does not have");
        }
    }
    panic!("{}: the engine now {now:?}, live {live:?}", t["name"]);
}

/// The transaction types of AUF (`xrplf/alphanet-uov-falcon` @8b755aec22), the branch whose rules the engine follows on
/// AlphaNet: its own `server_definitions` (`tests/vectors/server_definitions_auf_8b755ae_2026-12-09.json`).
fn auf() -> &'static xrpl_core::codec::definitions::Definitions {
    static AUF: std::sync::OnceLock<xrpl_core::codec::definitions::Definitions> = std::sync::OnceLock::new();
    AUF.get_or_init(|| {
        xrpl_node::numbering::from_server_definitions_file(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/vectors/server_definitions_auf_8b755ae_2026-12-09.json"
        ))
        .expect("AUF's server_definitions")
    })
}

/// A transaction the engine judges: one of AUF's types (every field of AlphaNet's is read with AlphaNet's numbering since
/// the codec switch), and since 2026-12-14 Passkey's `PasskeyListSet` (201, xrpld 5f17c29; the engine doc
/// `docs/post-quantum/passkey-2026-12-14.md`), and since 2026-12-17 ConfidentialVoting's four ballot types (214-217,
/// `docs/post-quantum/ballots-2026-12-17.md`). AlphaNet's other branches' types are refused as a type the branch does
/// not have.
fn judged(t: &Value) -> bool {
    let code = t["type_code"].as_u64().and_then(|c| u16::try_from(c).ok()).expect("a type code");
    auf().transaction_type_name(code).is_some() || code == 201 || is_ballot(t)
}

/// One of ConfidentialVoting's ballot types (214-217).
fn is_ballot(t: &Value) -> bool {
    t["type_code"].as_u64().is_some_and(|c| (214..=217).contains(&c))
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
/// ([`changed_since_live`]); every transaction the engine judges (one of AUF's types) judged as AlphaNet did: `Valid`
/// exactly when AlphaNet applied it; every other one refused for its type. Live, findings 1-4 and every field the old
/// codec did not know were the exceptions; since the codec switch there are none.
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
        } else {
            assert!(matches!(&now, ValidationResult::Invalid(r) if r.starts_with("invalidTransaction: Invalid transaction type ")
                || r.starts_with("invalidTransaction: CounterpartySignature is not a field of")), "{name}: {now:?}");
        }
        assert!(!matches!(&now, ValidationResult::Invalid(r) if r.contains("Unknown field")), "{name}: every field is AlphaNet's");
    }
    println!("vectors by set (all, judged: every one as AlphaNet): {by_set:?}; changed since the soak, on purpose: {changed:?}");
    assert_eq!(changed.get("b9da35c1: a type the branch does not have"), Some(&12));
    assert_eq!(changed.get("finding 1 fixed: Valid"), Some(&10));
    assert_eq!(changed.get("finding 4 fixed: Valid"), Some(&1));
    assert_eq!(changed.get("the codec switch: read with AlphaNet's numbering, Valid"), Some(&32));
    assert_eq!(changed.get("the codec switch: read, then a type the branch does not have"), Some(&33));
    let passkey = "passkey (2026-12-14): PasskeyListSet, a type the engine now has, Valid";
    assert_eq!(changed.get(passkey), Some(&1));
    assert_eq!(changed.get("ballots (2026-12-17): a ConfidentialVoting type the engine now has, Valid"), Some(&4));
    assert_eq!(changed.values().sum::<usize>(), 93);
    let judged_n: usize = by_set.values().map(|x| x.1).sum();
    assert_eq!((txs.len(), judged_n), (194, 149), "every vector; AUF's types, PasskeyListSet and the ballot types");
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

/// Finding 1's class: an MPTokenIssuanceCreate the old codec knew field by field, refused while AlphaNet applied it.
fn finding_1(t: &Value) -> bool {
    t["type"] == "MPTokenIssuanceCreate"
        && t["fields_the_engine_does_not_know"].as_array().is_none_or(|a| a.is_empty())
        && t["engine"]["verdict"] == "Invalid"
        && applied(t)
}

/// Finding 4's class: a transaction carrying post-quantum fields below its top level (a PQKeySet inside a Batch).
fn finding_4(t: &Value) -> bool {
    t["post_quantum_fields_inside"].as_array().is_some_and(|a| !a.is_empty())
}

/// Finding 1 (2026-12-09), **fixed: `MPTokenIssuanceCreate` with a `MaximumAmount` is `Valid`**, as AlphaNet applied
/// every one. Live, the engine refused them: its codec (the old 0.1 fork it built with) decoded `MaximumAmount` as a
/// base-10 string, as rippled renders it (`kSmdBaseTen`), and encoded every UInt64 as hex, and the mempool checked the
/// transaction's own signature over that re-encoding ("invalid hex: Odd number of digits" for 1000000; for
/// 1000000000000000, 16 digits, eight bytes of hex that are another number, so a genuine signature was "forged"). The
/// SDK's codec (since 2026-12-09) writes it back as signed (shown here), and the mempool builds the signing data from the transaction's own bytes, as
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
        assert!(judged(t), "{name}: one of AUF's types");
        // The codec (since 2026-12-09 the SDK's, with AlphaNet's numbering): MaximumAmount decoded as a base-10 string,
        // as rippled renders it, and written back as it was (the old codec could not).
        let decoded = an().decode(&blob).expect("decodes");
        let digits = decoded["MaximumAmount"].as_str().expect("decoded as a string").to_string();
        assert!(digits.chars().all(|c| c.is_ascii_digit()), "{name}: decoded as a base-10 string ({digits})");
        assert_eq!(an().encode(&decoded).ok(), Some(blob.clone()), "{name}: the codec writes it back");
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

/// Finding 2 (2026-12-09), **now read as AlphaNet reads it**: AlphaNet's `MPTokenIssuanceSet` carries
/// `IssuerEncryptionKey` (a Blob, VL 35, in rippled 3.5.0's `sfields.macro`). Live, the old codec skipped it and the
/// genuine signature "failed"; at `900ca9ef` the engine refused it as a field it could not read, as an xrpld without the
/// field would (a documented difference: AlphaNet knows it). Since the codec switch the engine reads it with AlphaNet's
/// numbering: `Valid`, as AlphaNet applied every one; the codec writes the transaction back byte for byte; a flipped
/// byte of its signature is a forgery, refused for the signature as xrpld refuses it.
#[test]
fn finding_2_a_field_of_rippled_3_5_0_is_read_as_alphanet_reads_it() {
    let _g = serial();
    let v = vectors();
    let sets: Vec<&Value> = of_type(&v, "MPTokenIssuanceSet")
        .into_iter()
        .filter(|t| t["fields_the_engine_does_not_know"] == serde_json::json!(["IssuerEncryptionKey"]))
        .collect();
    assert_eq!(sets.len(), 5);
    let mut checked = 0;
    for t in &sets {
        let name = t["name"].as_str().unwrap();
        let blob = hx(&t["tx_blob"]);
        let decoded = an().decode(&blob).expect("decodes");
        assert!(decoded["IssuerEncryptionKey"].as_str().is_some_and(|k| !k.is_empty()), "{name}: the field is read");
        assert_eq!(an().encode(&decoded).expect("encodes"), blob, "{name}: written back byte for byte");
        let state = state_now(&v, t);
        assert_eq!(judge(&blob, &state), ValidationResult::Valid, "{name}");
        let (at, len) = txn_signature_at(&blob).expect("a TxnSignature");
        assert_eq!(judge(&flip(&blob, at + len / 2), &state), ValidationResult::Invalid("signature verification failed".into()), "{name}");
        assert_eq!(t["alphanet"]["result"], "tesSUCCESS", "{name}");
        if let Some(ok) = genuine(&blob) {
            assert!(ok, "{name}: the signature verifies over the transaction's real bytes");
            checked += 1;
        }
    }
    assert!(checked > 0);
}

/// Finding 3 (2026-12-09), **now read as AlphaNet reads it**: `VaultCreate` with `VaultKind`, `SubscriptionDate` and
/// `RedemptionDate` (rippled 3.5.0 `transactions.macro`). Live, the old codec skipped the two UInt32 dates and stopped
/// at `VaultKind`, a UInt8 it could not size: "decode failed"; at `900ca9ef`, an unknown field at `SubscriptionDate`
/// (UInt32 75). Now read, `Valid`, as AlphaNet applied every one; the codec writes it back byte for byte.
#[test]
fn finding_3_vault_create_fields_of_rippled_3_5_0_are_read() {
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
        let decoded = an().decode(&blob).expect("decodes");
        for f in ["VaultKind", "SubscriptionDate", "RedemptionDate"] {
            assert!(decoded.get(f).is_some(), "{name}: {f} read");
        }
        assert_eq!(an().encode(&decoded).expect("encodes"), blob, "{name}: written back byte for byte");
        let state = state_now(&v, t);
        assert_eq!(judge(&blob, &state), ValidationResult::Valid, "{name}");
        let (at, len) = txn_signature_at(&blob).expect("a TxnSignature");
        assert_eq!(judge(&flip(&blob, at + len / 2), &state), ValidationResult::Invalid("signature verification failed".into()), "{name}");
        assert_eq!(t["alphanet"]["result"], "tesSUCCESS", "{name}");
        assert_ne!(genuine(&blob), Some(false), "{name}");
    }
    println!("{} VaultCreates with VaultKind and the dates: read, Valid, as AlphaNet applied them", vaults.len());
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
        let d = an().decode(&blob).expect("decodes");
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

/// The types the branch does not have (AlphaNet's other branches): AlphaNet's numbering names each (the old codec kept
/// the number), and the mempool refuses it for its type, as an xrpld of AUF refuses it when it builds the transaction
/// ("Invalid transaction type N", AUF `STTx.cpp:57-69`), or for a `CounterpartySignature` outside `LoanSet`. Recorded,
/// not judged: these are the "unknown type" row of the soak's table.
#[test]
fn types_the_branch_does_not_have_are_recorded_not_judged() {
    let _g = serial();
    let v = vectors();
    let others: Vec<&Value> = v["transactions"].as_array().unwrap().iter().filter(|t| !judged(t)).collect();
    assert_eq!(others.len(), 45, "49 until the ballot types (2026-12-17)");
    for t in others {
        let blob = hx(&t["tx_blob"]);
        let d = an().decode(&blob).expect("AlphaNet's numbering reads it");
        assert_eq!(d["TransactionType"], t["type"], "{}: named by AlphaNet's numbering", t["name"]);
        let now = judge(&blob, &state_now(&v, t));
        let why = changed_since_live(t, &now);
        println!("{} (type {}, {}): engine {now:?} (live {:?}{}), AlphaNet {}", t["type"], t["type_code"], t["own_key"],
            recorded(t), why.map(|w| format!("; changed: {w}")).unwrap_or_default(), t["alphanet"]);
    }
}
