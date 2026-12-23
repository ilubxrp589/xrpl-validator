//! Feature `pq`: an escrow's condition and fulfillment in the mempool check, and escrows that a key releases (XRPLF's
//! `xrplf/escrow-key-condition` 9e1d6a1f12), by the amendments that are on. The rules and the drill:
//! `docs/post-quantum/escrow-key-condition-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_escrow_key -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::{context, note_in_flight, set_in_flight, set_parent_close_time, validate_transaction_predicted, Prediction};
use xrpl_node::pq;

const KEY: &str = "EscrowKeyCondition";
const FIX: &str = "fixCleanup3_5_0";
const NOW: u32 = 10_000;

fn der(tag: u8, v: &[u8]) -> Vec<u8> {
    let len = match v.len() {
        n @ 0..=127 => vec![n as u8],
        n @ 128..=255 => vec![0x81, n as u8],
        n => vec![0x82, (n >> 8) as u8, n as u8],
    };
    [&[tag][..], &len, v].concat()
}

fn condition(key: &[u8]) -> String {
    let hash = Sha256::digest(der(0x30, &der(0x80, key)));
    let cost = if key.len() < 128 { vec![key.len() as u8] } else { (key.len() as u16).to_be_bytes().to_vec() };
    h(&der(0xA5, &[der(0x80, &hash), der(0x81, &cost)].concat()))
}

fn escrow_id(owner: &Key, seq: u32) -> [u8; 32] {
    keylet::escrow_key(&owner.id(), seq).0
}

/// `k`'s fulfillment for the escrow `owner` made with `seq` on network `net`.
fn fulfillment(k: &Key, owner: &Key, seq: u32, net: u32) -> String {
    let message = [&b"ECD\0"[..], &net.to_be_bytes(), &escrow_id(owner, seq)].concat();
    h(&der(0xA5, &[der(0x80, k.pk()), der(0x81, &k.sign(&message))].concat()))
}

fn preimage(p: &[u8]) -> (String, String) {
    let hash = Sha256::digest(p);
    (h(&der(0xA0, &[der(0x80, &hash), der(0x81, &[p.len() as u8])].concat())), h(&der(0xA0, &der(0x80, p))))
}

/// The verdict, and the prediction's code (or `unknown`, or `none`).
fn judge(blob: &[u8], w: &World) -> (String, String) {
    let (r, _, _, p) = validate_transaction_predicted(blob, &|k: &[u8; 32]| w.entries.get(k).cloned());
    let p = match p {
        Prediction::None => "none".into(),
        Prediction::Unknown(_) => "unknown".into(),
        Prediction::Code(c) => c.split(':').next().unwrap_or_default().to_string(),
    };
    (verdict(&r), p)
}

struct Rows(Vec<String>, usize);

impl Rows {
    fn row(&mut self, name: &str, blob: &[u8], w: &World, want: (&str, &str)) {
        self.1 += 1;
        let got = judge(blob, w);
        if (got.0.as_str(), got.1.as_str()) != want {
            self.0.push(format!("{name}: {got:?}, want {want:?}"));
        }
    }
    fn finish(self) {
        set_parent_close_time(None);
        done();
        assert!(self.0.is_empty(), "{} of {} differ:\n{}", self.0.len(), self.1, self.0.join("\n"));
        println!("{} rows as expected", self.1);
    }
}

const BAD: (&str, &str) = ("Invalid temMALFORMED", "none");

/// What an EscrowCreate may have as its condition.
#[test]
fn a_condition_on_an_escrow() {
    let _g = serial();
    let (a, k) = (secp(1), slh(2));
    let w = World::new().root(&a.id(), 0, json!({}));
    let make = |c: &str| {
        let mut t = typed("EscrowCreate", &a, 100, json!({"Destination": addr(&[9; 20]), "Amount": "5", "CancelAfter": 900_000_000}));
        if !c.is_empty() {
            t["Condition"] = json!(c);
        }
        single(t, &a)
    };
    let ok = ("Valid", "none");
    let mut t = Rows(Vec::new(), 0);
    let (named, hash) = (condition(k.pk()), preimage(b"secret").0);
    amendments(&[KEY, FIX]);
    t.row("C1 a key's", &make(&named), &w, ok);
    t.row("C2 a preimage's", &make(&hash), &w, ok);
    // Neither a condition nor a time from which it may be finished.
    t.row("C3 none", &make(""), &w, ("Invalid temMALFORMED", "none"));
    t.row("C4 Ed25519-SHA-256, which rippled does not take", &make(&format!("A4{}", &named[2..])), &w, BAD);
    t.row("C5 a byte after it", &make(&format!("{named}00")), &w, BAD);
    // The hash of a key this ledger does not know: it does not show.
    t.row("C6 the hash of 897 bytes of anything", &make(&condition(&[9; 897])), &w, ok);
    amendments(&[FIX]);
    t.row("C7 a key's, the amendment off", &make(&named), &w, BAD);
    t.row("C8 a preimage's, the amendment off", &make(&hash), &w, ok);
    context::force_amendments(None);
    t.row("C9 a key's, the amendments not known", &make(&named), &w, ok);
    t.finish();
}

