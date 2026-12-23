//! Feature `pq`, AlphaNet's profile: the rules of the four TokenIssuance types (202 to 205) and the five Repo types (206 to
//! 210) as AlphaNet's build `c755b98` has them, and what they predict.
//! `docs/post-quantum/alphanet-own-rules-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_own_tokens -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::own::*;
use authority_world::*;
use serde_json::{json, Value};
use xrpl_node::mempool::set_parent_close_time;

fn with(mut e: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().unwrap() {
        e[k] = v.clone();
    }
    e
}

const NO_FREEZE: u32 = 0x0020_0000;
const LOCKED: u32 = 1;
const CANNOT_LOCK: u32 = 2;
const WRAPPED: u32 = 4;

fn issued(w: World, g: &Key, code: &str, flags: u32, extra: Value) -> World {
    let e = json!({"LedgerEntryType": "TokenIssuance", "Flags": flags, "Issuer": g.addr(), "Currency": code, "TokenScale": 2,
                   "OwnerNode": "0", "PreviousTxnID": h(&[8; 32]), "PreviousTxnLgrSeq": 3});
    put(w, index(b'J', &[&g.id(), &currency(code)]), with(e, extra))
}

/// TokenIssuanceCreate, TokenIssuanceSet and TokenIssuanceDestroy.
#[test]
fn an_issuers_own_currency() {
    let _g = serial();
    start(&["TokenIssuance"]);
    let (g, x) = (secp(1), secp(2));
    let w = World::new().root(&g.id(), 0, json!({})).root(&x.id(), 0, json!({}));
    let tx = |kind: &str, f: Value| single(typed(kind, &g, 100, with(json!({"Currency": "USD"}), f)), &g);
    let new = |f: Value| tx("TokenIssuanceCreate", f);
    let id = token_id(4, &g);
    let mpt = |w: World, extra: Value| issuance(w, &id, 0, with(json!({"AssetScale": 2, "MaximumAmount": "5000"}), extra));
    let bind = json!({"MPTokenIssuanceID": h(&id), "TokenScale": 2, "MaximumAmount": "5000"});
    let mut t = Rows::default();
    t.says("I1 a currency of its own", &new(json!({})), &w, "tesSUCCESS");
    t.bad("I2 XRP", &new(json!({"Currency": "XRP"})), &w, "temBAD_CURRENCY");
    t.bad("I3 the letters XRP", &new(json!({"Currency": FAKE_XRP})), &w, "temBAD_CURRENCY");
    t.says("I4 a fee of half", &new(json!({"TransferFee": 50_000})), &w, "tesSUCCESS");
    t.bad("I5 more", &new(json!({"TransferFee": 50_001})), &w, "temBAD_TRANSFER_FEE");
    t.bad("I6 metadata of no bytes", &new(json!({"MPTokenMetadata": ""})), &w, "temMALFORMED");
    t.says("I7 of 1,024", &new(json!({"MPTokenMetadata": "AB".repeat(1_024)})), &w, "tesSUCCESS");
    t.bad("I8 of 1,025", &new(json!({"MPTokenMetadata": "AB".repeat(1_025)})), &w, "temMALFORMED");
    t.says("I9 at most 10^15", &new(json!({"MaximumAmount": "1000000000000000", "TokenScale": 0})), &w, "tesSUCCESS");
    t.bad("I10 one more", &new(json!({"MaximumAmount": "1000000000000001", "TokenScale": 0})), &w, "temMALFORMED");
    t.bad("I11 at most none", &new(json!({"MaximumAmount": "0", "TokenScale": 0})), &w, "temMALFORMED");
    t.bad("I12 a maximum without a scale", &new(json!({"MaximumAmount": "5"})), &w, "temMALFORMED");
    t.says("I13 a scale of 18", &new(json!({"TokenScale": 18})), &w, "tesSUCCESS");
    t.bad("I14 of 19", &new(json!({"TokenScale": 19})), &w, "temMALFORMED");
    t.bad("I15 a token without a scale", &new(json!({"MPTokenIssuanceID": h(&id)})), &w, "temMALFORMED");
    t.says("I16 there is one", &new(json!({})), &issued(w.clone(), &g, "USD", 0, json!({})), "tecDUPLICATE");
    t.says("I17 of another currency", &new(json!({})), &issued(w.clone(), &g, "EUR", 0, json!({})), "tesSUCCESS");
    t.says("I18 bound to a token", &new(bind.clone()), &mpt(w.clone(), json!({})), "tesSUCCESS");
    t.says("I19 to one there is not", &new(bind.clone()), &w, "tecOBJECT_NOT_FOUND");
    let theirs = token_id(4, &x);
    let other = with(bind.clone(), json!({"MPTokenIssuanceID": h(&theirs)}));
    t.says("I20 to another's", &new(other), &issuance(w.clone(), &theirs, 0, json!({"AssetScale": 2, "MaximumAmount": "5000"})), "tecNO_PERMISSION");
    t.says("I21 to one that is bound", &new(bind.clone()), &mpt(w.clone(), json!({"TokenIssuanceID": h(&[9; 32])})), "tecDUPLICATE");
    t.says("I22 of another maximum", &new(bind.clone()), &mpt(w.clone(), json!({"MaximumAmount": "5001"})), "tecWRONG_ASSET");
    t.says("I23 of another scale", &new(bind.clone()), &mpt(w.clone(), json!({"AssetScale": 3})), "tecWRONG_ASSET");
    // The reserve is asked of the balance before the fee.
    let has = |drops: u64| w.clone().root(&g.id(), 0, json!({"Balance": drops.to_string()}));
    t.says("I24 its reserve", &new(json!({})), &has(1_200_000), "tesSUCCESS");
    t.says("I25 a drop less", &new(json!({})), &has(1_199_999), "tecINSUFFICIENT_RESERVE");

    let there = |flags: u32, extra: Value| issued(w.clone(), &g, "USD", flags, extra);
    let set = |f: Value| tx("TokenIssuanceSet", f);
    let (lock, unlock, never) = (json!({"Flags": 2}), json!({"Flags": 4}), json!({"Flags": 1}));
    t.says("E1 locked", &set(lock.clone()), &there(0, json!({})), "tesSUCCESS");
    t.says("E2 unlocked", &set(unlock), &there(LOCKED, json!({})), "tesSUCCESS");
    t.bad("E3 both at once", &set(json!({"Flags": 6})), &there(0, json!({})), "temINVALID_FLAG");
    t.bad("E4 locked and never to be", &set(json!({"Flags": 3})), &there(0, json!({})), "temINVALID_FLAG");
    t.says("E5 never to be", &set(never), &there(0, json!({})), "tesSUCCESS");
    t.says("E6 locked, though never to be", &set(lock.clone()), &there(CANNOT_LOCK, json!({})), "tecNO_PERMISSION");
    t.says("E7 locked by who gave up freezing", &set(lock.clone()), &there(0, json!({})).root(&g.id(), NO_FREEZE, json!({})), "tecNO_PERMISSION");
    t.says("E8 there is none", &set(lock), &w, "tecNO_ENTRY");
    t.says("E9 a wrapped one", &set(json!({"TransferFee": 1})), &there(WRAPPED, json!({})), "tecNO_PERMISSION");
    t.bad("E10 a fee above half", &set(json!({"TransferFee": 50_001})), &there(0, json!({})), "temBAD_TRANSFER_FEE");
    t.bad("E11 metadata of no bytes", &set(json!({"MPTokenMetadata": ""})), &there(0, json!({})), "temMALFORMED");
    let to = json!({"MPTokenIssuanceID": h(&id)});
    let full = json!({"MaximumAmount": "5000"});
    t.says("E12 bound to a token", &set(to.clone()), &mpt(there(0, full.clone()), json!({})), "tesSUCCESS");
    t.says("E13 bound already", &set(to.clone()), &mpt(there(0, with(full.clone(), to.clone())), json!({})), "tecNO_PERMISSION");
    t.says("E14 to one of another maximum", &set(to.clone()), &mpt(there(0, json!({})), json!({})), "tecWRONG_ASSET");

    let gone = || tx("TokenIssuanceDestroy", json!({}));
    t.says("D1 destroyed", &gone(), &there(0, json!({})), "tesSUCCESS");
    t.says("D2 there is none", &gone(), &w, "tecNO_ENTRY");
    t.says("D3 some is out", &gone(), &there(0, json!({"IssuedAmount": "1"})), "tecHAS_OBLIGATIONS");
    t.says("D4 a wrapped one", &gone(), &there(WRAPPED, json!({})), "tecNO_PERMISSION");
    t.says("D5 some of its token is out", &gone(), &mpt(there(0, to.clone()), json!({})), "tecHAS_OBLIGATIONS");
    t.says("D6 none is", &gone(), &mpt(there(0, to.clone()), json!({"OutstandingAmount": "0"})), "tesSUCCESS");
    t.says("D7 some of it is locked", &gone(), &mpt(there(0, to), json!({"OutstandingAmount": "0", "LockedAmount": "1"})), "tecHAS_OBLIGATIONS");
    start(&[]);
    t.bad("D8 TokenIssuance off", &gone(), &w, "temDISABLED");
    t.finish();
}

