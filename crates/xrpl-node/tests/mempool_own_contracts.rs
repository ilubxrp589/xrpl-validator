//! Feature `pq`, AlphaNet's profile: the rules of the six types of SmartContract (103 to 108) as AlphaNet's build `c755b98` has
//! them, and what they predict. `docs/post-quantum/alphanet-own-rules-2026-12-23.md`.
//!
//! A function's parameters are of two serialized types the SDK's codec does not know (`Data`, `DataType`), so these tests write
//! those arrays' bytes themselves.
//!   cargo test -p xrpl-node --features pq --test mempool_own_contracts -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::own::*;
use authority_world::*;
use serde_json::{json, Value};
use xrpl_core::crypto::signing::sha512_half;

const NO: &str = "tecNO_PERMISSION";
const BAD: &str = "temMALFORMED";
const CODE: &str = "0061736D01000000";

/// A field's header: its type and its code.
fn head(t: u8, f: u8) -> Vec<u8> {
    match (t < 16, f < 16) {
        (true, true) => vec![t << 4 | f],
        (true, false) => vec![t << 4, f],
        (false, true) => vec![f, t],
        (false, false) => vec![0, t, f],
    }
}

/// An array of objects, each its fields' bytes.
fn array(f: u8, item: u8, items: &[Vec<u8>]) -> Vec<u8> {
    let mut b = head(15, f);
    for i in items {
        b.extend(head(14, item));
        b.extend_from_slice(i);
        b.push(0xE1);
    }
    b.push(0xF1);
    b
}

fn flag(n: u32) -> Vec<u8> {
    [head(2, 86), n.to_be_bytes().to_vec()].concat()
}

/// `ParameterType`: the serialized type a parameter is of. `ParameterValue`: that type, and a value of it.
fn kind(t: u16) -> Vec<u8> {
    [head(28, 1), t.to_be_bytes().to_vec()].concat()
}
fn data(t: u16, v: &[u8]) -> Vec<u8> {
    [head(27, 1), t.to_be_bytes().to_vec(), v.to_vec()].concat()
}

fn xrp(n: u64) -> Vec<u8> {
    (n | 1 << 62).to_be_bytes().to_vec()
}

/// A function by its name, with its parameters.
fn function(name: &str, parameters: &[Vec<u8>]) -> Vec<u8> {
    let mut b = [head(7, 52), vec![name.len() as u8], name.as_bytes().to_vec()].concat();
    if !parameters.is_empty() {
        b.extend(array(35, 43, parameters));
    }
    b
}

/// `tx` with these arrays, which stand last, signed by `k`.
fn signed(mut tx: Value, k: &Key, arrays: &[Vec<u8>]) -> Vec<u8> {
    let tail = arrays.concat();
    tx["SigningPubKey"] = json!(h(k.pk()));
    let data = [DEFS.encode_for_signing(&tx).expect("encodes for signing"), tail.clone()].concat();
    tx["TxnSignature"] = json!(h(&k.sign(&data)));
    [DEFS.encode(&tx).expect("encodes"), tail].concat()
}

fn functions(list: &[Vec<u8>]) -> Vec<u8> {
    array(32, 40, list)
}

/// A ledger whose validators voted for contracts: gas at 10 millionths of a drop, 1,000,000 of it at most, 100,000 bytes of code.
fn voted(mut w: World, gas_limit: u32, bytes: u32) -> World {
    let fees = json!({"LedgerEntryType": "FeeSettings", "BaseFeeDrops": "10", "ReserveBaseDrops": "1000000", "ReserveIncrementDrops": "200000",
                      "Flags": 0, "GasPrice": 10, "GasLimit": gas_limit, "BytecodeSizeLimit": bytes});
    w.entries.insert(xrpl_ledger::ledger::keylet::fee_settings_key().0, DEFS.encode(&fees).unwrap());
    w
}

const POOL: [u8; 20] = [0x51; 20];
const ID: [u8; 32] = [0x0C; 32];

fn source(w: World, hash: [u8; 32], arrays: &[Vec<u8>]) -> World {
    let mut w = w;
    let e = json!({"LedgerEntryType": "ContractSource", "Flags": 0, "ContractHash": h(&hash), "ContractCode": CODE, "ReferenceCount": "1"});
    w.entries.insert(index(b'Z', &[&hash]), [DEFS.encode(&e).unwrap(), arrays.concat()].concat());
    w
}

fn contract(w: World, owner: &Key, flags: u32, hash: [u8; 32]) -> World {
    let w = w.root(&POOL, 0, json!({"ContractID": h(&ID)}));
    put(w, ID, json!({"LedgerEntryType": "Contract", "Flags": flags, "Sequence": 3, "Owner": owner.addr(), "ContractAccount": addr(&POOL),
        "ContractHash": h(&hash), "OwnerNode": "0"}))
}

