//! Feature `pq`, AlphaNet's profile: the rules of the five types of CouponPayments (218 to 222) and of LoanTransfer (243) as
//! AlphaNet's build `c755b98` has them, and what they predict. `docs/post-quantum/alphanet-own-rules-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_own_bonds -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::own::*;
use authority_world::*;
use serde_json::{json, Value};
use xrpl_node::mempool::set_parent_close_time;

const LOCKING: u32 = 0x4000_0000;

fn with(mut e: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().unwrap() {
        e[k] = v.clone();
    }
    e
}

fn schedule(w: World, id: &[u8; 24], owner: &Key, payer: &str, extra: Value) -> World {
    let e = json!({"LedgerEntryType": "CouponSchedule", "Flags": 0, "Owner": owner.addr(), "Account": payer, "MPTokenIssuanceID": h(id),
        "CouponAsset": {"currency": "XRP"}, "AccruedPerUnit": "0", "PoolAmount": "0", "ClaimantCount": 0, "OwnerNode": "0",
        "PreviousTxnID": h(&[8; 32]), "PreviousTxnLgrSeq": 3});
    put(w, index(b'j', &[id]), with(e, extra))
}

/// CouponScheduleCreate, CouponScheduleSet and CouponScheduleDelete.
#[test]
fn a_bonds_coupons_declared() {
    let _g = serial();
    start(&["CouponPayments"]);
    let (a, b, g) = (secp(1), secp(2), secp(3));
    let w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})).root(&g.id(), LOCKING, json!({}));
    let (id, other) = (token_id(4, &a), token_id(5, &g));
    let bond = issuance(w.clone(), &id, 0x20, json!({}));
    let make = |k: &Key, f: Value| {
        single(typed("CouponScheduleCreate", k, 100, with(json!({"MPTokenIssuanceID": h(&id), "CouponAsset": {"currency": "XRP"}}), f)), k)
    };
    let new = |f: Value| make(&a, f);
    let grid = |f: Value| new(with(json!({"CouponAmount": "5", "CouponInterval": 100, "FirstCouponTime": NOW + 100}), f));
    let mut t = Rows::default();
    t.says("K1 paid as it comes", &new(json!({})), &bond, "tesSUCCESS");
    t.says("K2 on dates", &grid(json!({})), &bond, "tesSUCCESS");
    t.bad("K3 no token", &new(json!({"MPTokenIssuanceID": h(&[0; 24])})), &bond, "temMALFORMED");
    t.bad("K4 paid in itself", &new(json!({"CouponAsset": {"mpt_issuance_id": h(&id)}})), &bond, "temMALFORMED");
    t.bad("K5 an amount without dates", &new(json!({"CouponAmount": "5"})), &bond, "temMALFORMED");
    t.bad("K6 an amount of nothing", &grid(json!({"CouponAmount": "0"})), &bond, "temBAD_AMOUNT");
    t.bad("K7 an interval of nothing", &grid(json!({"CouponInterval": 0})), &bond, "temMALFORMED");
    t.bad("K8 it ends with the first", &grid(json!({"Expiration": NOW + 100})), &bond, "temBAD_EXPIRATION");
    t.bad("K9 a notice of nothing", &new(json!({"CallNoticePeriod": 0})), &bond, "temMALFORMED");
    t.bad("K10 a first call without a notice", &new(json!({"EarliestCallTime": 5})), &bond, "temMALFORMED");
    t.bad("K11 a first call at its end", &new(json!({"EarliestCallTime": 5, "CallNoticePeriod": 1, "Expiration": 5})), &bond, "temBAD_EXPIRATION");
    t.says("K12 there is one", &new(json!({})), &schedule(bond.clone(), &id, &a, &a.addr(), json!({})), "tecDUPLICATE");
    t.says("K13 no such token", &new(json!({})), &w, "tecOBJECT_NOT_FOUND");
    t.says("K14 its balances may be hidden", &new(json!({})), &issuance(w.clone(), &id, 0xA0, json!({})), "tecNO_PERMISSION");
    t.says("K15 another's token", &make(&b, json!({})), &bond, "tecNO_PERMISSION");
    let usd = json!({"CouponAsset": issue("USD", &g)});
    t.says("K16 in dollars that may be locked", &new(usd.clone()), &bond, "tesSUCCESS");
    t.says("K17 that may not", &new(usd.clone()), &bond.clone().root(&g.id(), 0, json!({})), "tecNO_PERMISSION");
    t.says("K18 of an issuer there is not", &new(json!({"CouponAsset": {"currency": "USD", "issuer": addr(&[9; 20])}})), &bond, "tecNO_ISSUER");
    t.says("K19 in its own", &new(json!({"CouponAsset": issue("USD", &a)})), &bond, "tesSUCCESS");
    let mpt = json!({"CouponAsset": {"mpt_issuance_id": h(&other)}});
    t.says("K20 in a token there is not", &new(mpt.clone()), &bond, "tecOBJECT_NOT_FOUND");
    t.says("K21 in one that may be locked and moved", &new(mpt.clone()), &issuance(bond.clone(), &other, 0x28, json!({})), "tesSUCCESS");
    t.says("K22 only moved", &new(mpt), &issuance(bond.clone(), &other, 0x20, json!({})), "tecNO_PERMISSION");
    // A vault's shares: its own account issued them, its owner declares; paid in what the vault holds.
    let (vault, pool) = ([7; 32], [0x50; 20]);
    let share: [u8; 24] = [&1u32.to_be_bytes()[..], &pool].concat().try_into().unwrap();
    let v = issuance(w.clone().root(&pool, 0, json!({"VaultID": h(&vault)})), &share, 0x20, json!({}));
    let v = put(v, vault, json!({"LedgerEntryType": "Vault", "Flags": 0, "Owner": b.addr(), "Account": addr(&pool), "Asset": {"currency": "XRP"},
        "Sequence": 3, "AssetsAvailable": "100", "ShareMPTID": h(&share), "OwnerNode": "0"}));
    let shares = json!({"MPTokenIssuanceID": h(&share)});
    t.says("K23 a vault's owner", &make(&b, shares.clone()), &v, "tesSUCCESS");
    t.says("K24 anybody else", &make(&a, shares.clone()), &v, "tecNO_PERMISSION");
    t.says("K25 not in what the vault holds", &make(&b, with(shares, usd)), &v, "tecNO_PERMISSION");
    // The reserve is asked of the balance before the fee.
    let has = |drops: u64| bond.clone().root(&a.id(), 0, json!({"Balance": drops.to_string()}));
    t.says("K26 its reserve", &new(json!({})), &has(1_200_000), "tesSUCCESS");
    t.says("K27 a drop less", &new(json!({})), &has(1_199_999), "tecINSUFFICIENT_RESERVE");

    let there = |f: Value| schedule(bond.clone(), &id, &a, &a.addr(), f);
    let set = |k: &Key, end: u32| single(typed("CouponScheduleSet", k, 100, json!({"MPTokenIssuanceID": h(&id), "Expiration": end})), k);
    let call = json!({"CallNoticePeriod": 50});
    t.says("S1 called, with its notice", &set(&a, NOW + 50), &there(call.clone()), "tesSUCCESS");
    t.says("S2 a second less", &set(&a, NOW + 49), &there(call.clone()), "tecNO_PERMISSION");
    t.bad("S3 no end", &set(&a, 0), &there(call.clone()), "temMALFORMED");
    t.says("S4 not callable", &set(&a, NOW + 50), &there(json!({})), "tecNO_PERMISSION");
    t.says("S5 by another", &set(&b, NOW + 50), &there(call.clone()), "tecNO_PERMISSION");
    t.says("S6 there is none", &set(&a, NOW + 50), &bond, "tecNO_ENTRY");
    t.says("S7 before the first call", &set(&a, NOW + 50), &there(with(call.clone(), json!({"EarliestCallTime": NOW + 51}))), "tecNO_PERMISSION");
    t.says("S8 no sooner than it ends", &set(&a, NOW + 60), &there(with(call.clone(), json!({"Expiration": NOW + 60}))), "tecNO_PERMISSION");

    let gone = |k: &Key| single(typed("CouponScheduleDelete", k, 100, json!({"MPTokenIssuanceID": h(&id)})), k);
    let none_out = |f: Value| schedule(issuance(w.clone(), &id, 0x20, json!({"OutstandingAmount": "0"})), &id, &a, &a.addr(), f);
    t.says("D1 removed", &gone(&a), &none_out(json!({})), "tesSUCCESS");
    t.says("D2 the bond is out", &gone(&a), &there(json!({})), "tecHAS_OBLIGATIONS");
    t.says("D3 somebody has not claimed", &gone(&a), &none_out(json!({"ClaimantCount": 1})), "tecHAS_OBLIGATIONS");
    t.says("D4 by another", &gone(&b), &none_out(json!({})), "tecNO_PERMISSION");
    t.says("D5 there is none", &gone(&a), &bond, "tecNO_ENTRY");
    set_parent_close_time(None);
    t.says("S9 the time not known", &set(&a, NOW + 50), &there(call), "unknown");
    t.finish();
}

