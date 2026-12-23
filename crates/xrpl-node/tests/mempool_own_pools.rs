//! Feature `pq`, AlphaNet's profile: the rules of the four types of AMMCurves (227 to 230) as AlphaNet's build `c755b98` has
//! them, and what they predict. `docs/post-quantum/alphanet-own-rules-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_own_pools -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::own::*;
use authority_world::*;
use serde_json::{json, Value};
use xrpl_ledger::ledger::keylet;

const RANGED: u8 = 1;
const BINNED: u8 = 3;

/// The pool of XRP and `g`'s dollars with this curve; `POOL` is its account.
const POOL: [u8; 20] = [0x50; 20];

fn pool_key(g: &Key, curve: u8) -> [u8; 32] {
    let (zero, usd, id) = ([0u8; 40], currency("USD"), g.id());
    let parts: [&[u8]; 4] = [&zero, &id, &usd, &[curve]];
    index(b'A', if curve == 0 { &parts[..3] } else { &parts })
}

fn pool(w: World, g: &Key, curve: u8, extra: Value) -> World {
    let mut e = json!({"LedgerEntryType": "AMM", "Flags": 0, "Account": addr(&POOL), "Asset": {"currency": "XRP"}, "Asset2": issue("USD", g),
                       "OwnerNode": "0"});
    if curve != 0 {
        e["CurveType"] = json!(curve);
    }
    for (k, v) in extra.as_object().unwrap() {
        e[k] = v.clone();
    }
    put(w, pool_key(g, curve), e)
}

fn bin_key(g: &Key, id: i64) -> [u8; 32] {
    let mut k = index(b'0', &[&pool_key(g, BINNED)]);
    k[24..].copy_from_slice(&u64::try_from(id + 221_818 + 1).unwrap().to_be_bytes());
    k
}

fn bin(w: World, g: &Key, id: i64, shares: &str, usd: &str) -> World {
    let token = token_id(u32::try_from(id + 221_819).unwrap(), g);
    let w = issuance(w, &token, 0x20, json!({"OutstandingAmount": shares}));
    put(w, bin_key(g, id), json!({"LedgerEntryType": "AMMBin", "Flags": 0, "AMMID": h(&pool_key(g, BINNED)), "BinID": id, "Reserve0": "0",
        "Reserve1": iou("USD", g, usd), "OutstandingAmount": shares, "MPTokenIssuanceID": h(&token), "OwnerNode": "0"}))
}

fn position(w: World, id: [u8; 32], owner: &Key, pool: [u8; 32]) -> World {
    put(w, id, json!({"LedgerEntryType": "AMMPosition", "Flags": 0, "Account": owner.addr(), "AMMID": h(&pool), "TickLower": -10,
        "TickUpper": 10, "PositionLiquidity": "5", "OwnerNode": "0"}))
}

fn begin(a: &Key, b: &Key, g: &Key) -> World {
    start(&["AMMCurves"]);
    World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})).root(&g.id(), DEFAULT_RIPPLE, json!({}))
}