/// ContractCreate: its code or the hash of code that is there, its functions and their parameters.
#[test]
fn a_contract_made() {
    let _g = serial();
    start(&["SmartContract"]);
    let a = secp(1);
    let w = voted(World::new().root(&a.id(), 0, json!({})), 1_000_000, 100_000);
    let code = |f: Value| {
        let mut t = typed("ContractCreate", &a, 1_000_000, json!({"ContractCode": CODE}));
        for (k, v) in f.as_object().unwrap() {
            t[k] = v.clone();
        }
        t
    };
    let one = [head(2, 86), 0u32.to_be_bytes().to_vec(), kind(6)].concat();
    let plain = functions(&[function("go", &[])]);
    let make = |f: Value, arrays: &[Vec<u8>]| signed(code(f), &a, arrays);
    let mut t = Rows::default();
    // Whether the code runs is not looked at.
    t.says("N1 one function", &make(json!({}), &[plain.clone()]), &w, "unknown");
    t.says("N2 with a parameter", &make(json!({}), &[functions(&[function("go", &[one.clone()])])]), &w, "unknown");
    t.bad("N3 no functions", &make(json!({}), &[]), &w, "temARRAY_EMPTY");
    t.bad("N4 one twice", &make(json!({}), &[functions(&[function("go", &[]), function("go", &[])])]), &w, "temREDUNDANT");
    let many = |n: usize| functions(&(0..n).map(|i| function(&format!("f{i}"), &[])).collect::<Vec<_>>());
    t.says("N5 32 functions", &make(json!({}), &[many(32)]), &w, "unknown");
    t.bad("N6 33", &make(json!({}), &[many(33)]), &w, "temARRAY_TOO_LARGE");
    t.says("N7 8 parameters", &make(json!({}), &[functions(&[function("go", &vec![one.clone(); 8])])]), &w, "unknown");
    t.bad("N8 9", &make(json!({}), &[functions(&[function("go", &vec![one.clone(); 9])])]), &w, "temARRAY_TOO_LARGE");
    t.bad("N9 one without a flag", &make(json!({}), &[functions(&[function("go", &[kind(6)])])]), &w, BAD);
    t.bad("N10 one without a type", &make(json!({}), &[functions(&[function("go", &[flag(0)])])]), &w, BAD);
    t.bad("N11 a flag there is not", &make(json!({}), &[functions(&[function("go", &[[flag(1), kind(6)].concat()])])]), &w, "temINVALID_FLAG");
    t.bad("N12 two that make it lasting", &make(json!({"Flags": 0x0003_0000}), &[plain.clone()]), &w, "temINVALID_FLAG");
    let bare = |f: Value| signed(typed("ContractCreate", &a, 1_000_000, f), &a, &[]);
    t.bad("N13 neither code nor hash", &bare(json!({})), &w, BAD);
    t.bad("N14 both", &make(json!({"ContractHash": h(&[1; 32])}), &[plain.clone()]), &w, BAD);
    t.bad("N15 a hash of nothing there", &bare(json!({"ContractHash": h(&[1; 32])})), &w, BAD);
    let held = source(w.clone(), [1; 32], &[plain.clone()]);
    t.says("N16 of code that is", &bare(json!({"ContractHash": h(&[1; 32])})), &held, "tesSUCCESS");
    // What its maker gives it: as many values as the code asks for.
    let ask = array(33, 41, &[[flag(0), kind(2)].concat()]);
    let give = |v: Vec<u8>| array(34, 42, &[v]);
    let asked = source(w.clone(), [1; 32], &[plain.clone(), ask.clone()]);
    let install = |arrays: &[Vec<u8>]| signed(typed("ContractCreate", &a, 1_000_000, json!({"ContractHash": h(&[1; 32])})), &a, arrays);
    let seven = give([flag(0), data(2, &7u32.to_be_bytes())].concat());
    t.says("N17 with the value it asks for", &install(&[seven.clone()]), &asked, "tesSUCCESS");
    t.bad("N18 a value nobody asks for", &install(&[seven.clone()]), &held, BAD);
    t.bad("N19 a payment of nothing", &make(json!({}), &[plain.clone(), ask.clone(), give([flag(0x0001_0000), data(6, &xrp(0))].concat())]), &w, "temBAD_AMOUNT");
    t.bad("N20 a payment that is a number", &make(json!({}), &[plain.clone(), ask, give([flag(0x0001_0000), data(2, &7u32.to_be_bytes())].concat())]), &w, BAD);
    let two = array(34, 42, &[[flag(0), data(2, &7u32.to_be_bytes())].concat(), [flag(0), data(2, &8u32.to_be_bytes())].concat()]);
    let one_asked = array(33, 41, &[[flag(0), kind(2)].concat()]);
    t.bad("N21 two values for one", &make(json!({}), &[plain.clone(), one_asked, two]), &w, BAD);
    let off = |g: u32, b: u32| voted(w.clone(), g, b);
    t.bad("N22 while no gas is voted", &make(json!({}), &[plain.clone()]), &off(0, 100_000), "tefTEMP_DISABLED");
    t.bad("N23 more code than is voted", &make(json!({}), &[plain.clone()]), &off(1_000_000, 7), "tefEXCEEDS_LIMIT");
    t.bad("N24 no code in it", &signed(typed("ContractCreate", &a, 1_000_000, json!({"ContractCode": ""})), &a, &[plain.clone()]), &w, BAD);
    t.bad("N25 inside, a type there is not", &make(json!({}), &[plain, array(33, 41, &[[flag(0), kind(2)].concat()]), give(data(99, &[1]))]), &w, "decode failed");
    t.finish();
}

