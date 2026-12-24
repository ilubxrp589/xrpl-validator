//! Feature `pq`, AlphaNet's profile: the first checks (`preflight`) of the transaction types the main network has too, with
//! what AlphaNet's amendments add to them: OfferQualifiers, MPTStructuredData, VaultContinuousAccrual, StructuredCredit,
//! LoanCollateral, AMMCurves, AccountLeasing. `docs/post-quantum/alphanet-known-types-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_known_types -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::own::*;
use authority_world::*;
use serde_json::{json, Value};
use xrpl_node::mempool::context;

const NEW: [&str; 8] = [
    "OfferQualifiers", "MPTStructuredData", "VaultContinuousAccrual", "StructuredCredit", "LoanCollateral", "AMMCurves",
    "DynamicMPT", "LendingProtocolV1_1",
];

struct Checks(Rows, World, Key);

impl Checks {
    fn new() -> Self {
        let a = secp(1);
        Checks(Rows::default(), World::new().root(&a.id(), 0, json!({})).root(&secp(2).id(), 0, json!({})), a)
    }
    /// `want`: the code that refuses it, or `""` where the first checks take it.
    fn row(&mut self, name: &str, kind: &str, extra: Value, want: &str) {
        let blob = single(typed(kind, &self.2, 2_000_000, extra), &self.2);
        if want.is_empty() {
            let (verdict, prediction) = judged(&blob, &self.1);
            self.0.row(name, &blob, &self.1, (if verdict.starts_with("Invalid tem") { "no tem" } else { &verdict }, &prediction));
        } else {
            self.0.bad(name, &blob, &self.1, want);
        }
    }
}

#[test]
fn an_offers_first_checks() {
    let _g = serial();
    start(&NEW);
    let g = secp(2);
    let usd = |v: &str| iou("USD", &g, v);
    let offer = |pays: Value, gets: Value, flags: u32, more: Value| {
        let mut o = json!({"TakerPays": pays, "TakerGets": gets, "Flags": flags});
        o.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        o
    };
    let (ioc, fok, sell, all, post) = (0x0002_0000, 0x0004_0000, 0x0008_0000, 0x0020_0000, 0x0040_0000);
    let min = |v: Value| json!({"MinQuantity": v});
    let mut c = Checks::new();
    let k = "OfferCreate";
    let plain = |flags: u32| offer(usd("5"), json!("1000000"), flags, json!({}));
    c.row("O1 plain", k, plain(0), "");
    c.row("O2 XRP for XRP", k, offer(json!("5"), json!("6"), 0, json!({})), "temBAD_OFFER");
    c.row("O3 at once, and all of it", k, plain(ioc | fok), "temINVALID_FLAG");
    c.row("O4 expires at 0", k, offer(usd("5"), json!("1"), 0, json!({"Expiration": 0})), "temBAD_EXPIRATION");
    c.row("O5 replaces offer 0", k, offer(usd("5"), json!("1"), 0, json!({"OfferSequence": 0})), "temBAD_SEQUENCE");
    c.row("O6 for nothing", k, offer(usd("5"), json!("0"), 0, json!({})), "temBAD_OFFER");
    c.row("O7 a dollar for the same dollar", k, offer(usd("5"), usd("6"), 0, json!({})), "temREDUNDANT");
    c.row("O8 a flag nobody has", k, plain(0x0080_0000), "temINVALID_FLAG");
    c.row("Q1 all or none", k, plain(all), "");
    c.row("Q2 post only", k, plain(post), "");
    c.row("Q3 all or none, selling", k, plain(all | sell), "");
    c.row("Q4 all or none, at once", k, plain(all | ioc), "temINVALID_FLAG");
    c.row("Q5 all or none, fill or kill", k, plain(all | fok), "temINVALID_FLAG");
    c.row("Q6 post only, at once", k, plain(post | ioc), "temINVALID_FLAG");
    c.row("Q7 post only, selling", k, plain(post | sell), "temINVALID_FLAG");
    c.row("Q8 at least half", k, offer(usd("5"), json!("1000000"), 0, min(json!("500000"))), "");
    c.row("Q9 at least all of it", k, offer(usd("5"), json!("1000000"), 0, min(json!("1000000"))), "");
    c.row("Q10 at least more", k, offer(usd("5"), json!("1000000"), 0, min(json!("1000001"))), "temMALFORMED");
    c.row("Q11 at least nothing", k, offer(usd("5"), json!("1000000"), 0, min(json!("0"))), "temMALFORMED");
    c.row("Q12 of the other asset", k, offer(usd("5"), json!("1000000"), 0, min(usd("1"))), "temMALFORMED");
    c.row("Q13 all or none, and at least", k, offer(usd("5"), json!("1000000"), all, min(json!("5"))), "temMALFORMED");
    c.row("Q14 dollars, at least half", k, offer(json!("1000000"), usd("5"), 0, min(usd("2.5"))), "");
    c.row("Q15 dollars, at least more", k, offer(json!("1000000"), usd("5"), 0, min(usd("5.000001"))), "temMALFORMED");
    c.row("Q16 a new flag does not hide an old mistake", k, offer(json!("5"), json!("6"), post, json!({})), "temBAD_OFFER");
    amendments(&["fixCleanup3_4_0"]);
    c.row("Q17 post only, the amendment off", k, plain(post), "temINVALID_FLAG");
    c.row("Q18 at least, the amendment off", k, offer(usd("5"), json!("1000000"), 0, min(json!("5"))), "temDISABLED");
    context::force_amendments(None);
    c.row("Q19 the amendments not known", k, plain(post), "");
    c.0.finish();
}