/// AMMCollectFees: of a position in a pool of ranges, or of a bin.
#[test]
fn a_pools_fees() {
    let _g = serial();
    let (a, b, g) = (secp(1), secp(2), secp(3));
    let w = begin(&a, &b, &g);
    let make = |f: Value| {
        let mut t = typed("AMMCollectFees", &a, 100, json!({"Asset": {"currency": "XRP"}, "Asset2": issue("USD", &g)}));
        for (k, v) in f.as_object().unwrap() {
            t[k] = v.clone();
        }
        single(t, &a)
    };
    let (mine, his, none) = ([1; 32], [2; 32], [3; 32]);
    let of = |id: [u8; 32]| make(json!({"PositionID": h(&id), "CurveType": RANGED}));
    let from = |id: i64| make(json!({"BinID": id, "CurveType": BINNED}));
    let ranged = |w: World| position(position(pool(w, &g, RANGED, json!({})), mine, &a, pool_key(&g, RANGED)), his, &b, pool_key(&g, RANGED));
    let held = ("Held terNO_AMM", "none");
    let mut t = Rows::default();
    t.bad("F1 neither", &make(json!({"CurveType": RANGED})), &w, "temMALFORMED");
    t.bad("F2 both", &make(json!({"PositionID": h(&mine), "BinID": 1})), &w, "temMALFORMED");
    t.row("F3 no such pool", &of(mine), &w, held);
    t.row("F4 one of another curve", &from(5), &ranged(w.clone()), held);
    t.says("F5 an ordinary pool", &make(json!({"PositionID": h(&mine)})), &pool(w.clone(), &g, 0, json!({})), "tecAMM_FAILED");
    t.bad("F6 a bin of a pool of ranges", &make(json!({"BinID": 5, "CurveType": RANGED})), &ranged(w.clone()), "temMALFORMED");
    t.bad("F7 a position in a pool of bins", &make(json!({"PositionID": h(&mine), "CurveType": BINNED})), &pool(w.clone(), &g, BINNED, json!({})), "temMALFORMED");
    t.says("F8 its own position", &of(mine), &ranged(w.clone()), "unknown");
    t.says("F9 another's", &of(his), &ranged(w.clone()), "tecNO_PERMISSION");
    t.says("F10 no such position", &of(none), &ranged(w.clone()), "tecNO_ENTRY");
    let strict = ranged(w.clone()).root(&g.id(), REQUIRE_AUTH, json!({}));
    t.says("F11 not authorized for the dollars", &of(mine), &line(strict, &a, &g, "USD", "0", 0), "tecNO_AUTH");
    let all = ranged(w.clone()).root(&g.id(), GLOBAL_FREEZE, json!({}));
    t.says("F12 the dollars frozen", &of(mine), &all, "tecFROZEN");
    let bins = |shares: Option<u64>| {
        let w = bin(pool(w.clone(), &g, BINNED, json!({})), &g, 5, "10", "3");
        shares.map_or(w.clone(), |n| holding(w, &token_id(221_824, &g), &a, n, 0))
    };
    t.says("F13 a bin there is not", &from(6), &bins(Some(1)), "tecNO_ENTRY");
    t.says("F14 a bin one has no part of", &from(5), &bins(None), "tecNO_ENTRY");
    t.says("F15 no shares are left", &from(5), &bins(Some(0)), "tecAMM_FAILED");
    t.says("F16 the first time: only noted", &from(5), &bins(Some(1)), "tesSUCCESS");
    let mut again = bins(Some(1));
    let id = 5i32.to_be_bytes();
    again = put(again, index(b'1', &[&pool_key(&g, BINNED), &a.id(), &id]), json!({"LedgerEntryType": "AMMBinHolding", "Flags": 0, "OwnerNode": "0"}));
    t.says("F17 again", &from(5), &again, "unknown");
    t.finish();
}

/// AMMPositionTransfer: to an account that agreed to take it.
#[test]
fn a_position_given_away() {
    let _g = serial();
    let (a, b, g) = (secp(11), secp(12), secp(13));
    let w = begin(&a, &b, &g);
    let id = [1; 32];
    let make = |k: &Key, to: &[u8; 20]| single(typed("AMMPositionTransfer", k, 100, json!({"PositionID": h(&id), "Destination": addr(to)})), k);
    let there = |w: World| position(pool(w, &g, RANGED, json!({})), id, &a, pool_key(&g, RANGED));
    let agreed = |w: World| {
        put(w, keylet::deposit_preauth_key(&b.id(), &a.id()).0,
            json!({"LedgerEntryType": "DepositPreauth", "Flags": 0, "Account": b.addr(), "Authorize": a.addr(), "OwnerNode": "0"}))
    };
    let (go, ready) = (make(&a, &b.id()), agreed(there(w.clone())));
    let mut t = Rows::default();
    t.says("G1 given", &go, &ready, "tesSUCCESS");
    t.bad("G2 to itself", &make(&a, &a.id()), &ready, "temREDUNDANT");
    t.says("G3 no such position", &go, &agreed(w.clone()), "tecNO_ENTRY");
    t.says("G4 another's", &make(&b, &a.id()), &ready, "tecNO_PERMISSION");
    t.says("G5 to an account there is not", &make(&a, &[9; 20]), &ready, "tecNO_DST");
    t.says("G6 to one that did not agree", &go, &there(w.clone()), "tecNO_PERMISSION");
    let frozen = |k: &Key, low: u32| line(ready.clone(), k, &g, "USD", "1", issuers(k, &g, low));
    t.says("G7 the giver's dollars are frozen", &go, &frozen(&a, LOW_FREEZE), "tecFROZEN");
    t.says("G8 the taker's are", &go, &frozen(&b, LOW_FREEZE), "tesSUCCESS");
    t.says("G9 the taker's are deep-frozen", &go, &frozen(&b, 0x0200_0000), "tecFROZEN");
    let strict = line(ready.clone().root(&g.id(), REQUIRE_AUTH, json!({})), &b, &g, "USD", "0", 0);
    t.says("G10 the taker is not authorized", &go, &strict, "tecNO_AUTH");
    let poor = |drops: u64| ready.clone().root(&b.id(), 0, json!({"Balance": drops.to_string(), "OwnerCount": 1}));
    t.says("G11 the taker's reserve", &go, &poor(1_400_000), "tesSUCCESS");
    t.says("G12 a drop less", &go, &poor(1_399_999), "tecINSUFFICIENT_RESERVE");
    t.finish();
}