/// What finishes an escrow that a key releases: that key's signature, for that escrow, on that network.
#[test]
fn a_key_finishes_its_escrow() {
    let _g = serial();
    // a made the escrow with sequence 7; f, a stranger, finishes it with k's signature. Network 0 in these tests.
    let (a, f, k, x) = (secp(11), secp(12), slh(13), slh(14));
    let named = condition(k.pk());
    let base = World::new().root(&a.id(), 0, json!({})).root(&f.id(), 0, json!({}));
    let with = |extra: Value| {
        let mut e = json!({"LedgerEntryType": "Escrow", "Account": a.addr(), "Destination": addr(&[9; 20]), "Amount": "5", "Flags": 0,
                           "OwnerNode": "0", "Condition": named});
        for (n, v) in extra.as_object().unwrap() {
            e[n] = v.clone();
        }
        let mut w = base.clone();
        w.entries.insert(escrow_id(&a, 7), DEFS.encode(&e).unwrap());
        w
    };
    let w = with(json!({}));
    let finish = |c: &str, fulfillment: Option<&str>| {
        let mut t = typed("EscrowFinish", &f, 100_000, json!({"Owner": a.addr(), "OfferSequence": 7}));
        if !c.is_empty() {
            t["Condition"] = json!(c);
        }
        if let Some(x) = fulfillment {
            t["Fulfillment"] = json!(x);
        }
        single(t, &f)
    };
    let good = fulfillment(&k, &a, 7, 0);
    let mut flipped = hex::decode(&good).unwrap();
    let at = flipped.len() - 5;
    flipped[at] ^= 1;
    let (met, wrong) = (("Valid", "unknown"), ("Valid", "tecCRYPTOCONDITION_ERROR"));
    let mut t = Rows(Vec::new(), 0);
    set_parent_close_time(Some(NOW));
    amendments(&[KEY, FIX]);
    t.row("F1 the key's signature", &finish(&named, Some(&good)), &w, met);
    t.row("F2 another key's, with this key's condition", &finish(&named, Some(&fulfillment(&x, &a, 7, 0))), &w, wrong);
    t.row("F3 for another escrow", &finish(&named, Some(&fulfillment(&k, &a, 8, 0))), &w, wrong);
    t.row("F4 for another network", &finish(&named, Some(&fulfillment(&k, &a, 7, 1))), &w, wrong);
    t.row("F5 one bit changed", &finish(&named, Some(&h(&flipped))), &w, wrong);
    let other = condition(x.pk());
    t.row("F6 another key's condition and signature", &finish(&other, Some(&fulfillment(&x, &a, 7, 0))), &w, wrong);
    t.row("F7 no such escrow", &finish(&named, Some(&good)), &base, ("Valid", "tecNO_TARGET"));
    let later = with(json!({"FinishAfter": NOW}));
    t.row("F8 the very second it may be", &finish(&named, Some(&good)), &later, ("Valid", "tecNO_PERMISSION"));
    t.row("F9 a second later", &finish(&named, Some(&good)), &with(json!({"FinishAfter": NOW - 1})), met);
    t.row("F10 the last second", &finish(&named, Some(&good)), &with(json!({"CancelAfter": NOW})), met);
    t.row("F11 too late", &finish(&named, Some(&good)), &with(json!({"CancelAfter": NOW - 1})), ("Valid", "tecNO_PERMISSION"));
    set_parent_close_time(None);
    t.row("F12 the time not known", &finish(&named, Some(&good)), &later, met);

    t.row("M1 a condition and no fulfillment", &finish(&named, None), &w, BAD);
    t.row("M2 a fulfillment and no condition", &finish("", Some(&good)), &w, BAD);
    t.row("M3 neither", &finish("", None), &w, ("Valid", "none"));
    t.row("M4 a fulfillment without a signature", &finish(&named, Some("A5028000")), &w, BAD);
    let nobody = |n: usize| h(&der(0xA5, &[der(0x80, &vec![5; n]), der(0x81, &[1; 64])].concat()));
    t.row("M5 a key of no algorithm", &finish(&named, Some(&nobody(33))), &w, BAD);
    pq::force_quantum_sphincs(Some(false));
    t.row("M6 its algorithm is off", &finish(&named, Some(&good)), &w, BAD);
    pq::force_quantum_sphincs(Some(true));
    amendments(&[FIX]);
    t.row("M7 the amendment is off", &finish(&named, Some(&good)), &w, BAD);
    amendments(&[KEY]);
    t.row("M8 fixCleanup3_5_0 off: malformed takes the fee", &finish(&named, Some("A5028000")), &w, wrong);
    amendments(&[KEY, FIX, "SmartEscrow"]);
    t.row("S1 SmartEscrow on: the destination is looked at first", &finish(&named, Some(&nobody(33))), &w, BAD);
    t.row("S2 the same, another key's", &finish(&named, Some(&fulfillment(&x, &a, 7, 0))), &w, met);
    let (c, p) = preimage(b"secret");
    t.row("P1 a preimage, as before", &finish(&c, Some(&p)), &w, ("Valid", "none"));
    t.finish();
}

/// An escrow that a pending transaction makes is not "no such escrow".
#[test]
fn an_escrow_in_flight() {
    let _g = serial();
    let (a, f, k) = (secp(21), secp(22), secp(23));
    amendments(&[KEY, FIX]);
    let w = World::new().root(&a.id(), 0, json!({})).root(&f.id(), 0, json!({}));
    let named = condition(k.pk());
    let make = json!({"Destination": addr(&[9; 20]), "Amount": "5", "CancelAfter": 900_000_000, "Condition": named});
    let make = single(typed("EscrowCreate", &a, 100, make), &a);
    let finish = json!({"Owner": a.addr(), "OfferSequence": 5, "Condition": named, "Fulfillment": fulfillment(&k, &a, 5, 0)});
    let finish = single(typed("EscrowFinish", &f, 100_000, finish), &f);
    let alone = judge(&finish, &w);
    set_in_flight(true);
    assert!(note_in_flight(&make));
    let after = judge(&finish, &w);
    set_in_flight(false);
    done();
    assert_eq!((alone.0.as_str(), alone.1.as_str()), ("Valid", "tecNO_TARGET"));
    assert_eq!((after.0.as_str(), after.1.as_str()), ("Valid", "unknown"));
}
