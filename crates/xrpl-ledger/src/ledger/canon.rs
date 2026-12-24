//! The codec's canonical spelling of engine JSON (moved from
//! `xrpl_node::native_apply`, which re-exports it): one table for every path
//! that serializes an object or a transaction — the byte compare, the Batch
//! inner ids the harness pairs with the ledger (`batch_inner_ids`) and the
//! inner ids the engine itself stamps (`tx::batch`, finding 396).

use serde_json::Value;

/// Re-spell engine-internal JSON into the forms the binary codec reads (the
/// same function backs differential_probe's byte census): a 40-hex AccountID
/// becomes its base58 address. Nothing else is changed.
///
/// **UInt64 fields pass through as they are, and must.** Engine JSON spells
/// them as rippled's JSON does (`STUInt64::getJson`, `STParsedJSON`): base 10
/// for the `kSmdBaseTen` fields (`MaximumAmount`, `OutstandingAmount`,
/// `MPTAmount`, `LockedAmount`), hex for every other, or a JSON integer; and
/// the codec (the SDK's core, 0.9) reads each exactly that way. Until
/// 2026-12-09 the engine built with the SDK's 0.1 codec, whose encoder read
/// every UInt64 string as hex, and this function wrote the four base-10 fields
/// as 16 hex digits for it. Kept against 0.9, that re-spelling is read back in
/// base 10: an error when the hex has a letter, and **a different number,
/// silently, when it has none** (`MaximumAmount` 100 became "0000000000000064"
/// and then 64 in the state's bytes). The tests below hold every UInt64 field
/// of the codec's definitions to a byte-exact round trip, and the engine's
/// spellings to the numbers they mean, so a codec whose radix differs from the
/// engine's fails here rather than in a ledger hash.
pub fn canon_for_encode(v: &mut Value) {
    const ACCTS: &[&str] = &[
        "Account", "Owner", "Destination", "Issuer", "RegularKey", "Authorize",
        "Unauthorize", "NFTokenMinter", "Holder", "OtherChainSource",
        "AttestationSignerAccount", "AttestationRewardAccount", "LockingChainDoor",
        "IssuingChainDoor", "issuer",
        // 2026-08-31: every remaining AccountID-typed SField (definitions.json
        // census). "Subject" alone was 386 of 19.8M hydrate-audit failures —
        // every Credential in the mirror was unencodable, its 40-hex Subject
        // fed to the base58 address parser (InvalidBase58/InvalidAddress).
        "Subject", "Delegate", "Counterparty", "Borrower",
        "OtherChainDestination", "EmitCallback", "HookAccount",
        // AlphaNet's (its `server_definitions` of build c755b98), and Sponsor's.
        "Sponsor", "HighSponsor", "LowSponsor", "CounterpartySponsor", "Sponsee", "SigningFor", "ContractAccount", "Manager",
        "Valuer", "Guardian", "Builder", "Backup", "Beneficiary",
    ];
    match v {
        Value::Array(a) => {
            for e in a {
                canon_for_encode(e);
            }
        }
        Value::Object(o) => {
            for (name, val) in o.iter_mut() {
                if ACCTS.contains(&name.as_str()) {
                    if let Some(s) = val.as_str() {
                        if s.len() == 40 {
                            if let Ok(b) = hex::decode(s) {
                                if let Ok(arr) = <[u8; 20]>::try_from(b.as_slice()) {
                                    *val = Value::String(
                                        xrpl_core::AccountId::from_bytes(arr).to_address(),
                                    );
                                }
                            }
                        }
                    }
                } else {
                    canon_for_encode(val);
                }
            }
        }
        _ => {}
    }
}

/// Real vault-era ledger objects through the path the engine and the node use
/// for object bytes: `xrpl_core::codec::decode::decode_transaction_binary` to
/// engine JSON, [`canon_for_encode`], `encode_transaction_json` back to the
/// bytes the state tree hashes. The objects are XRPL Devnet's (ledger
/// 7131244; see `keylet::vault_devnet_fixture`). An object "survives" when
///
///  1. decoding its bytes keeps every field rippled's own JSON shows, with
///     rippled's value for every STNumber and STInt32 field;
///  2. the decoded JSON encodes back to the same bytes;
///  3. rippled's JSON encodes to the same bytes.
///
/// The codec is the SDK's (`xrpl-core`, a path dependency), so what fails
/// here fails for every Vault the node would store or hash.
#[cfg(test)]
mod vault_devnet_round_trip_tests {
    use super::canon_for_encode;
    use crate::ledger::keylet::vault_devnet_fixture::object;
    use serde_json::{json, Value};
    use xrpl_core::codec::decode::decode_transaction_binary;
    use xrpl_core::codec::encode::encode_transaction_json;

