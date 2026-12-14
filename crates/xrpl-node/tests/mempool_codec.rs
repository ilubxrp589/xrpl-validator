//! The mempool's check of a transaction against xrpld's, with the SDK's codec (2026-12-09), in every build: production's
//! `tests/mempool_checks.rs` of branch `codec/halcyon-0.9` (81e6158, ported here under another name, this branch having
//! its own `mempool_checks.rs`; that branch is not merged). This branch's mempool runs the full checks (the preflight and
//! preclaim subsets); with no state reader the checks that need state are skipped, so these transactions are judged
//! on their bytes and signatures, as there.
//!
//! - A transaction's own signature is checked over its **bytes**, as xrpld builds the signing data
//!   (`STTx::getSigningData`: `STX\0` and the top-level fields less the not-signing ones, in canonical order), not over
//!   the codec's re-encoding of its decode (the AlphaNet soak's finding 1, fixed on this branch in d7286d7e). With the
//!   0.9 codec the re-encoding is now right too: `MaximumAmount` is written back as signed.
//! - A field the engine cannot read is refused first, as xrpld refuses a field it does not know when it deserializes
//!   (`STObject::set`: "Unknown field"; its `submit` answers `invalidTransaction`), with no fields reported (the live
//!   feed shows it "undecoded"); a field of rippled 3.5.0 that the old codec did not know (`SubscriptionDate`) is read.
//! - The RPC `submit` answers both refusals xrpld makes before applying anything, an unknown field and a signature
//!   that does not verify, with xrpld 3.5.0's whole result (production's 7c1319a, ported here): `invalidTransaction`,
//!   the exception ("fails local checks: Invalid signature." for a bad signature), `error_message` null, the request
//!   echoed, `status` "error". The post-quantum key types' bad signatures: `tests/mempool_pq.rs`.

use serde_json::{json, Value};
use xrpl_core::codec::{decode_transaction_binary, encode_for_signing, encode_transaction_json};
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_core::crypto::{ed25519, secp256k1};
use xrpl_node::mempool::{validate_transaction, ValidationResult};

/// A test key: secp256k1 (ECDSA over SHA-512Half of the data) or Ed25519 (over the data), as xrpld verifies them.
struct K {
    sk: Vec<u8>,
    pk: Vec<u8>,
    ed: bool,
}

fn secp(seed: u8) -> K {
    let (sk, pk) = secp256k1::derive_keypair(&[seed; 16]).expect("secp256k1 key");
    K { sk: sk.to_vec(), pk, ed: false }
}

fn ed(seed: u8) -> K {
    let (sk, pk) = ed25519::derive_keypair(&[seed; 16]).expect("ed25519 key");
    K { sk: sk.to_vec(), pk, ed: true }
}

impl K {
    fn id(&self) -> [u8; 20] {
        public_key_to_account_id(&self.pk)
    }
    fn addr(&self) -> String {
        xrpl_core::AccountId::from_bytes(self.id()).to_address()
    }
    fn sign(&self, data: &[u8]) -> Vec<u8> {
        if self.ed {
            ed25519::sign(&self.sk, data).expect("sign")
        } else {
            secp256k1::sign(&self.sk, &sha512_half(data)).expect("sign")
        }
    }
}

/// The transaction signed by `k`, through the SDK's codec (`encode_for_signing` gives `STX\0` and the signed fields).
fn signed(mut tx: Value, k: &K) -> Vec<u8> {
    tx["SigningPubKey"] = json!(hex::encode_upper(&k.pk));
    let data = encode_for_signing(&tx).expect("encodes for signing");
    assert!(data.starts_with(b"STX\0"));
    tx["TxnSignature"] = json!(hex::encode_upper(k.sign(&data)));
    encode_transaction_json(&tx).expect("encodes")
}

fn invalid(r: &ValidationResult, why: &str) {
    match r {
        ValidationResult::Invalid(reason) => assert!(reason.contains(why), "refused for {reason:?}, expected {why:?}"),
        other => panic!("expected Invalid({why}), got {other:?}"),
    }
}

/// The offset of a UInt64 field's 8-byte value in `blob` (its two-byte header, type 3 and a field code over 15).
fn uint64_at(blob: &[u8], nth: u8) -> usize {
    blob.windows(2).position(|w| w == [0x30, nth]).expect("the field") + 2
}

