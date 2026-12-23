//! Feature `pq`, AlphaNet's profile: the rules of BeneficiarySet (200), PaymentChannelClawback (223) and the three
//! Subscription types (224 to 226) as AlphaNet's build `c755b98` has them, and what they predict.
//! `docs/post-quantum/alphanet-own-rules-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_own_accounts -- --nocapture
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

/// BeneficiarySet: both fields or neither, whom and how long; what there is to clear; the reserve.
#[test]
fn who_inherits() {
    let _g = serial();
    start(&["Beneficiary"]);
    let (a, b) = (secp(1), secp(2));
    let w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({}));
    let make = |f: Value| single(typed("BeneficiarySet", &a, 100, f), &a);
    let to = |id: &[u8; 20], time: u32| make(json!({"Beneficiary": addr(id), "TimeLock": time}));
    let key = index(b'F', &[&a.id()]);
    let entry = json!({"LedgerEntryType": "Beneficiary", "Flags": 0, "Account": a.addr(), "Beneficiary": b.addr(), "TimeLock": 100,
                       "OwnerNode": "0", "PreviousTxnID": h(&[8; 32]), "PreviousTxnLgrSeq": 3});
    let named = put(w.clone(), key, entry);
    let mut t = Rows::default();
    t.says("B1 named", &to(&b.id(), 100), &w, "tesSUCCESS");
    t.bad("B2 no TimeLock", &make(json!({"Beneficiary": b.addr()})), &w, "temMALFORMED");
    t.bad("B3 only a TimeLock", &make(json!({"TimeLock": 100})), &w, "temMALFORMED");
    t.bad("B4 itself", &to(&a.id(), 100), &w, "temMALFORMED");
    t.bad("B5 the zero account", &to(&[0; 20], 100), &w, "temMALFORMED");
    t.bad("B6 no time at all", &to(&b.id(), 0), &w, "temMALFORMED");
    t.says("B7 ten years", &to(&b.id(), 315_360_000), &w, "tesSUCCESS");
    t.bad("B8 a second more", &to(&b.id(), 315_360_001), &w, "temMALFORMED");
    t.says("B9 an account there is not", &to(&[9; 20], 100), &w, "tecNO_TARGET");
    t.says("B10 cleared, none named", &make(json!({})), &w, "tecNO_ENTRY");
    t.says("B11 cleared", &make(json!({})), &named, "tesSUCCESS");
    // The reserve: 1,000,000 and 200,000 for one entry; the fee is 100.
    let has = |drops: u64, count: u32| w.clone().root(&a.id(), 0, json!({"Balance": drops.to_string(), "OwnerCount": count}));
    t.says("B12 1,200,100 drops", &to(&b.id(), 100), &has(1_200_100, 0), "tesSUCCESS");
    t.says("B13 a drop less", &to(&b.id(), 100), &has(1_200_099, 0), "tecINSUFFICIENT_RESERVE");
    t.says("B14 with an entry already", &to(&b.id(), 100), &has(1_200_100, 1), "tecINSUFFICIENT_RESERVE");
    let poor = put(has(1_000_100, 0), key, json!({"LedgerEntryType": "Beneficiary", "Flags": 0, "Account": a.addr(),
        "Beneficiary": b.addr(), "TimeLock": 100, "OwnerNode": "0", "PreviousTxnID": h(&[8; 32]), "PreviousTxnLgrSeq": 3}));
    t.says("B15 changed: no reserve asked", &to(&b.id(), 200), &poor, "tesSUCCESS");
    let sponsored = w.clone().root(&a.id(), 0, json!({"Balance": "1200100", "OwnerCount": 3, "SponsoredOwnerCount": 3}));
    t.says("B16 its three entries are sponsored", &to(&b.id(), 100), &sponsored, "tesSUCCESS");
    start(&[]);
    t.bad("B17 Beneficiary off", &to(&b.id(), 100), &w, "temDISABLED");
    t.finish();
}