    /// Keys rippled's `ledger_entry` adds that are not fields of the object.
    const NOT_FIELDS: [&str; 2] = ["index", "mpt_issuance_id"];
    /// The STNumber (type 9) and STInt32 (type 10) fields of the three
    /// objects (ledger_entries.macro:492-626).
    const NUMBER_FIELDS: [&str; 15] = [
        "AssetsTotal", "AssetsAvailable", "AssetsMaximum", "LossUnrealized", "DebtTotal", "DebtMaximum",
        "CoverAvailable", "LoanOriginationFee", "LoanServiceFee", "LatePaymentFee", "ClosePaymentFee",
        "PeriodicPayment", "PrincipalOutstanding", "TotalValueOutstanding", "ManagementFeeOutstanding",
    ];

    fn survives(name: &str) {
        let (mut theirs, blob) = object(name);
        for k in NOT_FIELDS {
            theirs.as_object_mut().unwrap().remove(k);
        }
        let decoded = decode_transaction_binary(&blob).unwrap_or_else(|e| panic!("{name}: decode: {e:?}"));
        for (field, value) in theirs.as_object().unwrap() {
            assert!(decoded.get(field).is_some(), "{name}: decoding dropped {field}; decoded {decoded}");
            if NUMBER_FIELDS.contains(&field.as_str()) || field == "LoanScale" {
                assert_eq!(&decoded[field], value, "{name}: {field}");
            }
        }
        assert_eq!(decoded.as_object().unwrap().len(), theirs.as_object().unwrap().len(), "{name}: decoded {decoded}");

        let mut ours = decoded.clone();
        canon_for_encode(&mut ours);
        let again = encode_transaction_json(&ours).unwrap_or_else(|e| panic!("{name}: encode decoded: {e:?}"));
        assert_eq!(hex::encode_upper(&again), hex::encode_upper(&blob), "{name}: decoded JSON re-encodes differently");

        canon_for_encode(&mut theirs);
        let from_json = encode_transaction_json(&theirs).unwrap_or_else(|e| panic!("{name}: encode rippled JSON: {e:?}"));
        assert_eq!(hex::encode_upper(&from_json), hex::encode_upper(&blob), "{name}: rippled's JSON encodes differently");
    }

    #[test]
    fn an_xrp_vault_survives() {
        survives("vault_xrp");
    }

    /// Needs the SDK codec of branch validator-k256-vault (48828ff): sfSubscriptionDate,
    /// sfRedemptionDate, sfLEVersion, sfVaultKind, sfReferenceHolding and STI_INT32. On the
    /// older codec (validator-k256 6711d13 / c6fd55d) this fails.
    #[test]
    fn a_closed_ended_iou_vault_survives() {
        survives("vault_usd_closed_ended");
    }

    #[test]
    fn a_loan_broker_survives() {
        survives("loan_broker_xrp");
        survives("loan_broker_usd");
    }

    /// Needs the SDK codec of branch validator-k256-vault (48828ff): sfSubscriptionDate,
    /// sfRedemptionDate, sfLEVersion, sfVaultKind, sfReferenceHolding and STI_INT32. On the
    /// older codec (validator-k256 6711d13 / c6fd55d) this fails.
    #[test]
    fn a_loan_survives() {
        survives("loan_usd");
    }

    #[test]
    fn a_share_issuance_survives() {
        survives("share_issuance_xrp");
    }

    /// Needs the SDK codec of branch validator-k256-vault (48828ff): sfSubscriptionDate,
    /// sfRedemptionDate, sfLEVersion, sfVaultKind, sfReferenceHolding and STI_INT32. On the
    /// older codec (validator-k256 6711d13 / c6fd55d) this fails — or, for this object,
    /// would decode without the field and say nothing.
    #[test]
    fn a_share_issuance_with_a_reference_holding_survives() {
        survives("share_issuance_usd");
    }