/// CouponPay and CouponClaim.
#[test]
fn a_coupon_paid_and_claimed() {
    let _g = serial();
    start(&["CouponPayments"]);
    let (a, b, g) = (secp(11), secp(12), secp(13));
    let w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})).root(&g.id(), LOCKING, json!({}));
    let id = token_id(4, &a);
    let bond = |out: &str| issuance(w.clone(), &id, 0x20, json!({"OutstandingAmount": out}));
    let there = |out: &str, f: Value| schedule(bond(out), &id, &a, &a.addr(), f);
    let pay = |k: &Key, v: Value| single(typed("CouponPay", k, 100, json!({"MPTokenIssuanceID": h(&id), "Amount": v})), k);
    let mut t = Rows::default();
    // 1,000 are out; 999,000,000 drops are above the payer's reserve.
    t.says("P1 5 drops each", &pay(&a, json!("5")), &there("1000", json!({})), "tesSUCCESS");
    t.says("P2 all it has", &pay(&a, json!("999000")), &there("1000", json!({})), "tesSUCCESS");
    t.says("P3 a drop each more", &pay(&a, json!("999001")), &there("1000", json!({})), "tecINSUFFICIENT_FUNDS");
    t.bad("P4 nothing", &pay(&a, json!("0")), &there("1000", json!({})), "temBAD_AMOUNT");
    t.says("P5 by another", &pay(&b, json!("5")), &there("1000", json!({})), "tecNO_PERMISSION");
    t.says("P6 in dollars", &pay(&a, iou("USD", &g, "1")), &there("1000", json!({})), "tecWRONG_ASSET");
    t.says("P7 it has ended", &pay(&a, json!("5")), &there("1000", json!({"Expiration": NOW})), "tecEXPIRED");
    t.says("P8 none are out", &pay(&a, json!("5")), &there("0", json!({})), "tecNO_PERMISSION");
    t.says("P9 there is no schedule", &pay(&a, json!("5")), &bond("1000"), "tecNO_ENTRY");
    let usd = |v: &str| json!({"CouponAsset": issue("USD", &g), "AccruedPerUnit": iou("USD", &g, v), "PoolAmount": iou("USD", &g, "0")});
    let rich = |f: Value, has: &str| line(there("1000", f), &a, &g, "USD", has, 0);
    t.says("P10 a cent each of 10 dollars", &pay(&a, iou("USD", &g, "0.01")), &rich(usd("0"), "10"), "tesSUCCESS");
    t.says("P11 of 9", &pay(&a, iou("USD", &g, "0.01")), &rich(usd("0"), "9"), "tecINSUFFICIENT_FUNDS");
    // Sixteen digits cannot show a cent more than 10^15 dollars.
    t.says("P12 lost beside what has gathered", &pay(&a, iou("USD", &g, "0.001")), &rich(usd("1e15"), "1000"), "tecPRECISION_LOSS");
    let own = json!({"CouponAsset": issue("USD", &a), "AccruedPerUnit": iou("USD", &a, "0"), "PoolAmount": iou("USD", &a, "0")});
    t.says("P13 its own dollars", &pay(&a, iou("USD", &a, "1")), &there("1000", own), "tecNO_PERMISSION");

    let claim = |k: &Key, f: Value| single(typed("CouponClaim", k, 100, with(json!({"MPTokenIssuanceID": h(&id)}), f)), k);
    let paid = |f: Value| holding(there("1000", with(json!({"AccruedPerUnit": "5", "PoolAmount": "5000"}), f)), &id, &b, 10, 0);
    t.says("C1 10 x 5 drops", &claim(&b, json!({})), &paid(json!({})), "tesSUCCESS");
    t.says("C2 7 of them", &claim(&b, json!({"Amount": "7"})), &paid(json!({})), "tesSUCCESS");
    t.bad("C3 nothing", &claim(&b, json!({"Amount": "0"})), &paid(json!({})), "temBAD_AMOUNT");
    t.says("C4 given up", &claim(&b, json!({"Flags": 0x0001_0000})), &paid(json!({})), "tesSUCCESS");
    t.bad("C5 7 given up", &claim(&b, json!({"Flags": 0x0001_0000, "Amount": "7"})), &paid(json!({})), "temMALFORMED");
    t.says("C6 by who has none", &claim(&a, json!({})), &paid(json!({})), "tecNO_ENTRY");
    t.says("C7 nothing was paid", &claim(&b, json!({})), &paid(json!({"AccruedPerUnit": "0"})), "tecNO_PERMISSION");
    t.says("C8 in dollars", &claim(&b, json!({"Amount": iou("USD", &g, "1")})), &paid(json!({})), "tecNO_PERMISSION");
    t.says("C9 there is no schedule", &claim(&b, json!({})), &holding(bond("1000"), &id, &b, 10, 0), "tecNO_ENTRY");
    let token = |f: Value| {
        let e = with(json!({"LedgerEntryType": "MPToken", "Flags": 0, "Account": b.addr(), "MPTokenIssuanceID": h(&id), "MPTAmount": "10", "OwnerNode": "0"}), f);
        let key = xrpl_ledger::ledger::keylet::mptoken_key(&xrpl_ledger::ledger::keylet::mpt_issuance_key(&id), &b.id()).0;
        put(paid(json!({})), key, e)
    };
    t.says("C10 claimed to the last", &claim(&b, json!({})), &token(json!({"CouponIndex": "5"})), "tecNO_PERMISSION");
    t.says("C11 noted before", &claim(&b, json!({})), &token(json!({"CouponIndex": "5", "CouponAccrued": "3"})), "tesSUCCESS");
    let dollars = with(usd("0.01"), json!({"PoolAmount": iou("USD", &g, "10")}));
    let held = |w: World| holding(w, &id, &b, 10, 0);
    t.says("C12 dollars, frozen", &claim(&b, json!({})), &line(held(there("1000", dollars.clone())), &b, &g, "USD", "1", issuers(&b, &g, LOW_FREEZE)), "tecFROZEN");
    t.says("C13 dollars", &claim(&b, json!({})), &line(held(there("1000", dollars)), &b, &g, "USD", "1", 0), "unknown");
    t.finish();
}

