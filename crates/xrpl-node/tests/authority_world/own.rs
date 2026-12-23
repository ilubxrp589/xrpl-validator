//! What the tests of AlphaNet's own types share (`mempool_options.rs`, `mempool_own_*.rs`): rows judged for their verdict and
//! their predicted code, and the ledger entries most families read.
#![allow(dead_code)]

use serde_json::{json, Value};
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::{set_parent_close_time, validate_transaction_predicted, Prediction};

use super::{addr, amendments, done, h, verdict, Key, World, DEFS};

/// The ledger's time in these tests.
pub const NOW: u32 = 10_000;

/// The verdict, and the prediction's code (or `unknown`, or `none`).
pub fn judged(blob: &[u8], w: &World) -> (String, String) {
    let (r, _, _, p) = validate_transaction_predicted(blob, &|k: &[u8; 32]| w.entries.get(k).cloned());
    let p = match p {
        Prediction::None => "none".into(),
        Prediction::Unknown(_) => "unknown".into(),
        Prediction::Code(c) => c.split(':').next().unwrap_or_default().to_string(),
    };
    (verdict(&r), p)
}

#[derive(Default)]
pub struct Rows(Vec<String>, usize);

impl Rows {
    pub fn row(&mut self, name: &str, blob: &[u8], w: &World, want: (&str, &str)) {
        self.1 += 1;
        let got = judged(blob, w);
        if (got.0.as_str(), got.1.as_str()) != want {
            self.0.push(format!("{name}: {got:?}, want {want:?}"));
        }
    }
    /// Refused for good with `code`.
    pub fn bad(&mut self, name: &str, blob: &[u8], w: &World, code: &str) {
        self.row(name, blob, w, (&format!("Invalid {code}"), "none"));
    }
    /// Valid, and xrpld will answer `code` (or `unknown`).
    pub fn says(&mut self, name: &str, blob: &[u8], w: &World, code: &str) {
        self.row(name, blob, w, ("Valid", code));
    }
    pub fn finish(self) {
        set_parent_close_time(None);
        done();
        assert!(self.0.is_empty(), "{} of {} differ:\n{}", self.0.len(), self.1, self.0.join("\n"));
        println!("{} rows as expected", self.1);
    }
}

/// These amendments on, beside the ones that give amounts their size on AlphaNet; the time is [`NOW`].
pub fn start(names: &[&str]) {
    let usual = ["fixCleanup3_2_0", "fixCleanup3_4_0", "SingleAssetVault", "LendingProtocol", "MPTokensV1", "Sponsor"];
    amendments(&[&usual[..], names].concat());
    set_parent_close_time(Some(NOW));
}

/// An entry as xrpld writes it: a field its template calls `soeDEFAULT` is left out when it is zero.
pub fn put(mut w: World, key: [u8; 32], mut e: Value) -> World {
    let kind = e["LedgerEntryType"].as_str().unwrap().to_string();
    let nothing = |v: &Value| *v == json!("0") || *v == json!(0) || *v == json!([]);
    for f in FORMATS[&kind].as_array().into_iter().flatten().filter(|f| f["optionality"] == 2) {
        let name = f["name"].as_str().unwrap();
        if e.get(name).is_some_and(nothing) {
            e.as_object_mut().unwrap().remove(name);
        }
    }
    w.entries.insert(key, DEFS.encode(&e).unwrap());
    w
}

/// The ledger entries' templates, from AlphaNet's own answer.
static FORMATS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/server_definitions_alphanet_c755b98_2026-12-21.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    v.get("result").unwrap_or(&v)["LEDGER_ENTRY_FORMATS"].clone()
});

pub fn index(space: u8, parts: &[&[u8]]) -> [u8; 32] {
    xrpl_core::crypto::signing::sha512_half(&[&[0x00, space][..], &parts.concat()].concat())
}

pub fn currency(code: &str) -> [u8; 20] {
    let mut c = [0u8; 20];
    if code != "XRP" {
        c[12..15].copy_from_slice(code.as_bytes());
    }
    c
}

pub fn issue(code: &str, issuer: &Key) -> Value {
    if code == "XRP" { json!({"currency": "XRP"}) } else { json!({"currency": code, "issuer": issuer.addr()}) }
}

pub fn iou(code: &str, issuer: &Key, value: &str) -> Value {
    json!({"currency": code, "issuer": issuer.addr(), "value": value})
}

/// The letters XRP as an issued currency's code.
pub const FAKE_XRP: &str = "0000000000000000000000005852500000000000";

