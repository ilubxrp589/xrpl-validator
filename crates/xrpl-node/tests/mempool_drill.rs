//! The mempool drill of 2026-12-08, replayed: every transaction a private network of XRPLF xrpld
//! (`xrplf/alphanet-uov-falcon` @8b755aec22, network 24199, AlphaNet's numbering) judged, through the engine's mempool
//! against that network's state as it stood. On 8 December 58 of the 68 agreed with xrpld and 10 differed, each a known
//! gap; this test holds the engine to what it answers now (`tests/vectors/mempool_drill_2026-12-08.json`: xrpld's
//! answer, the engine's answer then, the answer now and why).
//!
//! It uses only what the engine had on 8 December (`validate_transaction_with_state`, the profile and network
//! switches, the amendment guard), so the same file run against the code before 2026-12-09 shows the 8 gaps that are
//! now fixed failing, and the 2 documented differences (no open ledger, the fee cap) as they were.
//!   cargo test -p xrpl-node --features pq --test mempool_drill -- --nocapture
#![cfg(feature = "pq")]

use std::collections::HashMap;

use serde_json::Value;
use xrpl_core::crypto::signing::sha512_half;
use xrpl_node::mempool::validate::{validate_transaction_with_state, ValidationResult};
use xrpl_node::pq::{self, Profile};

type State = HashMap<[u8; 32], Vec<u8>>;

fn vectors() -> Value {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/mempool_drill_2026-12-08.json");
    serde_json::from_str(&std::fs::read_to_string(p).expect("drill vectors")).expect("json")
}

/// Keylets, written out here apart from the engine's code: SHA-512Half(0x00 ‖ space ‖ id).
fn keylet(space: u8, id: &[u8]) -> [u8; 32] {
    sha512_half(&[&[0x00, space][..], id].concat())
}

fn amount(drops: u64) -> [u8; 8] {
    (0x4000_0000_0000_0000u64 | drops).to_be_bytes()
}

fn vl(len: usize) -> Vec<u8> {
    if len <= 192 {
        vec![len as u8]
    } else if len <= 12_480 {
        let a = len - 193;
        vec![(193 + (a >> 8)) as u8, (a & 0xFF) as u8]
    } else {
        let a = len - 12_481;
        vec![(241 + (a >> 16)) as u8, ((a >> 8) & 0xFF) as u8, (a & 0xFF) as u8]
    }
}

/// FeeSettings (0x0073) with XRPFees: BaseFeeDrops 10, ReserveBaseDrops 1 XRP, ReserveIncrementDrops 0.2 XRP, as the
/// drill's network had them.
fn fee_settings() -> Vec<u8> {
    let mut e = vec![0x11, 0x00, 0x73, 0x22, 0, 0, 0, 0];
    for (f, d) in [(0x16, 10), (0x17, 1_000_000), (0x18, 200_000)] {
        e.extend_from_slice(&[0x60, f]);
        e.extend_from_slice(&amount(d));
    }
    e
}

/// AccountRoot (0x0061): LedgerEntryType, Flags, Sequence 1, OwnerCount, Balance, Account.
fn account_root(account: &[u8; 20], balance: u64) -> Vec<u8> {
    let mut e = vec![0x11, 0x00, 0x61, 0x22, 0, 0, 0, 0, 0x24, 0, 0, 0, 1, 0x20, 0x13, 0, 0, 0, 0, 0x62];
    e.extend_from_slice(&amount(balance));
    e.extend_from_slice(&[0x81, 0x14]);
    e.extend_from_slice(account);
    e
}

/// A PQPublicKey entry on AlphaNet's numbers (0x0214): LedgerEntryType, Flags, PreviousTxnLgrSeq, OwnerNode,
/// PreviousTxnID, PQPublicKeyData (VL 245), Owner, PQPublicKeyType 1 (UInt8 247).
fn uov_entry(data: &[u8], owner: &[u8; 20]) -> Vec<u8> {
    let mut e = vec![0x11, 0x02, 0x14, 0x22, 0, 0, 0, 0, 0x25, 0, 0, 0, 1, 0x34, 0, 0, 0, 0, 0, 0, 0, 0, 0x55];
    e.extend_from_slice(&[0; 32]);
    e.extend_from_slice(&[0x70, 0xF5]);
    e.extend(vl(data.len()));
    e.extend_from_slice(data);
    e.extend_from_slice(&[0x82, 0x14]);
    e.extend_from_slice(owner);
    e.extend_from_slice(&[0x00, 0x10, 0xF7, 0x01]);
    e
}