/// TokenConvert: an issued currency into the token it is bound to, and back.
#[test]
fn one_form_into_the_other() {
    let _g = serial();
    start(&["TokenIssuance"]);
    let (g, a) = (secp(11), secp(12));
    let w = World::new().root(&g.id(), 0, json!({})).root(&a.id(), 0, json!({}));
    let id = token_id(4, &g);
    let bound = json!({"MPTokenIssuanceID": h(&id), "MaximumAmount": "500000"});
    let key = index(b'J', &[&g.id(), &currency("USD")]);
    let world = |line_flags: u32, held: u32, flags: u32| {
        let w = issued(w.clone(), &g, "USD", flags, bound.clone());
        let w = issuance(w, &id, 0x20, json!({"AssetScale": 2, "MaximumAmount": "500000", "TokenIssuanceID": h(&key)}));
        line(holding(w, &id, &a, 700, held), &a, &g, "USD", "50", line_flags)
    };
    let full = world(0, 0, 0);
    let make = |v: Value| single(typed("TokenConvert", &a, 100, json!({"Amount": v})), &a);
    let (usd, tok) = (|v: &str| iou("USD", &g, v), |v: &str| token(&id, v));
    let mut t = Rows::default();
    t.says("T1 5 dollars into 500", &make(usd("5")), &full, "tesSUCCESS");
    t.says("T2 500 into 5 dollars", &make(tok("500")), &full, "tesSUCCESS");
    t.bad("T3 XRP", &make(json!("5")), &full, "temBAD_AMOUNT");
    t.bad("T4 nothing", &make(usd("0")), &full, "temBAD_AMOUNT");
    t.bad("T5 its own", &make(iou("USD", &a, "5")), &full, "temMALFORMED");
    t.says("T6 a currency that is none of these", &make(iou("EUR", &g, "5")), &full, "tecOBJECT_NOT_FOUND");
    t.says("T7 one bound to nothing", &make(usd("5")), &issued(full.clone(), &g, "USD", 0, json!({})), "tecNO_PERMISSION");
    t.says("T8 a token bound to nothing", &make(tok("5")), &issuance(full.clone(), &id, 0x20, json!({"AssetScale": 2})), "tecNO_PERMISSION");
    t.says("T9 a token there is not", &make(token(&token_id(5, &g), "5")), &full, "tecOBJECT_NOT_FOUND");
    t.says("T10 the currency locked", &make(usd("5")), &world(0, 0, LOCKED), "tecLOCKED");
    t.says("T11 the line frozen", &make(tok("5")), &world(issuers(&a, &g, LOW_FREEZE), 0, 0), "tecFROZEN");
    t.says("T12 the holding locked", &make(usd("5")), &world(0, 1, 0), "tecLOCKED");
    let mut none = full.clone();
    none.entries.remove(&xrpl_ledger::ledger::keylet::mptoken_key(&xrpl_ledger::ledger::keylet::mpt_issuance_key(&id), &a.id()).0);
    t.says("T13 no holding", &make(usd("5")), &none, "tecNO_ENTRY");
    t.says("T14 more dollars than one has", &make(usd("51")), &full, "tecINSUFFICIENT_FUNDS");
    t.says("T15 more of the token", &make(tok("701")), &full, "tecINSUFFICIENT_FUNDS");
    t.says("T16 less than a unit", &make(usd("0.001")), &full, "tecPRECISION_LOSS");
    t.says("T17 a unit and a bit", &make(usd("0.011")), &full, "tesSUCCESS");
    t.says("T18 more than units can count", &make(usd("1e17")), &full, "tecPRECISION_LOSS");
    // The line takes 100,000 dollars at most.
    let near = line(full.clone(), &a, &g, "USD", "99999", 0);
    t.says("T19 above the line's limit", &make(tok("200")), &near, "tecLIMIT_EXCEEDED");
    t.says("T20 up to it", &make(tok("100")), &near, "tesSUCCESS");
    let mut lineless = full.clone();
    lineless.entries.remove(&xrpl_ledger::ledger::keylet::ripple_state_key(&a.id(), &g.id(), &currency("USD")).0);
    t.says("T21 no line", &make(tok("5")), &lineless, "tecNO_LINE");
    t.finish();
}