#[test]
fn a_tokens_schema() {
    let _g = serial();
    start(&NEW);
    let mut c = Checks::new();
    let k = "MPTokenIssuanceCreate";
    let made = |schema: &str| json!({"MPTokenSchema": schema});
    let with = |schema: &str, data: &str| json!({"MPTokenSchema": schema, "MPTokenMetadata": data});
    c.row("S1 a schema alone", k, made("01"), "");
    c.row("S2 what it says", k, with("0104", "0100000005"), "");
    c.row("S3 a byte short", k, with("0104", "01000000"), "temMALFORMED");
    c.row("S4 a byte more", k, with("0104", "010000000500"), "temMALFORMED");
    c.row("S5 a truth that is 2", k, with("01", "02"), "temMALFORMED");
    c.row("S6 a type nobody has", k, made("10"), "temMALFORMED");
    c.row("S7 empty", k, made(""), "temMALFORMED");
    c.row("S8 256 of them", k, made(&"02".repeat(256)), "");
    c.row("S9 257 of them", k, made(&"02".repeat(257)), "temMALFORMED");
    c.row("S10 a list of bytes", k, with("2002", "03AABBCC"), "");
    c.row("S11 a list one short", k, with("2002", "03AABB"), "temMALFORMED");
    c.row("S12 a list of nothing", k, made("203031"), "temMALFORMED");
    c.row("S13 a list with no type", k, made("20"), "temMALFORMED");
    c.row("S14 a group", k, with("30020331", "AABBCC"), "");
    c.row("S15 a group left open", k, made("3002"), "temMALFORMED");
    c.row("S16 closed, never opened", k, made("31"), "temMALFORMED");
    c.row("S17 eight deep", k, made(&("20".repeat(8) + "02")), "");
    c.row("S18 nine deep", k, made(&("20".repeat(9) + "02")), "temMALFORMED");
    c.row("S19 text", k, with("0E", "03414243"), "");
    c.row("S20 text cut off", k, with("0E", "044142"), "temMALFORMED");
    c.row("S21 long text", k, with("0F", &("C107".to_string() + &"AA".repeat(200))), "");
    c.row("S22 a fee above half", k, json!({"TransferFee": 50_001, "Flags": 0x20}), "temBAD_TRANSFER_FEE");
    let id = h(&token_id(5, &secp(1)));
    let k = "MPTokenIssuanceSet";
    let set = |mut more: Value| {
        more["MPTokenIssuanceID"] = json!(id);
        more
    };
    c.row("S23 set, a new schema", k, set(made("0102")), "");
    c.row("S24 set, taken away", k, set(made("")), "");
    c.row("S25 set, malformed", k, set(made("40")), "temMALFORMED");
    c.row("S26 set, for one holder", k, set(json!({"MPTokenSchema": "01", "Holder": secp(2).addr()})), "temMALFORMED");
    c.row("S27 set, and locked", k, set(json!({"MPTokenSchema": "01", "Flags": 1})), "temMALFORMED");
    amendments(&["MPTokensV1"]);
    c.row("S28 the amendment off", "MPTokenIssuanceCreate", made("01"), "temDISABLED");
    c.row("S29 set, the amendment off", k, set(made("01")), "temDISABLED");
    c.0.finish();
}

#[test]
fn a_vaults_new_terms() {
    let _g = serial();
    start(&NEW);
    let mut c = Checks::new();
    let k = "VaultCreate";
    let vault = |more: Value| {
        let mut v = json!({"Asset": {"currency": "XRP"}});
        v.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        v
    };
    let rolling = |interval: u32, window: u32| vault(json!({"VaultKind": 2, "SubscriptionDate": NOW + 10, "DealingInterval": interval, "DealingWindow": window}));
    c.row("V1 plain", k, vault(json!({})), "");
    c.row("V2 rolling", k, rolling(100, 10), "");
    c.row("V3 rolling, no first window", k, vault(json!({"VaultKind": 2, "DealingInterval": 100, "DealingWindow": 10})), "temMALFORMED");
    c.row("V4 rolling, always open", k, rolling(100, 100), "temMALFORMED");
    c.row("V5 rolling, never open", k, rolling(100, 0), "temMALFORMED");
    c.row("V6 rolling, with an end", k, vault(json!({"VaultKind": 2, "SubscriptionDate": NOW, "RedemptionDate": NOW + 9, "DealingInterval": 100, "DealingWindow": 10})), "temMALFORMED");
    c.row("V7 open, with a window", k, vault(json!({"DealingInterval": 100, "DealingWindow": 10})), "temMALFORMED");
    c.row("V8 a kind nobody has", k, vault(json!({"VaultKind": 3})), "temMALFORMED");
    c.row("V9 counted in cash", k, vault(json!({"AccountingMethod": 1})), "");
    c.row("V10 counted the old way", k, vault(json!({"AccountingMethod": 0})), "temMALFORMED");
    c.row("V11 counted in a way nobody has", k, vault(json!({"AccountingMethod": 3})), "temMALFORMED");
    c.row("V9b counted as it is earned", k, vault(json!({"AccountingMethod": 2})), "");
    c.row("V12 a period without a fee", k, vault(json!({"RedemptionPeriod": 60})), "temMALFORMED");
    c.row("V13 a period and a fee", k, vault(json!({"RedemptionPeriod": 60, "RedemptionFee": 50_000})), "");
    c.row("V14 a fee above half", k, vault(json!({"RedemptionFee": 50_001})), "temMALFORMED");
    c.row("V15 a fee to come in above half", k, vault(json!({"DepositFee": 50_001})), "temMALFORMED");
    let tranche = |rate: u32, minimum: u32| json!({"Tranche": {"InterestRate": rate, "SubordinationMinimum": minimum}});
    let in_parts = |t: Vec<Value>| vault(json!({"Tranches": t}));
    c.row("V16 two parts", k, in_parts(vec![tranche(5_000, 20_000), tranche(9_000, 0)]), "");
    c.row("V17 seven parts", k, in_parts(vec![tranche(1, 0); 7]), "temMALFORMED");
    c.row("V18 no parts", k, in_parts(vec![]), "temMALFORMED");
    c.row("V19 more than 100% a year", k, in_parts(vec![tranche(100_001, 0)]), "temMALFORMED");
    c.row("V20 everything below it", k, in_parts(vec![tranche(1, 100_000)]), "temMALFORMED");
    c.row("V21 old mistakes stay mistakes", k, vault(json!({"AccountingMethod": 1, "WithdrawalPolicy": 9})), "temMALFORMED");
    c.row("V22 a closed one", k, vault(json!({"VaultKind": 1, "SubscriptionDate": NOW + 10})), "temMALFORMED");
    let id = h(&[7; 32]);
    let k = "VaultSet";
    c.row("V23 only a new fee", k, json!({"VaultID": id, "DepositFee": 10}), "");
    c.row("V24 a new fee above half", k, json!({"VaultID": id, "RedemptionFee": 50_001}), "temMALFORMED");
    c.row("V25 nothing new", k, json!({"VaultID": id}), "temMALFORMED");
    c.row("V26 no vault", k, json!({"VaultID": h(&[0; 32]), "DepositFee": 10}), "temMALFORMED");
    c.row("V27 nothing put in", "VaultDeposit", json!({"VaultID": id, "Amount": "0"}), "temBAD_AMOUNT");
    c.row("V28 into one part", "VaultDeposit", json!({"VaultID": id, "Amount": "5", "ShareMPTID": h(&[9; 24])}), "");
    c.row("V29 out, to nobody", "VaultWithdraw", json!({"VaultID": id, "Amount": "5", "Destination": addr(&[0; 20])}), "temMALFORMED");
    amendments(&[&NEW[..], &["fixCleanup3_4_0", "SingleAssetVault", "MPTokensV1", "LendingProtocolV1_2"]].concat());
    c.row("V29b counted as it is earned, where vaults have a fixed precision", "VaultCreate", vault(json!({"AccountingMethod": 2})), "temMALFORMED");
    amendments(&["fixCleanup3_4_0", "SingleAssetVault", "MPTokensV1", "LendingProtocolV1_1"]);
    c.row("V30 a fee, the amendment off", "VaultCreate", vault(json!({"DepositFee": 1})), "temDISABLED");
    c.row("V31 parts, the amendment off", "VaultCreate", in_parts(vec![tranche(1, 0)]), "temDISABLED");
    c.row("V32 into one part, the amendment off", "VaultDeposit", json!({"VaultID": id, "Amount": "5", "ShareMPTID": h(&[9; 24])}), "temDISABLED");
    c.row("V33 a new fee, the amendment off", "VaultSet", json!({"VaultID": id, "DepositFee": 10}), "temDISABLED");
    c.0.finish();
}