/// PaymentChannelClawback: who may take back what of a channel in tokens.
#[test]
fn a_channel_clawed_back() {
    let _g = serial();
    let all = ["TokenPaychan", "fixTokenEscrowV1"];
    start(&all);
    let (g, a, b, x) = (secp(11), secp(12), secp(13), secp(14));
    const CLAWBACK: u32 = 0x8000_0000;
    const NO_FREEZE: u32 = 0x0020_0000;
    let base = |flags: u32| World::new().root(&g.id(), flags, json!({})).root(&a.id(), 0, json!({})).root(&x.id(), 0, json!({}));
    let channel = |w: World, id: [u8; 32], amount: Value, paid: Value| {
        put(w, id, json!({"LedgerEntryType": "PayChannel", "Account": a.addr(), "Destination": b.addr(), "Amount": amount,
            "Balance": paid, "PublicKey": h(a.pk()), "SettleDelay": 60, "Flags": 0, "OwnerNode": "0", "PreviousTxnID": h(&[8; 32]),
            "PreviousTxnLgrSeq": 3}))
    };
    let (usd, tok, xrp) = ([1; 32], [2; 32], [3; 32]);
    let id = token_id(4, &g);
    let full = |flags: u32| {
        let w = channel(base(flags), usd, iou("USD", &g, "10"), iou("USD", &g, "4"));
        let w = channel(w, tok, token(&id, "10"), token(&id, "4"));
        issuance(channel(w, xrp, json!("10"), json!("4")), &id, 0x40, json!({}))
    };
    let w = full(CLAWBACK);
    let make = |k: &Key, id: [u8; 32], amount: Option<Value>| {
        let mut f = json!({"Channel": h(&id)});
        if let Some(v) = amount {
            f["Amount"] = v;
        }
        single(typed("PaymentChannelClawback", k, 100, f), k)
    };
    let mut t = Rows::default();
    t.says("P1 all that is left", &make(&g, usd, None), &w, "tesSUCCESS");
    t.says("P2 2 of the 6 left", &make(&g, usd, Some(iou("USD", &g, "2"))), &w, "tesSUCCESS");
    t.says("P3 more than is left", &make(&g, usd, Some(iou("USD", &g, "20"))), &w, "tesSUCCESS");
    t.bad("P4 an amount in XRP", &make(&g, usd, Some(json!("2"))), &w, "temBAD_AMOUNT");
    t.bad("P5 nothing", &make(&g, usd, Some(iou("USD", &g, "0"))), &w, "temBAD_AMOUNT");
    t.bad("P6 less than nothing", &make(&g, usd, Some(iou("USD", &g, "-1"))), &w, "temBAD_AMOUNT");
    t.bad("P7 'XRP' as a code", &make(&g, usd, Some(iou(FAKE_XRP, &g, "1"))), &w, "temBAD_CURRENCY");
    t.says("P8 no such channel", &make(&g, [9; 32], None), &w, "tecNO_TARGET");
    t.says("P9 a channel of XRP", &make(&g, xrp, None), &w, "tecNO_PERMISSION");
    t.says("P10 another account", &make(&x, usd, None), &w, "tecNO_PERMISSION");
    t.says("P11 another currency", &make(&g, usd, Some(iou("EUR", &g, "1"))), &w, "tecWRONG_ASSET");
    t.says("P12 without the right to claw back", &make(&g, usd, None), &full(0), "tecNO_PERMISSION");
    t.says("P13 who gave up freezing", &make(&g, usd, None), &full(CLAWBACK | NO_FREEZE), "tecNO_PERMISSION");
    t.says("P14 a token's", &make(&g, tok, None), &w, "tesSUCCESS");
    t.says("P15 a token that cannot be clawed back", &make(&g, tok, None), &issuance(w.clone(), &id, 0, json!({})), "tecNO_PERMISSION");
    t.says("P16 the dollars of a token's channel", &make(&g, tok, Some(iou("USD", &g, "1"))), &w, "tecWRONG_ASSET");
    // 10^16 less 1 cannot be told from 10^16 in sixteen digits.
    let big = channel(w.clone(), usd, iou("USD", &g, "1e20"), iou("USD", &g, "0"));
    t.says("P17 less than the amount can show", &make(&g, usd, Some(iou("USD", &g, "1"))), &big, "tecPRECISION_LOSS");
    start(&["TokenPaychan"]);
    t.bad("P18 fixTokenEscrowV1 off", &make(&g, usd, None), &w, "temDISABLED");
    start(&["fixTokenEscrowV1"]);
    t.bad("P19 TokenPaychan off", &make(&g, usd, None), &w, "temDISABLED");
    t.finish();
}