    #[test]
    fn a_pseudo_account_root_survives() {
        survives("vault_pseudo_xrp");
        survives("vault_pseudo_usd");
        survives("loan_broker_pseudo_usd");
    }

    /// Inventory Q5 — STNumber on the wire (STNumber.cpp:68-107,
    /// Number.h:691-726): a signed 64-bit mantissa and a signed 32-bit
    /// exponent, big-endian, the mantissa normalised to nineteen digits and,
    /// above 2^63 − 1, written as a tenth of itself with the exponent one
    /// higher; zero is mantissa 0 with exponent i32::MIN. In JSON it is the
    /// string `to_string(Number)` gives (Number.cpp:1413-1505). Each value
    /// must go JSON → bytes → JSON unchanged.
    #[test]
    fn the_codec_round_trips_stnumber_byte_exactly() {
        let wire = |m: i64, e: i32| {
            let mut b = vec![0x94u8]; // STI_NUMBER (9), sfAssetsTotal (4)
            b.extend_from_slice(&m.to_be_bytes());
            b.extend_from_slice(&e.to_be_bytes());
            b
        };
        let cases: [(&str, i64, i32); 9] = [
            ("0", 0, i32::MIN),
            ("1", 1_000_000_000_000_000_000, -18),
            ("10000", 1_000_000_000_000_000_000, -14),
            ("-25.5", -2_550_000_000_000_000_000, -17),
            ("10000.15696446053", 1_000_015_696_446_053_000, -14),
            ("25.01593752207985077", 2_501_593_752_207_985_077, -17),
            // 9.5e18 is above 2^63 − 1: a tenth of it, exponent + 1.
            ("9500000000000000000", 950_000_000_000_000_000, 1),
            ("9223372036854775807", 9_223_372_036_854_775_807, 0),
            // Outside [-28, -8] the string is scientific, trailing zeros off.
            ("1e-30", 1_000_000_000_000_000_000, -48),
        ];
        for (text, mantissa, exponent) in cases {
            let bytes = encode_transaction_json(&json!({"AssetsTotal": text})).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            assert_eq!(hex::encode_upper(&bytes), hex::encode_upper(wire(mantissa, exponent)), "{text} encodes");
            let back = decode_transaction_binary(&bytes).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            assert_eq!(back["AssetsTotal"], Value::String(text.to_string()), "{text} decodes");
        }
    }

    /// Inventory Q5 — STInt32 (STInteger.cpp; `sfLoanScale`, INT32 1): four
    /// bytes, two's complement, big-endian; a JSON number. The bytes are the
    /// devnet Loan's own (`A1 FFFFFFF5` = -11).
    /// Needs the SDK codec of branch validator-k256-vault (48828ff); fails on the older one.
    #[test]
    fn the_codec_round_trips_stint32_byte_exactly() {
        for (value, bytes) in [(-11i64, "A1FFFFFFF5"), (0, "A100000000"), (7, "A100000007"), (i32::MIN as i64, "A180000000")] {
            let encoded = encode_transaction_json(&json!({"LoanScale": value})).unwrap_or_else(|e| panic!("{value}: {e:?}"));
            assert_eq!(hex::encode_upper(&encoded), bytes, "{value} encodes");
            let back = decode_transaction_binary(&encoded).unwrap_or_else(|e| panic!("{value}: {e:?}"));
            assert_eq!(back["LoanScale"], json!(value), "{value} decodes");
        }
    }
}

/// Every UInt64 field through [`canon_for_encode`] and the codec (2026-12-09: the engine moved to the SDK's 0.9
/// core, whose encoder reads the `kSmdBaseTen` fields in base 10, as rippled does; `canon_for_encode` had been
/// writing them as hex for the 0.1 codec, and 0.9 read some of those hex strings back as other numbers, silently).
/// These tests fail on any codec or canon whose radix for a UInt64 field is not the engine's.
#[cfg(test)]
mod uint64_tests {
    use super::canon_for_encode;
    use crate::ledger::field_meta::{self, SMD_BASE_TEN};
    use serde_json::{json, Value};
    use xrpl_core::codec::decode::decode_transaction_binary;
    use xrpl_core::codec::encode::encode_transaction_json;