#[test]
fn a_loans_collateral() {
    let _g = serial();
    start(&NEW);
    let mut c = Checks::new();
    let k = "LoanBrokerSet";
    let (vault, broker, loan) = (h(&[7; 32]), h(&[8; 32]), h(&[9; 32]));
    let terms = |change: Value| {
        let mut t = json!({"VaultID": vault, "CollateralAsset": issue("GME", &secp(2)), "LTVInitial": 50_000, "LTVMaintenance": 70_000, "LTVLiquidation": 80_000});
        for (name, v) in change.as_object().unwrap() {
            if v.is_null() {
                t.as_object_mut().unwrap().remove(name);
            } else {
                t[name] = v.clone();
            }
        }
        t
    };
    let oracle = |doc: u32| json!({"PriceOracle": {"Owner": secp(2).addr(), "OracleDocumentID": doc}});
    c.row("B1 no terms", k, json!({"VaultID": vault}), "");
    c.row("B2 terms", k, terms(json!({})), "");
    c.row("B3 no asset", k, terms(json!({"CollateralAsset": null})), "temMALFORMED");
    c.row("B4 nothing lent on it", k, terms(json!({"LTVInitial": 0})), "temMALFORMED");
    c.row("B5 called at once", k, terms(json!({"LTVMaintenance": 50_000})), "temMALFORMED");
    c.row("B6 sold before it is called", k, terms(json!({"LTVLiquidation": 70_000})), "temMALFORMED");
    c.row("B7 a bonus above 15%", k, terms(json!({"LiquidationBonus": 15_001})), "temMALFORMED");
    c.row("B8 a bonus of 15%", k, terms(json!({"LiquidationBonus": 15_000})), "");
    c.row("B9 a bonus the rest cannot pay", k, terms(json!({"LTVLiquidation": 90_000, "LiquidationBonus": 12_000})), "temMALFORMED");
    c.row("B10 prices", k, terms(json!({"PriceOracles": [oracle(1), oracle(2)], "PriceMaxAge": 60})), "");
    c.row("B11 prices of any age", k, terms(json!({"PriceOracles": [oracle(1)]})), "temMALFORMED");
    c.row("B12 prices of age 0", k, terms(json!({"PriceOracles": [oracle(1)], "PriceMaxAge": 0})), "temMALFORMED");
    c.row("B13 one source twice", k, terms(json!({"PriceOracles": [oracle(1), oracle(1)], "PriceMaxAge": 60})), "temMALFORMED");
    c.row("B14 six sources", k, terms(json!({"PriceOracles": (1..=6).map(oracle).collect::<Vec<_>>(), "PriceMaxAge": 60})), "temMALFORMED");
    c.row("B15 prices of a token", k, terms(json!({"CollateralAsset": {"mpt_issuance_id": h(&token_id(5, &secp(2)))}, "PriceOracles": [oracle(1)], "PriceMaxAge": 60})), "temMALFORMED");
    c.row("B16 a change to what stays", k, json!({"VaultID": vault, "LoanBrokerID": broker, "LTVInitial": 1}), "temINVALID");
    c.row("B17 a change of sources", k, json!({"VaultID": vault, "LoanBrokerID": broker, "PriceOracles": [oracle(3)], "PriceMaxAge": 60}), "");
    c.row("B18 a change of sources without their age", k, json!({"VaultID": vault, "LoanBrokerID": broker, "PriceOracles": [oracle(3)]}), "temINVALID");
    c.row("B19 an old mistake", k, terms(json!({"ManagementFeeRate": 10_001})), "temINVALID");
    // A borrower whose key the ledger crate does not know: its signature is checked where every signature is.
    let set = json!({"LoanBrokerID": broker, "Counterparty": slh(3).addr(), "PrincipalRequested": "5"});
    for (name, more, want) in [("B20 a post-quantum borrower", json!({}), ""), ("B21 collateral of nothing", json!({"CollateralAmount": "0"}), "temBAD_AMOUNT")] {
        let mut t = typed("LoanSet", &c.2, 2_000_000, set.clone());
        t.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let blob = cosigned(t, &c.2, "CounterpartySignature", CPT, &[(slh(3).id(), &slh(3))], false);
        let (verdict, prediction) = judged(&blob, &c.1);
        let want = if want.is_empty() && !verdict.starts_with("Invalid tem") { verdict } else { format!("Invalid {want}") };
        c.0.row(name, &blob, &c.1, (&want, &prediction));
    }
    let k = "LoanPay";
    let pay = |flags: u32, more: Value| {
        let mut p = json!({"LoanID": loan, "Amount": "5", "Flags": flags});
        p.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        p
    };
    let (late, add, take, sell) = (0x0004_0000, 0x0008_0000, 0x0010_0000, 0x0020_0000);
    c.row("L1 a payment", k, pay(0, json!({})), "");
    c.row("L2 more collateral", k, pay(add, json!({})), "");
    c.row("L3 in and out", k, pay(add | take, json!({})), "temINVALID_FLAG");
    c.row("L4 late, and more collateral", k, pay(late | add, json!({})), "temINVALID_FLAG");
    c.row("L5 sold, for at least", k, pay(sell, json!({"DeliverMin": "3"})), "");
    c.row("L6 at least, not sold", k, pay(0, json!({"DeliverMin": "3"})), "temMALFORMED");
    c.row("L7 sold, for at least nothing", k, pay(sell, json!({"DeliverMin": "0"})), "temBAD_AMOUNT");
    c.row("L8 nothing paid", k, pay(add, json!({"Amount": "0"})), "temBAD_AMOUNT");
    let k = "LoanManage";
    c.row("L9 a call for more", k, json!({"LoanID": loan, "Flags": 0x0008_0000}), "");
    c.row("L10 a call, and impaired", k, json!({"LoanID": loan, "Flags": 0x000A_0000}), "temINVALID_FLAG");
    c.row("L11 a lease taken back, leasing off", k, json!({"LoanID": loan, "Flags": 0x0010_0000}), "temINVALID_FLAG");
    amendments(&["fixCleanup3_4_0", "SingleAssetVault", "MPTokensV1", "LendingProtocol", "LendingProtocolV1_1"]);
    c.row("L12 terms, the amendment off", "LoanBrokerSet", terms(json!({})), "temDISABLED");
    c.row("L13 more collateral, the amendment off", "LoanPay", pay(add, json!({})), "temINVALID_FLAG");
    c.row("L14 a call, the amendment off", "LoanManage", json!({"LoanID": loan, "Flags": 0x0008_0000}), "temINVALID_FLAG");
    c.0.finish();
}