/// ContractModify and ContractDelete, and the two that are off.
#[test]
fn a_contract_changed_and_removed() {
    let _g = serial();
    start(&["SmartContract"]);
    let (a, b) = (secp(11), secp(12));
    let w = voted(World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})), 1_000_000, 100_000);
    let old = [2; 32];
    let new = [1; 32];
    let go = functions(&[function("go", &[])]);
    let there = |flags: u32| source(source(contract(w.clone(), &a, flags, old), old, &[go.clone()]), new, &[functions(&[function("stay", &[])])]);
    let change = |k: &Key, f: Value| {
        let mut t = typed("ContractModify", k, 1_000_000, json!({"ContractAccount": addr(&POOL)}));
        for (n, v) in f.as_object().unwrap() {
            t[n] = v.clone();
        }
        signed(t, k, &[])
    };
    let to = json!({"ContractHash": h(&new)});
    let mut t = Rows::default();
    t.says("M1 other code", &change(&a, to.clone()), &there(0), "tesSUCCESS");
    t.says("M2 by another", &change(&b, to.clone()), &there(0), NO);
    t.says("M3 one that never changes", &change(&a, to.clone()), &there(0x0001_0000), NO);
    t.says("M4 whose code never does", &change(&a, to.clone()), &there(0x0002_0000), NO);
    t.says("M5 whose functions never do", &change(&a, to), &there(0x0004_0000), NO);
    t.bad("M6 to code there is not", &change(&a, json!({"ContractHash": h(&[9; 32])})), &there(0), BAD);
    t.says("M7 another owner", &change(&a, json!({"Owner": b.addr()})), &there(0x0002_0000), "tesSUCCESS");
    t.says("M8 one there is not", &change(&a, json!({"Owner": addr(&[9; 20])})), &there(0), "tecNO_TARGET");
    t.bad("M9 itself", &change(&a, json!({"Owner": a.addr()})), &there(0), BAD);
    t.bad("M10 the contract", &change(&a, json!({"Owner": addr(&POOL)})), &there(0), BAD);
    t.says("M11 an account that is no contract", &change(&a, json!({"ContractAccount": b.addr()})), &there(0), "tecNO_TARGET");

    // It costs what its code does and no owner reserve: here, the base fee.
    let cheap = |fee: u64| signed(typed("ContractModify", &a, fee, json!({"ContractAccount": addr(&POOL), "ContractHash": h(&new)})), &a, &[]);
    t.says("M12 for the base fee", &cheap(10), &there(0), "tesSUCCESS");
    t.row("M13 for a drop less", &cheap(9), &there(0), ("Held telINSUF_FEE_P", "none"));

    let gone = |k: &Key, c: &[u8; 20]| single(typed("ContractDelete", k, 100, json!({"ContractAccount": addr(c)})), k);
    t.says("D1 removed", &gone(&a, &POOL), &there(0), "unknown");
    t.says("D2 by another", &gone(&b, &POOL), &there(0), NO);
    t.says("D3 one that stays", &gone(&a, &POOL), &there(0x0008_0000), NO);
    t.says("D4 an account that is no contract", &gone(&a, &b.id()), &there(0), NO);
    t.row("D5 an account there is not", &gone(&a, &[9; 20]), &there(0), ("Held terNO_ACCOUNT", "none"));

    t.bad("X1 ContractClawback", &single(typed("ContractClawback", &a, 100, json!({"Amount": "5"})), &a), &there(0), "temDISABLED");
    t.bad("X2 ContractUserDelete", &single(typed("ContractUserDelete", &a, 100, json!({"ContractAccount": addr(&POOL), "Gas": 5})), &a), &there(0), "temDISABLED");
    t.finish();
}