    /// 0, 1, 100 (the recorded failure: "0000000000000064" read back as 64), 2^53 + 1 (the first integer an f64
    /// cannot hold) and 2^63 − 1 (`maxMPTokenAmount`).
    const EDGES: [u64; 5] = [0, 1, 100, (1 << 53) + 1, i64::MAX as u64];

    /// The UInt64 fields rippled 3.5.0 renders base 10 (`sfields.macro:157-165`, `kSmdBaseTen`) that the codec reads
    /// and writes as hex. None: the released halcyon-xrpl-core 0.9.0 and 0.9.1 read `ConfidentialOutstandingAmount`
    /// (nth 32) as hex (it was missing from their base-10 list, `UINT64_BASE_TEN`); the SDK's fix (its PR #62) is in
    /// the `pq/algorithms` commit this branch pins, so the codec now agrees with rippled on all five, and this test
    /// checks that it does. Production's branch (`codec/halcyon-0.9`, on the released 0.9.1) pins the old reading in
    /// this list instead. A field named here is tested as the codec's disagreement; a codec that regresses fails.
    const CODEC_READS_HEX: [&str; 0] = [];

    /// Every serialized UInt64 field in the codec's definitions: its name and field code.
    fn uint64_fields() -> Vec<(String, u8)> {
        let defs: Value = serde_json::from_str(xrpl_core::codec::definitions::DEFINITIONS_JSON).expect("definitions");
        let fields: Vec<(String, u8)> = defs["FIELDS"]
            .as_array()
            .expect("FIELDS")
            .iter()
            .filter(|f| f[1]["type"] == "UInt64" && f[1]["isSerialized"] == true)
            .map(|f| {
                let nth = f[1]["nth"].as_u64().and_then(|n| u8::try_from(n).ok()).expect("nth");
                (f[0].as_str().expect("name").to_string(), nth)
            })
            .collect();
        assert!(fields.len() >= 28, "rippled 3.5.0 has 28 UInt64 fields; the codec lists {}", fields.len());
        fields
    }

    /// The field's bytes: its header (type 3) and its value, big-endian.
    fn wire(nth: u8, n: u64) -> Vec<u8> {
        let mut b = if nth < 16 { vec![0x30 | nth] } else { vec![0x30, nth] };
        b.extend_from_slice(&n.to_be_bytes());
        b
    }

    fn encode(mut v: Value) -> Vec<u8> {
        canon_for_encode(&mut v);
        encode_transaction_json(&v).unwrap_or_else(|e| panic!("{v}: {e:?}"))
    }

    /// Whether the engine spells the field in base 10: rippled's `kSmdBaseTen`, from the engine's own field table.
    fn engine_base_ten(name: &str) -> bool {
        let meta = field_meta::by_name(name).unwrap_or_else(|| panic!("{name}: not in the engine's field table"));
        meta.meta & SMD_BASE_TEN != 0
    }

    #[test]
    fn every_uint64_field_round_trips_byte_exactly() {
        for (name, nth) in uint64_fields() {
            for n in EDGES.into_iter().chain([u64::MAX]) {
                let bytes = wire(nth, n);
                let decoded = decode_transaction_binary(&bytes).unwrap_or_else(|e| panic!("{name} {n}: decode {e:?}"));
                assert_eq!(encode(decoded.clone()), bytes, "{name} {n}: decoded {decoded} encodes back differently");
                assert_eq!(encode(json!({ name.as_str(): n })), bytes, "{name} {n}: a JSON integer");
            }
        }
    }