#[test]
fn a_pools_curve() {
    let _g = serial();
    start(&NEW);
    let mut c = Checks::new();
    let g = secp(2);
    let k = "AMMCreate";
    let pool = |more: Value| {
        let mut p = json!({"Amount": "1000000", "Amount2": iou("USD", &g, "5"), "TradingFee": 10});
        p.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        p
    };
    c.row("C1 plain", k, pool(json!({})), "");
    c.row("C2 one asset twice", k, json!({"Amount": "5", "Amount2": "6", "TradingFee": 1}), "temBAD_AMM_TOKENS");
    c.row("C3 a fee above 1%", k, pool(json!({"TradingFee": 1001})), "temBAD_FEE");
    c.row("C4 in ranges", k, pool(json!({"CurveType": 1, "FeeTier": 3})), "");
    c.row("C5 in ranges, no tier", k, pool(json!({"CurveType": 1})), "temMALFORMED");
    c.row("C6 in ranges, a tier nobody has", k, pool(json!({"CurveType": 1, "FeeTier": 4})), "temMALFORMED");
    c.row("C7 stable", k, pool(json!({"CurveType": 2, "Amplification": 5000})), "");
    c.row("C8 stable, too steep", k, pool(json!({"CurveType": 2, "Amplification": 5001})), "temMALFORMED");
    c.row("C9 in bins", k, pool(json!({"CurveType": 3, "BinStep": 25})), "");
    c.row("C10 in bins of a size nobody has", k, pool(json!({"CurveType": 3, "BinStep": 7})), "temMALFORMED");
    c.row("C11 in bins of no size", k, pool(json!({"CurveType": 3})), "temMALFORMED");
    c.row("C12 a curve that is off", k, pool(json!({"CurveType": 4})), "temDISABLED");
    c.row("C13 a curve nobody has", k, pool(json!({"CurveType": 5})), "temMALFORMED");
    c.row("C14 plain, with a tier", k, pool(json!({"FeeTier": 1})), "temMALFORMED");
    c.row("C15 a new curve does not hide an old mistake", k, pool(json!({"CurveType": 3, "BinStep": 25, "TradingFee": 1001})), "temBAD_FEE");
    let on = |flags: u32, more: Value| {
        let mut p = json!({"Asset": {"currency": "XRP"}, "Asset2": issue("USD", &g), "Flags": flags});
        p.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        p
    };
    let (lp, all, single, two) = (0x0001_0000, 0x0002_0000, 0x0008_0000, 0x0010_0000);
    let both = json!({"Amount": "5", "Amount2": iou("USD", &g, "5")});
    let and = |a: &Value, b: Value| {
        let mut a = a.clone();
        a.as_object_mut().unwrap().extend(b.as_object().unwrap().clone());
        a
    };
    let k = "AMMDeposit";
    c.row("C16 both", k, on(two, both.clone()), "");
    c.row("C17 no way chosen", k, on(0, both.clone()), "temMALFORMED");
    c.row("C18 into a range", k, on(two, and(&both, json!({"CurveType": 1, "TickLower": -10, "TickUpper": 10}))), "");
    c.row("C19 a range the wrong way round", k, on(two, and(&both, json!({"CurveType": 1, "TickLower": 10, "TickUpper": 10}))), "temMALFORMED");
    c.row("C20 beyond the last price", k, on(two, and(&both, json!({"CurveType": 1, "TickLower": -887_273, "TickUpper": 10}))), "temMALFORMED");
    c.row("C21 half a range", k, on(two, and(&both, json!({"CurveType": 1, "TickLower": -10}))), "temMALFORMED");
    c.row("C22 into a bin", k, on(two, and(&both, json!({"CurveType": 3, "BinID": 4}))), "");
    c.row("C23 into a bin, one asset", k, on(single, json!({"Amount": "5", "CurveType": 3, "BinID": 4})), "temMALFORMED");
    c.row("C24 into no bin", k, on(two, and(&both, json!({"CurveType": 3}))), "temMALFORMED");
    c.row("C25 a bin of a plain pool", k, on(two, and(&both, json!({"BinID": 4}))), "temMALFORMED");
    let k = "AMMWithdraw";
    c.row("C26 all", k, on(all, json!({})), "");
    c.row("C27 a position", k, on(all, json!({"CurveType": 1, "PositionID": h(&[5; 32])})), "");
    c.row("C28 no position", k, on(all, json!({"CurveType": 1})), "temMALFORMED");
    c.row("C29 some shares of a bin", k, on(0, json!({"CurveType": 3, "BinID": 4, "Shares": "5"})), "");
    c.row("C30 no shares of a bin", k, on(0, json!({"CurveType": 3, "BinID": 4, "Shares": "0"})), "temMALFORMED");
    c.row("C31 all of a bin, and some", k, on(all, json!({"CurveType": 3, "BinID": 4, "Shares": "5"})), "temMALFORMED");
    c.row("C32 some shares, no way chosen, plain", k, on(0, json!({"Shares": "5"})), "temMALFORMED");
    c.row("C33 for tokens it does not name", k, on(lp, json!({})), "temMALFORMED");
    let k = "AMMVote";
    c.row("C34 a vote", k, on(0, json!({"TradingFee": 5, "CurveType": 2, "Amplification": 100})), "");
    c.row("C35 a vote for 0", k, on(0, json!({"TradingFee": 5, "CurveType": 2, "Amplification": 0})), "temMALFORMED");
    amendments(&["fixCleanup3_4_0"]);
    c.row("C36 a curve, the amendment off", "AMMCreate", pool(json!({"CurveType": 0})), "temDISABLED");
    c.0.finish();
}