fn subscription(a: &Key, b: &Key, extra: Value) -> Value {
    with(json!({"LedgerEntryType": "Subscription", "Flags": 0, "Sequence": 3, "OwnerNode": "0", "Account": a.addr(),
        "Destination": b.addr(), "Amount": "100", "Balance": "100", "Frequency": 1_000, "NextClaimTime": NOW - 10,
        "DestinationNode": "0", "PreviousTxnID": h(&[8; 32]), "PreviousTxnLgrSeq": 3}), extra)
}

/// SubscriptionSet: made and changed.
#[test]
fn a_subscription_made_and_changed() {
    let _g = serial();
    start(&["Subscription"]);
    let (a, b, g) = (secp(21), secp(22), secp(23));
    const TAG: u32 = 0x0002_0000;
    let w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})).root(&g.id(), DEFAULT_RIPPLE, json!({}));
    let make = |f: Value| single(typed("SubscriptionSet", &a, 100, f), &a);
    let new = |f: Value| make(with(json!({"Destination": b.addr(), "Amount": "100", "Frequency": 1_000}), f));
    let mut t = Rows::default();
    t.says("N1 100 drops every 1,000 s", &new(json!({})), &w, "tesSUCCESS");
    for (n, gone) in [("N2 no Destination", "Destination"), ("N3 no Frequency", "Frequency")] {
        let mut f = json!({"Destination": b.addr(), "Amount": "100", "Frequency": 1_000});
        f.as_object_mut().unwrap().remove(gone);
        t.bad(n, &make(f), &w, "temMALFORMED");
    }
    t.bad("N4 to itself", &new(json!({"Destination": a.addr()})), &w, "temDST_IS_SRC");
    t.bad("N5 nothing", &new(json!({"Amount": "0"})), &w, "temBAD_AMOUNT");
    t.bad("N6 'XRP' as a code", &new(json!({"Amount": iou(FAKE_XRP, &g, "1")})), &w, "temBAD_CURRENCY");
    t.says("N7 to an account there is not", &new(json!({"Destination": addr(&[9; 20])})), &w, "tecNO_DST");
    let tagged = w.clone().root(&b.id(), TAG, json!({}));
    t.says("N8 it asks for a tag", &new(json!({})), &tagged, "tecDST_TAG_NEEDED");
    t.says("N9 with one", &new(json!({"DestinationTag": 0})), &tagged, "tesSUCCESS");
    let pseudo = w.clone().root(&b.id(), 0, json!({"VaultID": h(&[7; 32])}));
    t.says("N10 to a vault's own account", &new(json!({})), &pseudo, "tecNO_PERMISSION");
    t.says("N11 from a time that is past", &new(json!({"StartTime": NOW - 1})), &w, "tecNO_PERMISSION");
    t.says("N12 from now", &new(json!({"StartTime": NOW})), &w, "tesSUCCESS");
    t.says("N13 it ends before it starts", &new(json!({"StartTime": NOW + 9, "Expiration": NOW + 8})), &w, "tecEXPIRED");
    t.says("N14 it has ended", &new(json!({"Expiration": NOW - 1})), &w, "tecEXPIRED");
    t.says("N15 it ends now", &new(json!({"Expiration": NOW})), &w, "tesSUCCESS");
    let poor = w.clone().root(&a.id(), 0, json!({"Balance": "1200099"}));
    t.says("N16 a drop short of the reserve", &new(json!({})), &poor, "tecINSUFFICIENT_RESERVE");
    // Dollars: the line, its freeze, its authorization, the issuer's ripple.
    let usd = |v: &str| new(json!({"Amount": iou("USD", &g, v)}));
    let lines = |w: World, fa: u32, fb: u32| line(line(w, &a, &g, "USD", "50", fa), &b, &g, "USD", "1", fb);
    let rich = lines(w.clone(), 0, 0);
    t.says("N17 dollars", &usd("5"), &rich, "tesSUCCESS");
    t.says("N18 no line", &usd("5"), &w, "tecNO_LINE");
    t.says("N19 more than one has", &usd("51"), &rich, "tecINSUFFICIENT_FUNDS");
    t.says("N20 the payer's line frozen", &usd("5"), &lines(w.clone(), issuers(&a, &g, LOW_FREEZE), 0), "tecFROZEN");
    t.says("N21 the other's", &usd("5"), &lines(w.clone(), 0, issuers(&b, &g, LOW_FREEZE)), "tecFROZEN");
    let strict = lines(w.clone().root(&g.id(), DEFAULT_RIPPLE | REQUIRE_AUTH, json!({})), issuers(&a, &g, LOW_AUTH), 0);
    t.says("N22 the other is not authorized", &usd("5"), &strict, "tecNO_AUTH");
    t.says("N23 no such issuer", &new(json!({"Amount": {"currency": "USD", "issuer": addr(&[9; 20]), "value": "1"}})), &w, "tecNO_ISSUER");
    // Rippling is off on both of the issuer's lines.
    let still = |k: &Key| issuers(k, &g, 0x0010_0000);
    let stuck = lines(w.clone().root(&g.id(), 0, json!({})), still(&a), still(&b));
    t.row("N24 the issuer does not let it through", &usd("5"), &stuck, ("Held terNO_RIPPLE", "none"));
    // A token.
    let id = token_id(4, &g);
    let toks = |flags: u32| holding(holding(issuance(w.clone(), &id, flags, json!({})), &id, &a, 50, 0), &id, &b, 0, 0);
    let mpt = |v: &str| new(json!({"Amount": token(&id, v)}));
    t.says("N25 a token", &mpt("5"), &toks(0x20), "tesSUCCESS");
    t.says("N26 that cannot be moved", &mpt("5"), &toks(0), "tecNO_AUTH");
    t.says("N27 that is locked", &mpt("5"), &toks(0x21), "tecLOCKED");
    t.says("N28 more than one has", &mpt("51"), &toks(0x20), "tecINSUFFICIENT_FUNDS");
    t.says("N29 none of it", &mpt("5"), &issuance(w.clone(), &id, 0x20, json!({})), "tecOBJECT_NOT_FOUND");

    // Changed.
    let sub = [5; 32];
    let set = |f: Value| make(with(json!({"SubscriptionID": h(&sub), "Amount": "200"}), f));
    let there = put(w.clone(), sub, subscription(&a, &b, json!({})));
    t.says("U1 another amount", &set(json!({})), &there, "tesSUCCESS");
    t.bad("U2 another Destination", &set(json!({"Destination": b.addr()})), &there, "temMALFORMED");
    t.bad("U3 another StartTime", &set(json!({"StartTime": NOW})), &there, "temMALFORMED");
    t.bad("U4 single use now", &set(json!({"Flags": 0x0001_0000})), &there, "temINVALID_FLAG");
    t.says("U5 no such subscription", &set(json!({})), &w, "tecNO_ENTRY");
    t.says("U6 another's", &set(json!({})), &put(w.clone(), sub, subscription(&b, &a, json!({}))), "tecNO_PERMISSION");
    t.says("U7 in dollars", &set(json!({"Amount": iou("USD", &g, "1")})), &there, "tecWRONG_ASSET");
    t.says("U8 it has ended", &set(json!({"Expiration": NOW - 1})), &there, "tecEXPIRED");
    t.says("U9 it never ends", &set(json!({"Expiration": 0})), &there, "tesSUCCESS");
    set_parent_close_time(None);
    t.says("U10 an end, the time not known", &set(json!({"Expiration": NOW})), &there, "unknown");
    t.finish();
}