    #[test]
    fn the_engines_spellings_encode_the_numbers_they_mean() {
        for (name, nth) in uint64_fields() {
            let codec_hex = CODEC_READS_HEX.contains(&name.as_str());
            let decoded = decode_transaction_binary(&wire(nth, 10)).expect("decodes")[name.as_str()].clone();
            if engine_base_ten(&name) && !codec_hex {
                assert_eq!(decoded, json!("10"), "{name}: the codec decodes it base 10, as rippled renders it");
                for n in EDGES {
                    assert_eq!(encode(json!({ name.as_str(): n.to_string() })), wire(nth, n), "{name} {n} base 10");
                }
            } else if codec_hex {
                // rippled says base 10; the codec says hex (CODEC_READS_HEX). Pinned as it is.
                assert!(engine_base_ten(&name), "{name}: listed as a codec disagreement, but rippled renders it hex");
                assert_eq!(decoded, json!("000000000000000A"), "{name}: the codec decodes it as hex (its bug)");
                assert_eq!(encode(json!({ name.as_str(): "100" })), wire(nth, 0x100), "{name}: the codec reads hex");
            } else {
                assert_eq!(decoded, json!("000000000000000A"), "{name}: the codec decodes it as hex, as rippled");
                for n in EDGES {
                    for spelled in [format!("{n:x}"), format!("{n:016X}")] {
                        assert_eq!(encode(json!({ name.as_str(): spelled })), wire(nth, n), "{name} {n} hex");
                    }
                }
            }
        }
    }

    /// The MPT amount fields, one by one at each edge, as the engine writes them (a base-10 string, or an
    /// integer) and inside a ledger object and its metadata: the bytes hold the number, and decode back to it.
    #[test]
    fn mpt_amount_fields_hold_their_numbers() {
        for (name, nth) in [("MaximumAmount", 24u8), ("OutstandingAmount", 25), ("MPTAmount", 26), ("LockedAmount", 29)] {
            assert!(engine_base_ten(name), "{name}: rippled renders it base 10");
            for n in EDGES {
                let want = wire(nth, n);
                for spelled in [json!(n.to_string()), json!(n)] {
                    let bytes = encode(json!({ name: spelled }));
                    assert_eq!(hex::encode_upper(&bytes), hex::encode_upper(&want), "{name} {n} spelled {spelled}");
                    let back = decode_transaction_binary(&bytes).expect("decodes");
                    assert_eq!(back[name], json!(n.to_string()), "{name} {n} decodes back");
                }
            }
        }
        // The recorded failure: MaximumAmount 100, re-spelled "0000000000000064" by the old canon, was read back
        // by the 0.9 codec as 64 (0x40). It must stay 100 (0x64).
        let bytes = encode(json!({"MaximumAmount": "100"}));
        assert_eq!(bytes, [0x30, 24, 0, 0, 0, 0, 0, 0, 0, 0x64]);
        // An MPTokenIssuance as the engine holds it (Issuer as 40 hex digits) and a metadata node holding the
        // amounts before and after: decoded back, every amount is its number, in base 10.
        let issuer = "B5F762798A53D543A014CAF8B297CFF8F2F937E8";
        let object = json!({
            "LedgerEntryType": "MPTokenIssuance", "Flags": 0, "Issuer": issuer, "Sequence": 7,
            "MaximumAmount": "9223372036854775807", "OutstandingAmount": "9007199254740993",
            "LockedAmount": "100", "OwnerNode": "0", "PreviousTxnLgrSeq": 1,
            "PreviousTxnID": "00".repeat(32),
        });
        let back = decode_transaction_binary(&encode(object)).expect("decodes");
        assert_eq!(
            (&back["MaximumAmount"], &back["OutstandingAmount"], &back["LockedAmount"]),
            (&json!("9223372036854775807"), &json!("9007199254740993"), &json!("100"))
        );
        let meta = json!({"TransactionIndex": 0, "TransactionResult": "tesSUCCESS", "AffectedNodes": [
            {"ModifiedNode": {"LedgerEntryType": "MPToken", "LedgerIndex": "AB".repeat(32),
                "FinalFields": {"Account": issuer, "MPTAmount": "100", "Flags": 0, "OwnerNode": "0",
                    "MPTokenIssuanceID": "00".repeat(24)},
                "PreviousFields": {"MPTAmount": "1"}}}]});
        let back = decode_transaction_binary(&encode(meta)).expect("decodes");
        let node = &back["AffectedNodes"][0]["ModifiedNode"];
        assert_eq!((&node["FinalFields"]["MPTAmount"], &node["PreviousFields"]["MPTAmount"]), (&json!("100"), &json!("1")));
    }
}