/// The trust line of `holder` with `issuer`: the holder's balance; flags.
pub fn line(w: World, holder: &Key, issuer: &Key, code: &str, balance: &str, flags: u32) -> World {
    let low = holder.id() < issuer.id();
    let (lo, hi) = if low { (holder, issuer) } else { (issuer, holder) };
    let balance = if low || balance == "0" { balance.to_string() } else { format!("-{balance}") };
    let side = |k: &Key| json!({"currency": code, "issuer": k.addr(), "value": "100000"});
    let e = json!({"LedgerEntryType": "RippleState", "Flags": flags,
                   "Balance": {"currency": code, "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": balance},
                   "LowLimit": side(lo), "HighLimit": side(hi)});
    put(w, keylet::ripple_state_key(&holder.id(), &issuer.id(), &currency(code)).0, e)
}

/// The line's flag that the issuer's side sets (`low`: its value for the low account; the high one's is twice that).
pub fn issuers(holder: &Key, issuer: &Key, low: u32) -> u32 {
    if issuer.id() < holder.id() { low } else { low << 1 }
}

pub const LOW_FREEZE: u32 = 0x0040_0000;
pub const LOW_AUTH: u32 = 0x0004_0000;
pub const GLOBAL_FREEZE: u32 = 0x0040_0000;
pub const REQUIRE_AUTH: u32 = 0x0004_0000;
pub const DEFAULT_RIPPLE: u32 = 0x0080_0000;

/// An issuance's ID: the sequence it was made with, and its issuer.
pub fn token_id(sequence: u32, issuer: &Key) -> [u8; 24] {
    [&sequence.to_be_bytes()[..], &issuer.id()].concat().try_into().unwrap()
}

pub fn token(id: &[u8; 24], value: &str) -> Value {
    json!({"mpt_issuance_id": h(id), "value": value})
}

pub fn issuance(w: World, id: &[u8; 24], flags: u32, extra: Value) -> World {
    let mut e = json!({"LedgerEntryType": "MPTokenIssuance", "Flags": flags, "Issuer": addr(&id[4..].try_into().unwrap()),
                       "Sequence": u32::from_be_bytes(id[..4].try_into().unwrap()), "OutstandingAmount": "1000", "OwnerNode": "0"});
    for (k, v) in extra.as_object().unwrap() {
        e[k] = v.clone();
    }
    put(w, keylet::mpt_issuance_key(id).0, e)
}

/// What `holder` has of the token: flags 1 locked, 2 authorized.
pub fn holding(w: World, id: &[u8; 24], holder: &Key, amount: u64, flags: u32) -> World {
    let e = json!({"LedgerEntryType": "MPToken", "Flags": flags, "Account": holder.addr(), "MPTokenIssuanceID": h(id),
                   "MPTAmount": amount.to_string(), "OwnerNode": "0"});
    put(w, keylet::mptoken_key(&keylet::mpt_issuance_key(id), &holder.id()).0, e)
}

/// The 49 types' templates and flags (`tests/vectors/alphanet_templates_c755b98.json`).
pub fn templates() -> Vec<Value> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/alphanet_templates_c755b98.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    v["types"].as_array().unwrap().clone()
}

/// A value the field can hold: nothing a type's own rules would like, only what its serialized type is.
pub fn sample(field: &Value) -> Value {
    let issuer = addr(&[0x77; 20]);
    match field["type"].as_u64().unwrap() {
        1 | 2 | 10 | 16 => json!(1),
        3 => json!("1"),
        5 => json!(h(&[0xAB; 32])),
        6 => json!({"currency": "USD", "issuer": issuer, "value": "1"}),
        7 => json!("ABCD"),
        8 => json!(addr(&[0x78; 20])),
        9 => json!("1"),
        15 => json!([]),
        21 => json!(h(&[0xAC; 24])),
        24 => json!({"currency": if field["field"] == "Asset2" { "EUR" } else { "USD" }, "issuer": issuer}),
        26 => json!("USD"),
        t => panic!("{field}: no sample of type {t}"),
    }
}

/// A transaction of the type with every field it requires, and no other.
pub fn with_required(t: &Value, k: &Key) -> Value {
    let mut tx = super::typed(t["name"].as_str().unwrap(), k, 5_000_000, json!({}));
    for f in t["fields"].as_array().unwrap().iter().filter(|f| f["style"] == "Required") {
        tx[f["field"].as_str().unwrap()] = sample(f);
    }
    tx
}

/// The same by its name, the Firewall's four types too.
pub fn complete(kind: &str, k: &Key, fee: u64) -> Value {
    let walls = match kind {
        "FirewallDelete" | "WithdrawPreauth" => json!({"FirewallID": h(&[0xAB; 32])}),
        "FirewallLimitSet" => json!({"Asset": {"currency": "XRP"}}),
        _ => json!({}),
    };
    let own = templates().iter().find(|t| t["name"] == kind).map(|t| with_required(t, k));
    let mut tx = own.unwrap_or_else(|| super::typed(kind, k, fee, walls));
    tx["Fee"] = json!(fee.to_string());
    tx
}