#[test]
fn a_maximum_amount_is_checked_over_the_bytes_signed() {
    for k in [secp(1), ed(2)] {
        // 7, 16 and 19 digits; the last is maxMPTokenAmount (2^63 − 1).
        for max in [1_000_000u64, 1_000_000_000_000_000, i64::MAX as u64] {
            let tx = json!({
                "TransactionType": "MPTokenIssuanceCreate", "Account": k.addr(), "Fee": "12", "Sequence": 5,
                "Flags": 0x22, "AssetScale": 2, "MaximumAmount": max.to_string(),
            });
            let blob = signed(tx, &k);
            let decoded = decode_transaction_binary(&blob).expect("decodes");
            assert_eq!(decoded["MaximumAmount"], json!(max.to_string()), "decoded base 10");
            let at = uint64_at(&blob, 24);
            assert_eq!(blob[at..at + 8], max.to_be_bytes(), "the bytes hold the number");
            let (r, _, fields) = validate_transaction(&blob);
            assert_eq!(r, ValidationResult::Valid, "MaximumAmount {max}, ed25519 {}", k.ed);
            assert_eq!(fields.expect("fields").account, k.addr());
            // One bit of the amount changed after signing: refused, with the fields reported (sig=FAIL).
            let mut forged = blob.clone();
            forged[at + 7] ^= 1;
            let (r, _, fields) = validate_transaction(&forged);
            invalid(&r, "signature verification failed");
            assert!(fields.is_some());
        }
    }
}