/// SubscriptionCancel and SubscriptionClaim.
#[test]
fn a_subscription_cancelled_and_claimed() {
    let _g = serial();
    start(&["Subscription"]);
    let (a, b, x, g) = (secp(31), secp(32), secp(33), secp(34));
    let w = World::new().root(&a.id(), 0, json!({"Balance": "1000150"})).root(&b.id(), 0, json!({})).root(&x.id(), 0, json!({}))
        .root(&g.id(), DEFAULT_RIPPLE, json!({}));
    let id = [5; 32];
    let there = |extra: Value| put(w.clone(), id, subscription(&a, &b, extra));
    let cancel = |k: &Key| single(typed("SubscriptionCancel", k, 100, json!({"SubscriptionID": h(&id)})), k);
    let claim = |k: &Key, v: Value| single(typed("SubscriptionClaim", k, 100, json!({"SubscriptionID": h(&id), "Amount": v})), k);
    let mut t = Rows::default();
    t.says("X1 by its payer", &cancel(&a), &there(json!({})), "tesSUCCESS");
    t.says("X2 by its payee", &cancel(&b), &there(json!({})), "tesSUCCESS");
    t.says("X3 by a stranger", &cancel(&x), &there(json!({})), "tecNO_PERMISSION");
    t.says("X4 by a stranger, it has ended", &cancel(&x), &there(json!({"Expiration": NOW})), "tesSUCCESS");
    t.says("X5 by a stranger, a second before", &cancel(&x), &there(json!({"Expiration": NOW + 1})), "tecNO_PERMISSION");
    t.says("X6 no such subscription", &cancel(&a), &w, "tecNO_ENTRY");

    let due = there(json!({}));
    t.says("C1 100 drops", &claim(&b, json!("100")), &due, "tesSUCCESS");
    t.says("C2 101", &claim(&b, json!("101")), &due, "tecLIMIT_EXCEEDED");
    t.bad("C3 none", &claim(&b, json!("0")), &due, "temBAD_AMOUNT");
    t.says("C4 by its payer", &claim(&a, json!("1")), &due, "tecNO_PERMISSION");
    t.says("C5 no such subscription", &claim(&b, json!("1")), &w, "tecNO_ENTRY");
    t.says("C6 in dollars", &claim(&b, iou("USD", &g, "1")), &due, "tecWRONG_ASSET");
    let some = there(json!({"Balance": "40"}));
    t.says("C7 40 of the 40 left", &claim(&b, json!("40")), &some, "tesSUCCESS");
    t.says("C8 41", &claim(&b, json!("41")), &some, "tecINSUFFICIENT_FUNDS");
    t.says("C9 41 in the next period", &claim(&b, json!("41")), &there(json!({"Balance": "40", "NextClaimTime": NOW - 1_000})), "tesSUCCESS");
    // The payer has 150 drops above its reserve.
    let more = there(json!({"Amount": "200", "Balance": "200"}));
    t.says("C10 150 of the payer's 150", &claim(&b, json!("150")), &more, "tesSUCCESS");
    t.says("C11 151", &claim(&b, json!("151")), &more, "tecINSUFFICIENT_FUNDS");
    t.says("C12 it has ended", &claim(&b, json!("1")), &there(json!({"Expiration": NOW})), "tecEXPIRED");
    t.says("C13 it starts now", &claim(&b, json!("1")), &there(json!({"NextClaimTime": NOW})), "tesSUCCESS");
    t.says("C14 in a second", &claim(&b, json!("1")), &there(json!({"NextClaimTime": NOW + 1})), "tecTOO_SOON");
    // Dollars, with a transfer fee of a tenth: 10 cost the payer 11.
    let usd = |fee: bool, has: &str| {
        let root = if fee { json!({"TransferRate": 1_100_000_000}) } else { json!({}) };
        let w = there(json!({"Amount": iou("USD", &g, "10"), "Balance": iou("USD", &g, "10")})).root(&g.id(), DEFAULT_RIPPLE, root);
        line(line(w, &a, &g, "USD", has, 0), &b, &g, "USD", "1", 0)
    };
    let ten = claim(&b, iou("USD", &g, "10"));
    t.says("C15 10 dollars of 10", &ten, &usd(false, "10"), "tesSUCCESS");
    t.says("C16 the same with the fee", &ten, &usd(true, "10"), "tecINSUFFICIENT_FUNDS");
    t.says("C17 10 of 11 with the fee", &ten, &usd(true, "11"), "tesSUCCESS");
    set_parent_close_time(None);
    t.says("C18 the time not known", &claim(&b, json!("100")), &due, "unknown");
    t.finish();
}