/// What the main network checks first, a type or two of each family.
#[test]
fn the_main_networks_first_checks() {
    let _g = serial();
    start(&[&NEW[..], &["Quantum", "QuantumFalcon", "Credentials", "PriceOracle", "TokenEscrow"]].concat());
    let mut c = Checks::new();
    let (a, b) = (secp(1).addr(), secp(2).addr());
    c.row("M1 to oneself", "Payment", json!({"Destination": a, "Amount": "5"}), "temREDUNDANT");
    c.row("M2 of nothing", "Payment", json!({"Destination": b, "Amount": "0"}), "temBAD_AMOUNT");
    c.row("M3 of some", "Payment", json!({"Destination": b, "Amount": "5"}), "");
    c.row("M4 a check to oneself", "CheckCreate", json!({"Destination": a, "SendMax": "5"}), "temREDUNDANT");
    c.row("M5 a line for XRP", "TrustSet", json!({"LimitAmount": "5"}), "temBAD_LIMIT");
    c.row("M6 a line", "TrustSet", json!({"LimitAmount": iou("USD", &secp(2), "5")}), "");
    c.row("M7 a token's fee above half", "NFTokenMint", json!({"NFTokenTaxon": 0, "TransferFee": 50_001, "Flags": 8}), "temBAD_NFTOKEN_TRANSFER_FEE");
    c.row("M8 an escrow for ever", "EscrowCreate", json!({"Destination": b, "Amount": "5"}), "temBAD_EXPIRATION");
    c.row("M9 an escrow", "EscrowCreate", json!({"Destination": b, "Amount": "5", "FinishAfter": NOW + 9}), "");
    c.row("M10 no tickets", "TicketCreate", json!({"TicketCount": 0}), "temINVALID_COUNT");
    c.row("M11 a rate below 1", "AccountSet", json!({"TransferRate": 5}), "temBAD_TRANSFER_RATE");
    c.row("M12 one account twice", "SignerListSet", json!({"SignerQuorum": 1, "SignerEntries": [
        {"SignerEntry": {"Account": b, "SignerWeight": 1}}, {"SignerEntry": {"Account": b, "SignerWeight": 1}}]}), "temBAD_SIGNER");
    c.row("M13 a credential of no type", "CredentialCreate", json!({"Subject": b, "CredentialType": ""}), "temMALFORMED");
    c.row("M14 taking back nothing", "Clawback", json!({"Amount": iou("USD", &secp(2), "0")}), "temBAD_AMOUNT");
    c.row("M15 an offer nobody made", "OfferCancel", json!({"OfferSequence": 0}), "temBAD_SEQUENCE");
    let channel = |key: &str| json!({"Destination": b, "Amount": "5", "SettleDelay": 60, "PublicKey": key});
    c.row("M16 a channel, a classic key", "PaymentChannelCreate", channel(&h(secp(1).pk())), "");
    c.row("M17 a channel, an ML-DSA-44 key", "PaymentChannelCreate", channel(&"07".repeat(1312)), "");
    c.0.row("M17b a check to nobody", &single(typed("CheckCreate", &c.2, 10, json!({"SendMax": "5"})), &c.2), &c.1, ("Invalid invalidTransaction", "none"));
    c.row("M18 a channel to oneself", "PaymentChannelCreate", json!({"Destination": a, "Amount": "5", "SettleDelay": 60, "PublicKey": h(secp(1).pk())}), "temDST_IS_SRC");
    c.0.finish();
}