fn repo(a: &Key, b: &Key, extra: Value) -> Value {
    with(json!({"LedgerEntryType": "Repo", "Flags": 0, "Account": a.addr(), "Counterparty": b.addr(), "CollateralAmount": "5000",
        "PurchasePrice": "3000", "InterestRate": 10_000, "Expiration": NOW + 100, "MaturityDate": NOW + 1_000, "GracePeriod": 50,
        "OwnerNode": "0", "DestinationNode": "0", "PreviousTxnID": h(&[8; 32]), "PreviousTxnLgrSeq": 3}), extra)
}

/// RepoCreate: collateral locked against cash now, to be bought back later.
#[test]
fn a_repo_offered() {
    let _g = serial();
    start(&["Repo"]);
    let (a, b, g) = (secp(21), secp(22), secp(23));
    const LOCKING: u32 = 0x4000_0000;
    let w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})).root(&g.id(), LOCKING | DEFAULT_RIPPLE, json!({}));
    let usd = |v: &str| iou("USD", &g, v);
    let make = |f: Value| {
        let base = json!({"Counterparty": b.addr(), "CollateralAmount": "5000", "PurchasePrice": usd("3"), "InterestRate": 0,
                          "Expiration": NOW + 100, "MaturityDate": NOW + 1_000, "GracePeriod": 50});
        single(typed("RepoCreate", &a, 100, with(base, f)), &a)
    };
    let mut t = Rows::default();
    t.says("R1 XRP against dollars", &make(json!({})), &w, "tesSUCCESS");
    t.bad("R2 with itself", &make(json!({"Counterparty": a.addr()})), &w, "temMALFORMED");
    t.bad("R3 no collateral", &make(json!({"CollateralAmount": "0"})), &w, "temBAD_AMOUNT");
    t.bad("R4 no price", &make(json!({"PurchasePrice": usd("0")})), &w, "temBAD_AMOUNT");
    t.bad("R5 XRP against XRP", &make(json!({"PurchasePrice": "5"})), &w, "temBAD_AMOUNT");
    t.bad("R6 due when the offer ends", &make(json!({"MaturityDate": NOW + 100})), &w, "temBAD_EXPIRATION");
    t.bad("R7 the grace past the clock's end", &make(json!({"GracePeriod": u32::MAX - NOW - 999})), &w, "temBAD_EXPIRATION");
    t.says("R8 up to its end", &make(json!({"GracePeriod": u32::MAX - NOW - 1_000})), &w, "tesSUCCESS");
    t.says("R9 100% a year", &make(json!({"InterestRate": 100_000})), &w, "tesSUCCESS");
    t.bad("R10 more", &make(json!({"InterestRate": 100_001})), &w, "temBAD_AMOUNT");
    t.says("R11 256 bytes", &make(json!({"Data": "AB".repeat(256)})), &w, "tesSUCCESS");
    t.bad("R12 257", &make(json!({"Data": "AB".repeat(257)})), &w, "temMALFORMED");
    t.says("R13 with an account there is not", &make(json!({"Counterparty": addr(&[9; 20])})), &w, "tecNO_DST");
    // Of 1,000,000,000 drops, 1,200,000 are the reserve.
    let lock = |n: u64| make(json!({"CollateralAmount": n.to_string()}));
    t.says("R14 all above the reserve", &lock(998_800_000), &w, "tesSUCCESS");
    t.says("R15 a drop more", &lock(998_800_001), &w, "tecUNFUNDED");
    let poor = w.clone().root(&a.id(), 0, json!({"Balance": "1199999"}));
    t.says("R16 less than the reserve", &lock(1), &poor, "tecINSUFFICIENT_RESERVE");
    // Interest on a price in drops must fit: 90 billion XRP, for a year at 100%.
    let year = json!({"CollateralAmount": usd("1"), "PurchasePrice": "90000000000000000", "InterestRate": 100_000,
                      "MaturityDate": NOW + 31_536_000});
    t.says("R17 more than there is XRP", &make(year), &w, "tecPRECISION_LOSS");
    // Dollars as the collateral.
    let backed = |v: Value| make(json!({"CollateralAmount": v, "PurchasePrice": "5"}));
    let lines = |w: World, fa: u32, fb: u32| line(line(w, &a, &g, "USD", "50", fa), &b, &g, "USD", "1", fb);
    let rich = lines(w.clone(), 0, 0);
    t.says("R18 dollars against XRP", &backed(usd("5")), &rich, "tesSUCCESS");
    t.says("R19 its own", &backed(iou("USD", &a, "5")), &rich, "tecNO_PERMISSION");
    t.says("R20 the other's", &backed(iou("USD", &b, "5")), &rich, "tecNO_PERMISSION");
    t.says("R21 an issuer there is not", &backed(json!({"currency": "USD", "issuer": addr(&[9; 20]), "value": "1"})), &rich, "tecNO_ISSUER");
    t.says("R22 the issuer does not let it be locked", &backed(usd("5")), &rich.clone().root(&g.id(), 0, json!({})), "tecNO_PERMISSION");
    t.says("R23 no line", &backed(usd("5")), &w, "tecNO_LINE");
    t.says("R24 frozen", &backed(usd("5")), &lines(w.clone(), issuers(&a, &g, LOW_FREEZE), 0), "tecFROZEN");
    t.says("R25 the buyer's frozen", &backed(usd("5")), &lines(w.clone(), 0, issuers(&b, &g, LOW_FREEZE)), "tecFROZEN");
    t.says("R26 more than one has", &backed(usd("51")), &rich, "tecINSUFFICIENT_FUNDS");
    // A token.
    let id = token_id(4, &g);
    let toks = |flags: u32| holding(holding(issuance(w.clone(), &id, flags, json!({})), &id, &a, 50, 0), &id, &b, 0, 0);
    t.says("R27 a token", &backed(token(&id, "5")), &toks(0x28), "tesSUCCESS");
    t.says("R28 one that is not to be locked", &backed(token(&id, "5")), &toks(0x20), "tecNO_PERMISSION");
    t.says("R29 one that is not to be moved", &backed(token(&id, "5")), &toks(0x08), "tecNO_AUTH");
    t.says("R30 more than one has", &backed(token(&id, "51")), &toks(0x28), "tecINSUFFICIENT_FUNDS");
    set_parent_close_time(None);
    t.says("R31 the time not known, interest", &make(json!({"InterestRate": 1, "PurchasePrice": "5", "CollateralAmount": usd("5")})), &rich, "unknown");
    t.finish();
}