/// The UOV key form a PQKeySet 242 publishes (PQPublicKey, VL 246 `70 F6`, 46,593 bytes `F1 85 40`, `F0 01`).
fn published_form(tx: &[u8]) -> Vec<u8> {
    let at = tx.windows(7).position(|w| w == [0x70, 0xF6, 0xF1, 0x85, 0x40, 0xF0, 0x01]).expect("a UOV key form") + 5;
    tx[at..at + pq::UOV_KEY_FORM_LEN].to_vec()
}

fn id_of(address: &str) -> [u8; 20] {
    xrpl_core::address::decode_account_id(address).expect("an address")
}

/// The network's state as the drill's rows met it (see the vectors' `about`).
fn state_for(v: &Value, network: &str) -> State {
    let mut s = State::new();
    s.insert(keylet(0x65, &[]), fee_settings());
    let genesis = id_of(v["genesis"].as_str().unwrap());
    s.insert(keylet(0x61, &genesis), account_root(&genesis, 99_000_000_000_000_000));
    for (_, a) in v["accounts"][network].as_object().unwrap() {
        let id = id_of(a.as_str().unwrap());
        s.insert(keylet(0x61, &id), account_root(&id, 1_000_000_000));
    }
    if network == "on" {
        for (row, owner) in [("U2", "UA"), ("U4", "S")] {
            let t = v["transactions"].as_array().unwrap().iter().find(|t| t["id"] == row && t["network"] == "on").unwrap();
            let form = published_form(&hex::decode(t["blob"].as_str().unwrap()).unwrap());
            let key_id = pq::uov_key_id(&form);
            let owner = id_of(v["accounts"]["on"][owner].as_str().unwrap());
            s.insert(keylet(0x38, &key_id), uov_entry(&form[2..], &owner));
        }
    }
    s
}

/// The amendments a network enabled, as the Amendments object the engine reads.
fn observe(v: &Value, network: &str) {
    let ids: Vec<String> = v["amendments"][network]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| hex::encode_upper(sha512_half(n.as_str().unwrap().as_bytes())))
        .collect();
    let sle = serde_json::json!({ "Amendments": ids }).to_string();
    xrpl_node::amendment_guard::observe(1, Some(sle.as_bytes()));
}

#[test]
fn the_drill_replayed_through_the_mempool() {
    let v = vectors();
    pq::force_profile(Some(Profile::AlphaNet));
    pq::set_network_id(v["network_id"].as_u64().unwrap() as u32);
    for f in [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon, pq::force_on_chain_manifests] {
        f(None);
    }
    let (mut agree, mut fixed, mut documented, mut wrong) = (0, 0, 0, Vec::new());
    for network in ["on", "off"] {
        observe(&v, network);
        let state = state_for(&v, network);
        for t in v["transactions"].as_array().unwrap().iter().filter(|t| t["network"] == network) {
            let blob = hex::decode(t["blob"].as_str().unwrap()).unwrap();
            let (r, h, _) = validate_transaction_with_state(&blob, &|k: &[u8; 32]| state.get(k).cloned());
            assert_eq!(hex::encode_upper(h.0), t["hash"].as_str().unwrap(), "{}", t["id"]);
            let (verdict, reason) = match &r {
                ValidationResult::Valid => ("Valid", String::new()),
                ValidationResult::Invalid(m) => ("Invalid", m.clone()),
                ValidationResult::Held(m) => ("Held", m.clone()),
            };
            let want = &t["expect"];
            let ok = verdict == want["verdict"] && reason.starts_with(want["reason_starts"].as_str().unwrap());
            let why = t["why"].as_str().unwrap();
            println!(
                "{:4} {:3} {:16} xrpld {:20} engine {verdict:7} {} [{}]",
                t["id"].as_str().unwrap(),
                network,
                t["tx_type"].as_str().unwrap(),
                t["xrpld"]["submit"].as_str().unwrap(),
                reason.chars().take(60).collect::<String>(),
                if ok { why } else { "WRONG" }
            );
            if !ok {
                wrong.push(format!("{} ({network}): {verdict} {reason:?}, want {want}", t["id"]));
            } else if why.starts_with("fixed") {
                fixed += 1;
            } else if why.starts_with("documented") {
                documented += 1;
            } else {
                agree += 1;
            }
        }
    }
    pq::force_profile(None);
    pq::set_network_id(0);
    println!("{} rows: {agree} as on 8 December, {fixed} gaps fixed, {documented} documented differences", agree + fixed + documented);
    assert!(wrong.is_empty(), "{} rows differ from what the engine should answer now:\n{}", wrong.len(), wrong.join("\n"));
    assert_eq!((agree, fixed, documented), (58, 8, 2));
}