/// Every transaction of the lab's records (the public lab repo's `privnet/drill-transactions-*.json`, gathered into one file
/// that `XRPL_LAB_RECORDS` names), without a ledger: none that xrpld took for a ledger is refused for good.
#[test]
fn what_xrpld_took_is_not_refused() {
    let Ok(path) = std::env::var("XRPL_LAB_RECORDS") else { return println!("XRPL_LAB_RECORDS is not set: nothing checked") };
    let _g = serial();
    let all: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let on: Vec<&str> = all["amendments"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    amendments(&on);
    context::set_network_id(24_199);
    use xrpl_node::pq;
    let algorithms = [pq::force_quantum_falcon, pq::force_quantum_uov, pq::force_quantum_mldsa65, pq::force_quantum_shrincs];
    algorithms.iter().for_each(|f| f(Some(true)));
    let (mut taken, mut wrong, mut refused, mut told) = (0, Vec::new(), 0, Vec::new());
    for r in all["rows"].as_array().unwrap() {
        let (xrpld, kind) = (r["xrpld"].as_str().unwrap(), r["kind"].as_str().unwrap_or_default());
        let blob = hex::decode(r["blob"].as_str().unwrap()).unwrap();
        let (ours, _, _) = xrpl_node::mempool::validate_transaction_with_state(&blob, &|_: &[u8; 32]| None);
        let ours = verdict(&ours);
        let name = format!("{} {} {kind}: xrpld {xrpld}, ours {ours}", r["run"].as_str().unwrap(), r["id"]);
        if xrpld.starts_with("tes") || xrpld.starts_with("tec") {
            taken += 1;
            // Only what a type's first checks say: these runs differ in amendments, ledgers and signers.
            // Confidential amounts have rules of their own, with and without lattices.
            let apart = kind.starts_with("Confidential") || kind == "QuantumRecover" || DEFS.decode(&blob).is_ok_and(|t| t.get("IssuerEncryptionKey").is_some());
            if ours.starts_with("Invalid tem") && !apart {
                wrong.push(name);
            }
        } else if xrpld.starts_with("tem") {
            refused += 1;
            if !ours.contains(xrpld) {
                told.push(name);
            }
        }
    }
    algorithms.iter().for_each(|f| f(None));
    done();
    println!("{taken} taken, {} refused here; {refused} refused, {} not told so here:\n{}", wrong.len(), told.len(), told.join("\n"));
    assert!(wrong.is_empty(), "{} refused here:\n{}", wrong.len(), wrong.join("\n"));
}

/// What the main network's own rules say of a transaction before a ledger does, on AlphaNet's ledger.
#[test]
fn what_the_ledger_will_say() {
    let _g = serial();
    start(&[&NEW[..], &["Credentials", "TokenEscrow", "fixTokenEscrowV1", "fixTokenEscrowV1_1", "Checks", "DepositAuth", "fixCleanup3_3_0"]].concat());
    let (a, b, g, new) = (secp(1), secp(2), secp(3), secp(9));
    let w = World::new()
        .root(&a.id(), 0, json!({"Balance": "100000000"}))
        .root(&b.id(), 0x0002_0000, json!({"Balance": "100000000"}))
        .root(&g.id(), 0x0080_0000, json!({"Balance": "100000000"}));
    let w = line(w, &a, &g, "USD", "10", 0);
    let mut t = Rows::default();
    let make = |kind: &str, extra: Value| single(typed(kind, &a, 10, extra), &a);
    let with = |mut e: Value| {
        for (k, v) in [("Issuer", json!(g.addr())), ("Currency", json!("USD")), ("OwnerNode", json!("0"))] {
            e[k] = v;
        }
        e
    };
    let pay = |to: &Key, amount: Value| make("Payment", json!({"Destination": to.addr(), "Amount": amount}));
    t.says("P1 to an account there is", &pay(&g, json!("5")), &w, "tesSUCCESS");
    t.says("P2 it wants a tag", &pay(&b, json!("5")), &w, "tecDST_TAG_NEEDED");
    t.says("P3 a new account", &pay(&new, json!("10000000")), &w, "tesSUCCESS");
    t.says("P4 a new account, too little", &pay(&new, json!("5")), &w, "tecNO_DST_INSUF_XRP");
    t.says("P5 more than there is", &pay(&g, json!("200000000")), &w, "tecUNFUNDED_PAYMENT");
    t.says("P6 a token given back", &pay(&g, iou("USD", &g, "5")), &w, "tesSUCCESS");
    let cancel = make("CheckCancel", json!({"CheckID": h(&[5; 32])}));
    t.says("P7 a check nobody wrote", &cancel, &w, "tecNO_ENTRY");
    t.says("P8 no such token", &make("MPTokenAuthorize", json!({"MPTokenIssuanceID": h(&token_id(5, &g))})), &w, "tecOBJECT_NOT_FOUND");
    t.says("P9 an account set", &make("AccountSet", json!({"SetFlag": 1})), &w, "tesSUCCESS");
    let poor = World::new().root(&a.id(), 0, json!({"Balance": "1500010", "OwnerCount": 2})).root(&g.id(), 0, json!({}));
    t.says("P10 no reserve for a third line", &make("TrustSet", json!({"LimitAmount": iou("USD", &g, "5")})), &poor, "tecNO_LINE_INSUF_RESERVE");
    t.says("P11 a line", &make("TrustSet", json!({"LimitAmount": iou("EUR", &g, "5")})), &w, "tesSUCCESS");
    let buy = |gets: Value, more: Value| {
        let mut o = json!({"TakerPays": iou("EUR", &g, "5"), "TakerGets": gets});
        o.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        make("OfferCreate", o)
    };
    t.says("P12 an offer of what one does not have", &buy(iou("GME", &g, "5"), json!({})), &w, "tecUNFUNDED_OFFER");
    t.says("P13 an offer: whom it meets is in the book", &buy(json!("5"), json!({})), &w, "unknown");
    t.says("P14 post only: not the main network's", &buy(json!("5"), json!({"Flags": 0x0040_0000})), &w, "unknown");
    let locked = put(w.clone(), index(b'J', &[&g.id(), &currency("USD")]), with(json!({"LedgerEntryType": "TokenIssuance", "Flags": 1})));
    t.says("P15 a token given back, the currency locked", &pay(&g, iou("USD", &g, "5")), &locked, "unknown");
    // An escrow of an issuer's dollars: allowed by the issuer, or (fixTokenEscrowV1_1) when nobody is left to say so.
    let lock = make("EscrowCreate", json!({"Destination": b.addr(), "DestinationTag": 1, "Amount": iou("USD", &g, "5"), "FinishAfter": NOW + 100, "CancelAfter": NOW + 200}));
    t.says("P16 the issuer did not allow it", &lock, &w, "tecNO_PERMISSION");
    let gone = w.clone().root(&g.id(), 0x0080_0000 | 0x0010_0000, json!({"Balance": "100000000"}));
    t.says("P17 the issuer signs no more", &lock, &gone, "tesSUCCESS");
    t.finish();
}

/// What a ledger refuses, for good or for now, for what is in it.
#[test]
fn what_the_ledger_refuses() {
    let _g = serial();
    start(&[&NEW[..], &["AMMClawback", "fixCleanup3_3_0", "SmartEscrow", "TokenEscrow", "PriceOracle", "fixNFTokenPageLinks"]].concat());
    let (a, b, g, new) = (secp(1), secp(2), secp(3), secp(9));
    let w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})).root(&g.id(), 0, json!({}));
    let w = line(line(w, &a, &g, "USD", "10", 0), &a, &g, "EUR", "10", 0);
    let make = |kind: &str, extra: Value| single(typed(kind, &a, 200_000, extra), &a);
    let mut t = Rows::default();
    let held = |code: &str| format!("Held {code}");
    t.bad("R1 a line to oneself", &make("TrustSet", json!({"LimitAmount": iou("USD", &a, "5")})), &w, "temDST_IS_SRC");
    t.bad("R2 allowed, where nobody must be", &make("TrustSet", json!({"LimitAmount": iou("USD", &g, "0"), "Flags": 0x0001_0000})), &w, "tefNO_AUTH_REQUIRED");
    let asks = w.clone().root(&a.id(), REQUIRE_AUTH, json!({}));
    t.says("R3 allowed, where one must be", &make("TrustSet", json!({"LimitAmount": iou("USD", &g, "0"), "Flags": 0x0001_0000})), &asks, "tesSUCCESS");
    let pair = |more: Value| {
        let mut p = json!({"Asset": {"currency": "XRP"}, "Asset2": issue("USD", &g)});
        p.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        p
    };
    for (n, kind, more) in [
        ("R4", "AMMWithdraw", json!({"Flags": 0x0002_0000})),
        ("R5", "AMMDeposit", json!({"Flags": 0x0008_0000, "Amount": "5"})),
        ("R6", "AMMVote", json!({"TradingFee": 5})),
        ("R7", "AMMBid", json!({})),
        ("R8", "AMMDelete", json!({})),
        ("R9", "AMMWithdraw", json!({"Flags": 0x0002_0000, "CurveType": 1, "PositionID": h(&[5; 32])})),
    ] {
        t.row(&format!("{n} {kind}, no such pool"), &make(kind, pair(more)), &w, (&held("terNO_AMM"), "none"));
    }
    let take = |from: &Key| make("Clawback", json!({"Amount": iou("USD", from, "5")}));
    t.row("R10 taken back from nobody", &take(&new), &w, (&held("terNO_ACCOUNT"), "none"));
    t.bad("R11 an offer not made yet", &make("OfferCancel", json!({"OfferSequence": 5})), &w, "temBAD_SEQUENCE");
    t.says("R12 one that may have been", &make("OfferCancel", json!({"OfferSequence": 4})), &w, "tesSUCCESS");
    let offer = |gets: Value| make("OfferCreate", json!({"TakerPays": iou("EUR", &g, "5"), "TakerGets": gets, "OfferSequence": 9}));
    t.bad("R13 in place of one not made yet", &offer(json!("5")), &w, "temBAD_SEQUENCE");
    t.says("R14 the same, of what one has not", &offer(iou("GME", &g, "5")), &w, "tecUNFUNDED_OFFER");
    let part = make("Payment", json!({"Destination": new.addr(), "Amount": "50000000", "SendMax": iou("USD", &g, "5"), "Flags": 0x0002_0000}));
    t.row("R15 a new account, in part", &part, &w, (&held("telNO_DST_PARTIAL"), "none"));
    let paths: Vec<Value> = (0..7).map(|_| json!([{"currency": "XRP"}])).collect();
    let many = make("Payment", json!({"Destination": b.addr(), "Amount": iou("EUR", &g, "5"), "SendMax": iou("USD", &g, "5"), "Paths": paths}));
    t.row("R16 seven paths", &many, &w, (&held("telBAD_PATH_COUNT"), "none"));
    let check = json!({"LedgerEntryType": "Check", "Flags": 0, "Account": b.addr(), "Destination": a.addr(), "SendMax": "500", "Sequence": 3,
                       "OwnerNode": "0", "DestinationNode": "0"});
    let with_check = put(w.clone(), [6; 32], check);
    let cash = |amount: Value| make("CheckCash", json!({"CheckID": h(&[6; 32]), "Amount": amount}));
    t.bad("R17 a check cashed in dollars", &cash(iou("USD", &g, "5")), &with_check, "temMALFORMED");
    t.says("R18 for more than it says", &cash(json!("501")), &with_check, "tecPATH_PARTIAL");
    let price = |quote: &str, scale: u32| json!({"PriceData": {"BaseAsset": "XRP", "QuoteAsset": quote, "AssetPrice": "740", "Scale": scale}});
    let feed = |series: Vec<Value>, more: Value| {
        let mut o = json!({"OracleDocumentID": 1, "LastUpdateTime": NOW + 946_684_800, "PriceDataSeries": series});
        o.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        make("OracleSet", o)
    };
    let named = json!({"Provider": "61", "AssetClass": "62"});
    t.says("R19 a price", &feed(vec![price("USD", 3)], named.clone()), &w, "tesSUCCESS");
    t.bad("R20 XRP in XRP", &feed(vec![price("XRP", 3)], named.clone()), &w, "temMALFORMED");
    t.bad("R21 one pair twice", &feed(vec![price("USD", 3), price("USD", 3)], named.clone()), &w, "temMALFORMED");
    t.bad("R22 twenty-one digits", &feed(vec![price("USD", 21)], named), &w, "temMALFORMED");
    t.bad("R23 a new one of nobody's", &feed(vec![price("USD", 3)], json!({})), &w, "temMALFORMED");
    t.bad("R24 a repair there is not", &make("LedgerStateFix", json!({"LedgerFixType": 9})), &w, "tefINVALID_LEDGER_FIX_TYPE");
    t.bad("R25 a repair of nobody's", &make("LedgerStateFix", json!({"LedgerFixType": 1})), &w, "temINVALID");
    let escrow = json!({"LedgerEntryType": "Escrow", "Flags": 0, "Account": a.addr(), "Destination": b.addr(), "Amount": "5", "FinishAfter": 5, "OwnerNode": "0"});
    let with_escrow = put(w.clone(), xrpl_ledger::ledger::keylet::escrow_key(&a.id(), 3).0, escrow);
    let finish = |more: Value| {
        let mut f = json!({"Owner": a.addr(), "OfferSequence": 3});
        f.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        make("EscrowFinish", f)
    };
    t.bad("R26 fuel for an escrow without code", &finish(json!({"Gas": 5})), &with_escrow, "tefNO_BYTECODE");
    let pool = make("AMMCreate", json!({"Amount": "50000000", "Amount2": iou("USD", &g, "5"), "TradingFee": 1}));
    t.row("R27 a pool of dollars that do not ripple", &pool, &w, (&held("terNO_RIPPLE"), "none"));
    t.finish();
}