/// ContractCall: its gas, its function, and what it pays.
#[test]
fn a_contract_called() {
    let _g = serial();
    start(&["SmartContract"]);
    let (a, b) = (secp(21), secp(22));
    let w = voted(World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})), 1_000_000, 100_000);
    let hash = [2; 32];
    let pays = [flag(0x0001_0000), kind(6)].concat();
    let there = source(contract(w.clone(), &b, 0, hash), hash, &[functions(&[function("go", &[]), function("pay", &[pays])])]);
    let call = |name: &str, gas: u32, fee: u64, f: Value, arrays: &[Vec<u8>]| {
        let mut t = typed("ContractCall", &a, fee, json!({"ContractAccount": addr(&POOL), "FunctionName": h(name.as_bytes()), "Gas": gas}));
        for (n, v) in f.as_object().unwrap() {
            t[n] = v.clone();
        }
        signed(t, &a, arrays)
    };
    let none = json!({});
    let mut t = Rows::default();
    // 100,000 gas at ten millionths of a drop: a drop more than the base fee's ten.
    t.says("C1 called", &call("go", 100_000, 11, none.clone(), &[]), &there, "unknown");
    t.row("C2 for a drop less", &call("go", 100_000, 10, none.clone(), &[]), &there, ("Held telINSUF_FEE_P", "none"));
    t.row("C3 a little more gas costs a drop more", &call("go", 100_001, 11, none.clone(), &[]), &there, ("Held telINSUF_FEE_P", "none"));
    t.bad("C4 no gas", &call("go", 0, 100, none.clone(), &[]), &there, "temBAD_LIMIT");
    t.bad("C5 more than there ever is", &call("go", 2_000_001, 100, none.clone(), &[]), &there, "temBAD_LIMIT");
    t.bad("C6 more than is voted", &call("go", 1_000_001, 100, none.clone(), &[]), &there, "tefEXCEEDS_LIMIT");
    t.bad("C7 while none is voted", &call("go", 5, 100, none.clone(), &[]), &voted(there.clone(), 0, 100_000), "tefTEMP_DISABLED");
    t.says("C8 a function it does not have", &call("no", 5, 100, none.clone(), &[]), &there, "tecNO_ENTRY");
    t.says("C9 an account that is no contract", &call("go", 5, 100, json!({"ContractAccount": b.addr()}), &[]), &there, "tecNO_TARGET");
    let with = |f: u32, v: Vec<u8>| vec![array(35, 43, &[[flag(f), v].concat()])];
    let send = |n: u64| with(0x0001_0000, data(6, &xrp(n)));
    t.says("C10 5 drops paid with it", &call("pay", 5, 100, none.clone(), &send(5)), &there, "unknown");
    t.bad("C11 none", &call("pay", 5, 100, none.clone(), &send(0)), &there, "temBAD_AMOUNT");
    t.bad("C12 a flag there is not", &call("pay", 5, 100, none.clone(), &with(1, data(6, &xrp(5)))), &there, "temINVALID_FLAG");
    t.bad("C13 a right to a token: not yet", &call("pay", 5, 100, none.clone(), &with(0x0004_0000, data(6, &xrp(5)))), &there, "temDISABLED");
    t.says("C14 not the parameter it has", &call("pay", 5, 100, none.clone(), &with(0, data(6, &xrp(5)))), &there, "tecINVALID_PARAMETERS");
    // 999,000,000 drops are above its reserve, and the fee is 100.
    t.says("C15 all it has", &call("pay", 5, 100, none.clone(), &send(998_999_900)), &there, "unknown");
    t.says("C16 a drop more", &call("pay", 5, 100, none, &send(998_999_901)), &there, "tecUNFUNDED");
    // A ledger whose fees say nothing of gas: a drop for each, at most 1,000,000, and 100,000 bytes of code. Only a zero is a no.
    let silent = World { entries: there.entries.clone() };
    let fees = World::new().entries;
    let silent = fees.into_iter().fold(silent, |mut w, (k, v)| {
        w.entries.insert(k, v);
        w
    });
    t.says("C17 100 gas at the default price", &call("go", 100, 110, json!({}), &[]), &silent, "unknown");
    t.row("C18 for a drop less", &call("go", 100, 109, json!({}), &[]), &silent, ("Held telINSUF_FEE_P", "none"));
    t.bad("C19 above the default limit", &call("go", 1_000_001, 1_000_011, json!({}), &[]), &silent, "tefEXCEEDS_LIMIT");
    // A flag's words in a hash: the code of a function is the hash of its bytes.
    assert_eq!(index(b'Z', &[&hash]), sha512_half(&[&[0, b'Z'][..], &hash].concat()));
    t.finish();
}
