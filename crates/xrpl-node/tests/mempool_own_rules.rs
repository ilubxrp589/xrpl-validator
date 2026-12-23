//! Feature `pq`, AlphaNet's profile: what every one of the 49 types that had no rules of its own in the engine until
//! 2026-12-23 may hold (its template) and which flags it may set, as AlphaNet's build `c755b98` declares them
//! (`tests/vectors/alphanet_templates_c755b98.json`). Each family's own rules have their own test file.
//! `docs/post-quantum/alphanet-own-rules-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_own_rules -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::own::*;
use authority_world::*;
use serde_json::{json, Value};
use xrpl_node::mempool::{validate_transaction_predicted, ValidationResult};
use xrpl_node::pq;

fn said(tx: Value, k: &Key, w: &World) -> String {
    let blob = single(tx, k);
    match validate_transaction_predicted(&blob, &|k: &[u8; 32]| w.entries.get(k).cloned()).0 {
        ValidationResult::Valid => "Valid".into(),
        ValidationResult::Invalid(s) => s,
        ValidationResult::Held(s) => format!("held {s}"),
    }
}

fn shape(s: &str) -> bool {
    s.contains("is required but missing.") || s.contains("found in disallowed location.")
}

/// A field a type requires, left out; and a field of another type, put in: xrpld cannot build either transaction.
#[test]
fn the_fields_of_each_type() {
    let _g = serial();
    let k = secp(1);
    let w = World::new().root(&k.id(), 0, json!({}));
    let mut bad = Vec::new();
    let mut rows = 0;
    let types = templates();
    assert_eq!(types.len(), 49);
    for t in &types {
        let name = t["name"].as_str().unwrap();
        let mut check = |what: String, tx: Value, want: Option<String>| {
            rows += 1;
            let got = said(tx, &k, &w);
            let right = match &want {
                Some(text) => got == format!("invalidTransaction: {text}"),
                None => !shape(&got),
            };
            if !right {
                bad.push(format!("{name}, {what}: {got}; want {want:?}"));
            }
        };
        check("every field it requires".into(), with_required(t, &k), None);
        for f in t["fields"].as_array().unwrap() {
            let n = f["field"].as_str().unwrap();
            let mut tx = with_required(t, &k);
            if f["style"] == "Required" {
                tx.as_object_mut().unwrap().remove(n);
                check(format!("without {n}"), tx, Some(format!("Field '{n}' is required but missing.")));
            } else if f["type"] != 14 && f["type"] != 15 {
                tx[n] = sample(f);
                check(format!("with {n}"), tx, None);
            }
        }
        let mut tx = with_required(t, &k);
        tx["TransferRate"] = json!(1_000_000_000);
        check("with a TransferRate".into(), tx, Some("Field 'TransferRate' found in disallowed location.".into()));
    }
    // Under the profile that does not have these types, their numbers are no types at all.
    pq::force_profile(Some(pq::Profile::Quantum));
    let other = said(with_required(&types[0], &k), &k, &w);
    done();
    assert!(!shape(&other), "{other}");
    assert!(bad.is_empty(), "{} of {rows} differ:\n{}", bad.len(), bad.join("\n"));
    println!("{rows} rows as expected");
}

/// Each flag alone: a type's own, the two every transaction may carry, and every other bit (`temINVALID_FLAG`).
#[test]
fn the_flags_of_each_type() {
    let _g = serial();
    let k = secp(2);
    let w = World::new().root(&k.id(), 0, json!({}));
    let mut bad = Vec::new();
    let mut rows = 0;
    for t in &templates() {
        let own = t["flags"].as_u64().unwrap();
        // Bit 30 is tfInnerBatchTxn, which never stands alone; bit 31 is tfFullyCanonicalSig.
        for bit in (0..30).chain([31]) {
            rows += 1;
            let mut tx = with_required(t, &k);
            tx["Flags"] = json!(1u64 << bit);
            let refused = said(tx, &k, &w).starts_with("temINVALID_FLAG: The transaction has an invalid flag.");
            let allowed = bit == 31 || own & (1 << bit) != 0;
            // A type's own rules may still refuse a flag it knows, for what stands beside it.
            if !allowed && !refused || bit == 31 && refused && own == 0 {
                bad.push(format!("{} bit {bit}: refused {refused}", t["name"]));
            }
        }
    }
    done();
    assert!(bad.is_empty(), "{} of {rows} differ:\n{}", bad.len(), bad.join("\n"));
    println!("{rows} rows as expected");
}

/// An MPT in a field whose template does not say that it may hold one (`invalidMPTAmountInTx`): OptionPairCreate's two
/// assets, OptionCreate's asset, strike and premium.
#[test]
fn an_mpt_only_where_the_template_says_so() {
    let _g = serial();
    let k = secp(3);
    let w = World::new().root(&k.id(), 0, json!({}));
    let id = h(&[0x05; 24]);
    let mut bad = Vec::new();
    let mut refused = Vec::new();
    for t in &templates() {
        for f in t["fields"].as_array().unwrap().iter().filter(|f| f["type"] == 6 || f["type"] == 24) {
            let mut tx = with_required(t, &k);
            tx[f["field"].as_str().unwrap()] =
                if f["type"] == 6 { json!({"mpt_issuance_id": id, "value": "1"}) } else { json!({"mpt_issuance_id": id}) };
            let got = said(tx, &k, &w) == "Amount can not be MPT.";
            if got == f["mpt"].as_bool().unwrap() {
                bad.push(format!("{} {}: refused {got}", t["name"], f["field"]));
            }
            if got {
                refused.push(format!("{}.{}", t["name"].as_str().unwrap(), f["field"].as_str().unwrap()));
            }
        }
    }
    done();
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert_eq!(refused.len(), 5, "{refused:?}");
}