/// Where a type costs more than the usual: a drop short is held, as xrpld answers `telINSUF_FEE_P`.
#[test]
fn what_code_and_fuel_cost() {
    let _g = serial();
    start(&[&NEW[..], &["SmartEscrow", "TokenEscrow"]].concat());
    let (a, b) = (secp(1), secp(2));
    let w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({}));
    let escrow = json!({"LedgerEntryType": "Escrow", "Flags": 0, "Account": a.addr(), "Destination": b.addr(), "Amount": "5", "Bytecode": "00",
                        "FinishAfter": 5, "CancelAfter": NOW + 9, "OwnerNode": "0"});
    let w = put(w, xrpl_ledger::ledger::keylet::escrow_key(&a.id(), 3).0, escrow);
    let mut t = Rows::default();
    let short = ("Held telINSUF_FEE_P", "none");
    // Ten base fees, and 5 drops for each of 100 bytes.
    let make = |fee: u64| {
        let e = json!({"Destination": b.addr(), "Amount": "5", "FinishAfter": NOW + 5, "CancelAfter": NOW + 9, "Bytecode": "00".repeat(100)});
        single(typed("EscrowCreate", &a, fee, e), &a)
    };
    t.row("F1 code, a drop short", &make(599), &w, short);
    t.row("F2 code", &make(600), &w, ("Valid", "unknown"));
    // A drop for each unit where the validators voted nothing else, and the base fee.
    let finish = |fee: u64| single(typed("EscrowFinish", &a, fee, json!({"Owner": a.addr(), "OfferSequence": 3, "Gas": 1000})), &a);
    t.row("F3 fuel, a drop short", &finish(1009), &w, short);
    let (verdict, _) = judged(&finish(1010), &w);
    assert_eq!(verdict, "Valid", "F4 fuel");
    // A base fee for each five instalments an amount pays: a hundred of 10 drops, twenty base fees.
    let id = |b: u8| h(&[b; 32]);
    let loan = json!({"LedgerEntryType": "Loan", "Flags": 0, "LoanBrokerID": id(8), "Borrower": a.addr(), "PaymentRemaining": 200, "LoanSequence": 1,
                      "PeriodicPayment": "10", "NextPaymentDueDate": NOW + 100, "OwnerNode": "0", "LoanBrokerNode": "0"});
    let broker = json!({"LedgerEntryType": "LoanBroker", "Flags": 0, "VaultID": id(7), "Owner": b.addr(), "Account": addr(&[0x88; 20]), "Sequence": 1,
                        "LoanSequence": 2, "OwnerNode": "0", "VaultNode": "0"});
    let vault = json!({"LedgerEntryType": "Vault", "Flags": 0, "Owner": b.addr(), "Account": addr(&[0x77; 20]), "Sequence": 1, "Asset": {"currency": "XRP"},
                       "ShareMPTID": h(&[0x77; 24]), "OwnerNode": "0"});
    let w = put(put(put(w, [9; 32], loan), [8; 32], broker), [7; 32], vault);
    let pay = |fee: u64, amount: &str| single(typed("LoanPay", &a, fee, json!({"LoanID": id(9), "Amount": amount})), &a);
    t.row("F5 a hundred instalments, a drop short", &pay(199, "1000"), &w, short);
    t.row("F6 a hundred instalments", &pay(200, "1000"), &w, ("Valid", "none"));
    t.row("F7 five of them", &pay(10, "50"), &w, ("Valid", "none"));
    t.finish();
}