/// LoanTransfer: a loan sold by one broker to another, up to what the two vaults hold.
#[test]
fn a_loan_sold() {
    let _g = serial();
    start(&["StructuredCredit"]);
    let (a, b, x, g) = (secp(21), secp(22), secp(23), secp(24));
    let (loan, from, to) = ([1; 32], [2; 32], [3; 32]);
    let (v1, v2) = ([4; 32], [5; 32]);
    let pools = [[0x51u8; 20], [0x52; 20]];
    let vault = |n: usize, f: Value| {
        with(json!({"LedgerEntryType": "Vault", "Flags": 0, "Owner": a.addr(), "Account": addr(&pools[n]), "Asset": {"currency": "XRP"}, "Sequence": 3,
            "AssetsAvailable": "100", "ShareMPTID": h(&[6; 24]), "OwnerNode": "0", "LEVersion": 2}), f)
    };
    let broker = |v: &[u8; 32], owner: &Key, f: Value| {
        with(json!({"LedgerEntryType": "LoanBroker", "Flags": 0, "Owner": owner.addr(), "Account": addr(&[0x60; 20]), "VaultID": h(v), "Sequence": 3,
            "LoanSequence": 1, "OwnerNode": "0", "VaultNode": "0"}), f)
    };
    let lent = |f: Value| {
        with(json!({"LedgerEntryType": "Loan", "Flags": 0, "LoanBrokerID": h(&from), "LoanSequence": 1, "Borrower": x.addr(), "OwnerNode": "0",
            "LoanBrokerNode": "0", "StartDate": 1, "PaymentInterval": 100, "NextPaymentDueDate": NOW, "PaymentRemaining": 3}), f)
    };
    let w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})).root(&x.id(), 0, json!({})).root(&g.id(), 0, json!({}));
    let base = || {
        let w = put(put(w.clone(), v1, vault(0, json!({}))), v2, vault(1, json!({})));
        put(put(put(w, from, broker(&v1, &a, json!({}))), to, broker(&v2, &a, json!({}))), loan, lent(json!({})))
    };
    let make = |k: &Key, l: &[u8; 32], t: &[u8; 32]| single(typed("LoanTransfer", k, 100, json!({"LoanID": h(l), "LoanBrokerID": h(t)})), k);
    let go = make(&a, &loan, &to);
    let no = "tecNO_PERMISSION";
    let mut t = Rows::default();
    t.says("L1 from one of its own to the other", &go, &base(), "unknown");
    t.bad("L2 no loan named", &make(&a, &[0; 32], &to), &base(), "temINVALID");
    t.bad("L3 no broker named", &make(&a, &loan, &[0; 32]), &base(), "temINVALID");
    t.says("L4 no such loan", &make(&a, &[9; 32], &to), &base(), "tecNO_ENTRY");
    t.says("L5 no such broker", &make(&a, &loan, &[9; 32]), &base(), "tecNO_ENTRY");
    t.says("L6 to the broker that has it", &make(&a, &loan, &from), &base(), no);
    t.says("L7 to another broker of the same vault", &go, &put(base(), to, broker(&v1, &a, json!({}))), no);
    t.says("L8 by a stranger", &make(&b, &loan, &to), &base(), no);
    t.says("L9 to another's, who has not signed", &go, &put(base(), to, broker(&v2, &b, json!({}))), no);
    for (n, f) in [("L10 with collateral", json!({"CollateralAmount": "5"})), ("L11 in default", json!({"Flags": 0x0001_0000})),
                   ("L12 impaired", json!({"Flags": 0x0002_0000})), ("L13 paid off", json!({"PaymentRemaining": 0})),
                   ("L14 late", json!({"NextPaymentDueDate": NOW - 1})), ("L15 to the borrower", json!({"Borrower": a.addr()}))] {
        t.says(n, &go, &put(base(), loan, lent(f)), no);
    }
    t.says("L16 a vault of dollars", &go, &put(base(), v2, vault(1, json!({"Asset": issue("USD", &g)}))), "tecWRONG_ASSET");
    t.says("L17 a vault that counts otherwise", &go, &put(base(), v2, vault(1, json!({"LEVersion": 1}))), no);
    t.says("L18 another fee", &go, &put(base(), to, broker(&v2, &a, json!({"ManagementFeeRate": 5}))), no);
    let closed = |s: u32, r: u32| put(base(), v2, vault(1, json!({"VaultKind": 1, "SubscriptionDate": s, "RedemptionDate": r})));
    t.says("L19 a vault that is still filling", &go, &closed(NOW + 1, NOW + 9), no);
    t.says("L20 one that invests", &go, &closed(NOW - 1, NOW + 9), "unknown");
    t.says("L20a one in its last second of filling", &go, &closed(NOW, NOW + 9), no);
    t.says("L20b one in its first second of paying back", &go, &closed(NOW - 9, NOW), no);
    t.says("L21 one that pays back", &go, &closed(NOW - 9, NOW - 1), no);
    let usd = |f: u32| {
        let w = put(put(base(), v1, vault(0, json!({"Asset": issue("USD", &g)}))), v2, vault(1, json!({"Asset": issue("USD", &g)})));
        w.root(&g.id(), f, json!({}))
    };
    t.says("L22 dollars, frozen", &go, &usd(GLOBAL_FREEZE), "tecFROZEN");
    t.says("L23 dollars", &go, &usd(0), "unknown");
    t.finish();
}