/// Two MPTokenIssuanceCreates XRPL Testnet applied (ledgers 20976332 and 20976336, `tesSUCCESS`), Ed25519-signed,
/// with MaximumAmount 1,000,000 and 100, as recorded in this repository's vectors: the bytes the codec writes from
/// rippled's JSON are the network's (the transaction ID is the recorded hash), and the engine accepts the signature.
#[test]
fn testnets_issuances_with_a_maximum_amount_are_valid() {
    for (file, max) in [
        ("c18_1_1_i1_a_all_six_flags_tffullycanonicalsig_fee_1250_max_1e6_scal_testnet_20976332.json", "1000000"),
        ("c18_1_3_i1_c_no_flags_max_100_explicit_assetscale_0_transferfee_0_testnet_20976336.json", "100"),
    ] {
        let path = format!("{}/tests/vectors/{file}", env!("CARGO_MANIFEST_DIR"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("vector")).expect("json");
        let mut tx = v["tx"].clone();
        let hash = tx.as_object_mut().and_then(|o| o.remove("hash")).expect("hash");
        assert_eq!(tx["MaximumAmount"], json!(max));
        let blob = encode_transaction_json(&tx).expect("encodes");
        let (r, id, _) = validate_transaction(&blob);
        assert_eq!(hex::encode_upper(id.0), hash.as_str().expect("hex"), "{file}: the network's transaction");
        assert_eq!(r, ValidationResult::Valid, "{file}");
        let mut forged = blob.clone();
        let at = uint64_at(&blob, 24);
        forged[at + 7] ^= 1;
        invalid(&validate_transaction(&forged).0, "signature verification failed");
    }
}

/// An MPT Payment (Amount an MPT amount, 33 bytes on the wire) and an MPTokenAuthorize: Valid; forged: refused.
#[test]
fn mpt_payments_and_authorizations_are_valid() {
    let (issuer, holder) = (secp(3), ed(4));
    let id = format!("{:08X}{}", 7u32, hex::encode_upper(issuer.id()));
    for (tx, k) in [
        (json!({"TransactionType": "MPTokenAuthorize", "Account": holder.addr(), "Fee": "12", "Sequence": 9,
                "MPTokenIssuanceID": id}), &holder),
        (json!({"TransactionType": "Payment", "Account": issuer.addr(), "Destination": holder.addr(), "Fee": "12",
                "Sequence": 8, "Amount": {"mpt_issuance_id": id, "value": "9007199254740993"}}), &issuer),
    ] {
        let blob = signed(tx.clone(), k);
        assert_eq!(validate_transaction(&blob).0, ValidationResult::Valid, "{tx}");
        let mut forged = blob.clone();
        let last = blob.len() - 1;
        forged[last] ^= 1; // the last byte of Destination / MPTokenIssuanceID: a signed field
        invalid(&validate_transaction(&forged).0, "signature verification failed");
    }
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

/// A transaction from raw fields (type, field, value with any length prefix), in canonical order, single-signed by
/// `k` over its own bytes: no codec involved, so a field the codec does not know can be in it.
fn assembled(mut fields: Vec<(u8, u8, Vec<u8>)>, k: &K) -> Vec<u8> {
    let sorted = |f: &mut Vec<(u8, u8, Vec<u8>)>| {
        f.sort_by_key(|x| (x.0, x.1));
        f.iter().flat_map(|(t, n, v)| [header(*t, *n), v.clone()].concat()).collect::<Vec<u8>>()
    };
    fields.push((7, 3, [vec![33], k.pk.clone()].concat()));
    let sig = k.sign(&[&b"STX\0"[..], &sorted(&mut fields.clone())].concat());
    fields.push((7, 4, [vec![sig.len() as u8], sig].concat()));
    sorted(&mut fields)
}

/// A Payment of 1 XRP from `k`, plus `extra` fields.
fn payment(k: &K, extra: Vec<(u8, u8, Vec<u8>)>) -> Vec<u8> {
    let drops = |d: u64| (0x4000_0000_0000_0000u64 | d).to_be_bytes().to_vec();
    let mut f = vec![
        (1, 2, 0u16.to_be_bytes().to_vec()),
        (2, 2, vec![0, 0, 0, 0]),
        (2, 4, 5u32.to_be_bytes().to_vec()),
        (6, 1, drops(1_000_000)),
        (6, 8, drops(12)),
        (8, 1, [vec![20], k.id().to_vec()].concat()),
        (8, 3, [vec![20], [9u8; 20].to_vec()].concat()),
    ];
    f.extend(extra);
    assembled(f, k)
}

#[test]
fn a_field_the_engine_cannot_read_is_refused_as_xrpld_refuses_it() {
    let a = secp(5);
    // A Blob no rippled 3.5.0 field is (7, 99): at the top level, and inside a Memo of the Memos array.
    let top = payment(&a, vec![(7, 99, vec![2, 0xAB, 0xCD])]);
    let memo = [&[0xEA][..], &[0x7D, 0x01, 0xAB], &[0x70, 0x63, 0x01, 0xCD], &[0xE1]].concat();
    let nested = payment(&a, vec![(15, 9, [memo, vec![0xF1]].concat())]);
    for tx in [&top, &nested] {
        let (r, _, fields) = validate_transaction(tx);
        assert_eq!(r, ValidationResult::Invalid("invalidTransaction: Unknown field (type 7, field 99)".into()));
        assert!(fields.is_none(), "not a transaction the engine read: the feed shows it undecoded");
    }
    // The same Payment without the field, and with a Memo of known fields: Valid (the refusal is the field's).
    assert_eq!(validate_transaction(&payment(&a, vec![])).0, ValidationResult::Valid);
    let memo = [&[0xEA][..], &[0x7D, 0x01, 0xAB], &[0xE1]].concat();
    assert_eq!(validate_transaction(&payment(&a, vec![(15, 9, [memo, vec![0xF1]].concat())])).0, ValidationResult::Valid);
    // A field of rippled 3.5.0 the old codec (0.1) did not know, VaultCreate's SubscriptionDate (UInt32 75): read,
    // and its signature checked (here on a Payment, which xrpld's template would refuse later; the mempool's check
    // is the signature's).
    assert_eq!(validate_transaction(&payment(&a, vec![(2, 75, 7u32.to_be_bytes().to_vec())])).0, ValidationResult::Valid);
    // Its signature over the bytes: a flipped byte of the new field is a forgery.
    let mut forged = payment(&a, vec![(2, 75, 7u32.to_be_bytes().to_vec())]);
    let at = forged.windows(2).position(|w| w == [0x20, 75]).expect("the field") + 5;
    forged[at] ^= 1;
    invalid(&validate_transaction(&forged).0, "signature verification failed");
}

fn rpc_state() -> xrpl_node::rpc::handlers::AppState {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    xrpl_node::rpc::handlers::AppState {
        mempool: Arc::new(xrpl_node::mempool::TransactionQueue::new(100)),
        start_time: std::time::Instant::now(),
        peer_count: Arc::new(AtomicUsize::new(0)),
        latest_ledger: Arc::new(parking_lot::RwLock::new(None)),
    }
}

fn submit(state: &xrpl_node::rpc::handlers::AppState, blob: &[u8]) -> Value {
    xrpl_node::rpc::handlers::handle_rpc("submit", &json!([{"tx_blob": hex::encode_upper(blob)}]), state)
}

/// xrpld 3.5.0's `submit` result for a transaction it refuses before applying it, field for field as the released
/// xrpld answered on 2026-12-09 (standalone, JSON-RPC): `error` `invalidTransaction`, the exception, no `error_code`,
/// `error_message` null, the request echoed, `status` "error".
fn xrpld_refusal(exception: &str, blob: &[u8]) -> Value {
    json!({"error": "invalidTransaction", "error_exception": exception, "error_message": null,
           "request": {"command": "submit", "tx_blob": hex::encode_upper(blob)}, "status": "error"})
}

/// The RPC `submit` answers a field the engine cannot read as xrpld's does: `invalidTransaction`, with the exception
/// (xrpld's own words are "Unknown field"; the engine adds the field's code).
#[test]
fn submit_answers_an_unknown_field_as_xrpld() {
    let state = rpc_state();
    let a = secp(6);
    let blob = payment(&a, vec![(7, 99, vec![2, 0xAB, 0xCD])]);
    assert_eq!(submit(&state, &blob), xrpld_refusal("Unknown field (type 7, field 99)", &blob));
    // An MPTokenIssuanceCreate with a MaximumAmount: applied to the mempool (before 2026-12-09: temMALFORMED).
    let tx = json!({"TransactionType": "MPTokenIssuanceCreate", "Account": a.addr(), "Fee": "12", "Sequence": 5,
                    "MaximumAmount": "1000000"});
    let r = submit(&state, &signed(tx, &a));
    assert_eq!(r["engine_result"], json!("tesSUCCESS"), "{r}");
}

/// The RPC `submit` answers a signature that does not verify as xrpld 3.5.0's does: `invalidTransaction`, "fails local
/// checks: Invalid signature." (`checkValidity` → `STTx::checkSign`), for a flipped signature byte (secp256k1 and
/// Ed25519), a flipped signed field, and a key of no type xrpld knows. Until 2026-12-09 the engine answered
/// `temMALFORMED`. (xrpld answers a second submission of the same ID "Transaction has bad signature.", from its
/// HashRouter; the engine has no such cache and repeats the first answer.)
#[test]
fn submit_answers_a_bad_signature_as_xrpld() {
    let state = rpc_state();
    let want = |blob: &[u8]| xrpld_refusal("fails local checks: Invalid signature.", blob);
    for k in [secp(7), ed(8)] {
        let tx = json!({"TransactionType": "MPTokenIssuanceCreate", "Account": k.addr(), "Fee": "12", "Sequence": 5,
                        "MaximumAmount": "1000000000000000"});
        let blob = signed(tx, &k);
        // A byte of the signature: TxnSignature (header 74, a length byte) follows SigningPubKey (73 21, 33 bytes)
        // in canonical order; its 10th byte…
        let spk = [&[0x73, 0x21][..], &k.pk].concat();
        let at_spk = blob.windows(spk.len()).position(|w| w == spk.as_slice()).expect("SigningPubKey");
        let sig = at_spk + spk.len() + 2 + 10;
        assert_eq!(blob[at_spk + spk.len()], 0x74, "TxnSignature next");
        let mut forged = blob.clone();
        forged[sig] ^= 1;
        assert_eq!(validate_transaction(&forged).0, ValidationResult::Invalid(xrpl_node::mempool::BAD_SIGNATURE.into()));
        assert_eq!(submit(&state, &forged), want(&forged), "ed25519 {}", k.ed);
        // …and the same answer again (no cache, unlike xrpld's second answer).
        assert_eq!(submit(&state, &forged), want(&forged));
        // A signed field changed after signing.
        let mut forged = blob.clone();
        let at = uint64_at(&blob, 24);
        forged[at + 7] ^= 1;
        assert_eq!(submit(&state, &forged), want(&forged), "ed25519 {}", k.ed);
    }
    // A 33-byte key of no type xrpld knows (first byte 0x05): xrpld's `publicKeyType` fails, "Invalid signature.".
    let a = secp(9);
    let mut fields = vec![(1, 2, 0u16.to_be_bytes().to_vec()), (2, 2, vec![0, 0, 0, 0]), (2, 4, 5u32.to_be_bytes().to_vec()),
                          (6, 1, (0x4000_0000_0000_0000u64 | 1_000_000).to_be_bytes().to_vec()),
                          (6, 8, (0x4000_0000_0000_0000u64 | 12).to_be_bytes().to_vec()),
                          (8, 1, [vec![20], a.id().to_vec()].concat()), (8, 3, [vec![20], [9u8; 20].to_vec()].concat())];
    fields.push((7, 3, [vec![33, 0x05], vec![0x11; 32]].concat()));
    fields.push((7, 4, [vec![2], vec![0x30, 0x00]].concat()));
    fields.sort_by_key(|x| (x.0, x.1));
    let blob: Vec<u8> = fields.iter().flat_map(|(t, n, v)| [header(*t, *n), v.clone()].concat()).collect();
    assert_eq!(submit(&state, &blob), want(&blob));
    // A genuine one is still applied to the mempool.
    let tx = json!({"TransactionType": "Payment", "Account": a.addr(), "Destination": secp(10).addr(), "Fee": "12",
                    "Sequence": 5, "Amount": "1000000"});
    assert_eq!(submit(&state, &signed(tx, &a))["engine_result"], json!("tesSUCCESS"));
}

/// Without feature `pq`, the three fields mainline xrpld holds to `publicKeyType` (`develop` b099b259f): a
/// `PaymentChannelCreate`'s `PublicKey` (`PaymentChannelCreate.cpp:66-67`, `temMALFORMED`), a `PaymentChannelClaim`'s
/// `PublicKey` with a `Signature` (`PaymentChannelClaim.cpp:80-81`, `temMALFORMED`; then the signature,
/// `temBAD_SIGNATURE`) and a non-empty `AccountSet` `MessageKey` (`AccountSet.cpp:145-149`, `telBAD_PUBLIC_KEY`).
/// Mainline's `publicKeyType` (`PublicKey.cpp:208-219`) knows secp256k1 and Ed25519 only: every other shape is refused,
/// the post-quantum ones and P-256 included. The keys are of the right shape only (these checks read no more).
#[cfg(not(feature = "pq"))]
#[test]
fn channel_and_message_keys_hold_to_mainline_key_types() {
    let a = secp(1);
    let shaped = |len: usize, first: u8| {
        let mut k = vec![0x5A; len];
        k[0] = first;
        k
    };
    let keys = [
        ("secp256k1", secp(2).pk, true),
        ("Ed25519", ed(3).pk, true),
        ("1312 bytes (ML-DSA-44's shape)", shaped(1312, 0x31), false),
        ("897 bytes, 09 (Falcon-512's)", shaped(897, 0x09), false),
        ("65 bytes, F6 (P-256's)", shaped(65, 0xF6), false),
        ("33 bytes, F5 (SLH-DSA's)", shaped(33, 0xF5), false),
        ("49 bytes, F7 (SHRINCS's)", shaped(49, 0xF7), false),
        ("1952 bytes (ML-DSA-65's)", shaped(1952, 0x32), false),
        ("21 bytes, F1 (a UOV reference)", shaped(21, 0xF1), false),
        ("33 bytes, 05", shaped(33, 0x05), false),
    ];
    let mut wrong = Vec::new();
    for (name, k, enabled) in &keys {
        let key = hex::encode_upper(k);
        let create = json!({"TransactionType": "PaymentChannelCreate", "Account": a.addr(), "Destination":
                            secp(9).addr(), "Amount": "1000000", "SettleDelay": 86400, "PublicKey": key,
                            "Fee": "12", "Sequence": 5});
        let claim = json!({"TransactionType": "PaymentChannelClaim", "Account": a.addr(), "Channel": "AB".repeat(32),
                           "Balance": "1000", "Amount": "1000", "PublicKey": key,
                           "Signature": "CD".repeat(64), "Fee": "12", "Sequence": 5});
        let message = json!({"TransactionType": "AccountSet", "Account": a.addr(), "MessageKey": key, "Fee": "12",
                             "Sequence": 5});
        let got = [create, claim, message].map(|tx| validate_transaction(&signed(tx, &a)).0);
        let want = |r: &ValidationResult, i: usize| match (i, enabled) {
            (0 | 2, true) => *r == ValidationResult::Valid,
            (1, true) => matches!(r, ValidationResult::Invalid(m) if m.starts_with("temBAD_SIGNATURE")),
            (0 | 1, false) => matches!(r, ValidationResult::Invalid(m) if m.starts_with("temMALFORMED")),
            (_, false) => matches!(r, ValidationResult::Held(m) if m.starts_with("telBAD_PUBLIC_KEY")),
            _ => unreachable!(),
        };
        for (i, field) in ["channel create", "channel claim", "MessageKey"].iter().enumerate() {
            if !want(&got[i], i) {
                let want = if *enabled { "taken" } else { "refused" };
                wrong.push(format!("{name} in a {field}: want {want}, got {:?}", got[i]));
            }
        }
    }
    let n = 3 * keys.len();
    assert!(wrong.is_empty(), "{} of {n} answers differ from mainline xrpld's:\n{}", wrong.len(), wrong.join("\n"));
}