/// AMMBinCreate and AMMBinDestroy.
#[test]
fn a_bin_made_and_removed() {
    let _g = serial();
    let (a, b, g) = (secp(21), secp(22), secp(23));
    let w = begin(&a, &b, &g);
    let tx = |kind: &str, id: i64, fee: u64| {
        single(typed(kind, &a, fee, json!({"Asset": {"currency": "XRP"}, "Asset2": issue("USD", &g), "BinID": id})), &a)
    };
    let new = |id| tx("AMMBinCreate", id, 200_000);
    let gone = |id| tx("AMMBinDestroy", id, 100);
    let empty = pool(w.clone(), &g, BINNED, json!({}));
    let held = ("Held terNO_AMM", "none");
    let mut t = Rows::default();
    t.says("H1 a bin", &new(5), &empty, "tesSUCCESS");
    t.says("H2 the last one", &new(221_818), &empty, "tesSUCCESS");
    t.bad("H3 one after it", &new(221_819), &empty, "temMALFORMED");
    t.says("H4 the first one", &new(-221_818), &empty, "tesSUCCESS");
    t.bad("H5 one before it", &new(-221_819), &empty, "temMALFORMED");
    t.row("H6 no such pool", &new(5), &w, held);
    t.row("H7 only one of ranges", &new(5), &pool(w.clone(), &g, RANGED, json!({})), held);
    t.says("H8 there is one", &new(5), &bin(empty.clone(), &g, 5, "0", "0"), "tecAMM_FAILED");
    t.row("H9 for less than an owner reserve", &tx("AMMBinCreate", 5, 199_999), &empty, ("Held telINSUF_FEE_P", "none"));

    // The pool's directory names its two bins; the active one is 5.
    let two = |shares: &str| {
        let w = pool(w.clone(), &g, BINNED, json!({"ActiveBinID": 5}));
        let w = bin(bin(w, &g, 5, "0", "0"), &g, 7, shares, "0");
        let root = keylet::owner_dir_key(&POOL).0;
        let page = |keys: Vec<String>, next: &str| {
            json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": addr(&POOL), "RootIndex": h(&root), "Indexes": keys, "IndexNext": next})
        };
        // On its second page.
        let w = put(w, root, page(vec![h(&bin_key(&g, 5))], "1"));
        put(w, keylet::dir_page_key(&keylet::owner_dir_key(&POOL), 1).0, page(vec![h(&bin_key(&g, 7))], "0"))
    };
    t.says("K1 the active bin, all empty", &gone(5), &two("0"), "tesSUCCESS");
    t.says("K2 the active bin, another has shares", &gone(5), &two("1"), "tecAMM_FAILED");
    t.says("K3 the other", &gone(7), &two("0"), "tesSUCCESS");
    t.says("K4 the other, with shares", &gone(7), &two("1"), "tecAMM_FAILED");
    t.says("K5 no such bin", &gone(6), &two("0"), "tecNO_ENTRY");
    t.row("K6 no such pool", &gone(5), &w, held);
    t.bad("K7 out of range", &gone(221_819), &empty, "temMALFORMED");
    t.says("K8 some dollars are left", &gone(7), &bin(two("0"), &g, 7, "0", "1"), "tecAMM_FAILED");
    let token = token_id(221_826, &g);
    t.says("K9 its token is out", &gone(7), &issuance(two("0"), &token, 0x20, json!({"OutstandingAmount": "1"})), "tecAMM_FAILED");
    t.finish();
}