/// RepoAccept, RepoCancel, RepoClose and RepoDefault.
#[test]
fn a_repo_taken_and_ended() {
    let _g = serial();
    start(&["Repo"]);
    let (a, b, x, g) = (secp(31), secp(32), secp(33), secp(34));
    let w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})).root(&x.id(), 0, json!({}))
        .root(&g.id(), DEFAULT_RIPPLE, json!({}));
    let id = [5; 32];
    let there = |extra: Value| put(w.clone(), id, repo(&a, &b, extra));
    let go = |kind: &str, k: &Key| single(typed(kind, k, 100, json!({"RepoID": h(&id)})), k);
    let active = json!({"StartDate": NOW - 500});
    let mut t = Rows::default();
    for (n, kind) in [("A1", "RepoAccept"), ("X1", "RepoCancel"), ("C1", "RepoClose"), ("F1", "RepoDefault")] {
        t.says(&format!("{n} no such repo"), &go(kind, &b), &w, "tecNO_ENTRY");
    }
    let accept = |k: &Key| go("RepoAccept", k);
    t.says("A2 taken", &accept(&b), &there(json!({})), "tesSUCCESS");
    t.says("A3 taken already", &accept(&b), &there(active.clone()), "tecREPO_ACTIVE");
    t.says("A4 by a stranger", &accept(&x), &there(json!({})), "tecNO_PERMISSION");
    t.says("A5 too late", &accept(&b), &there(json!({"Expiration": NOW})), "tecEXPIRED");
    // The price in drops: the buyer keeps its reserve and pays the fee.
    let price = |n: u64| there(json!({"PurchasePrice": n.to_string()}));
    t.says("A6 all it has above its reserve and the fee", &accept(&b), &price(998_999_900), "tesSUCCESS");
    t.says("A7 a drop more", &accept(&b), &price(998_999_901), "tecINSUFFICIENT_FUNDS");

    let cancel = |k: &Key| go("RepoCancel", k);
    t.says("X2 by its seller", &cancel(&a), &there(json!({})), "tesSUCCESS");
    t.says("X3 by the buyer", &cancel(&b), &there(json!({})), "tecNO_PERMISSION");
    t.says("X4 by anybody, once it has ended", &cancel(&x), &there(json!({"Expiration": NOW})), "tesSUCCESS");
    t.says("X5 once it is taken", &cancel(&a), &there(active.clone()), "tecREPO_ACTIVE");

    let close = |k: &Key| go("RepoClose", k);
    t.says("C2 bought back", &close(&a), &there(active.clone()), "tesSUCCESS");
    t.says("C3 before it is taken", &close(&a), &there(json!({})), "tecREPO_PENDING");
    t.says("C4 by the buyer", &close(&b), &there(active.clone()), "tecNO_PERMISSION");
    // Due at NOW + 1,000 with 50 more: up to that second.
    let due = |maturity: u32| there(with(active.clone(), json!({"MaturityDate": maturity})));
    t.says("C5 in the last second", &close(&a), &due(NOW - 50), "tesSUCCESS");
    t.says("C6 a second later", &close(&a), &due(NOW - 51), "tecEXPIRED");
    // 10% a year for the 500 s since it was taken, on 998,999,900 drops: 1,584 drops.
    let owes = |n: u64| there(with(active.clone(), json!({"PurchasePrice": n.to_string()})));
    t.says("C7 more than the seller has, with the interest", &close(&a), &owes(998_999_900), "tecINSUFFICIENT_FUNDS");
    t.says("C8 1,584 drops less", &close(&a), &owes(998_998_316), "tesSUCCESS");
    let closed = there(with(active.clone(), json!({"Amount": "3000"})));
    t.says("C9 the buyer collects", &close(&b), &closed, "tesSUCCESS");
    t.says("C10 anybody else", &close(&a), &closed, "tecNO_PERMISSION");

    let fail = |k: &Key| go("RepoDefault", k);
    t.says("F2 not taken yet", &fail(&b), &there(json!({})), "tecREPO_PENDING");
    t.says("F3 too soon", &fail(&b), &due(NOW - 50), "tecTOO_SOON");
    t.says("F4 a second later, by anybody", &fail(&x), &due(NOW - 51), "tesSUCCESS");
    t.says("F5 bought back already", &fail(&b), &closed, "tecNO_PERMISSION");
    set_parent_close_time(None);
    t.says("F6 the time not known", &fail(&b), &due(NOW - 51), "unknown");
    t.finish();
}
