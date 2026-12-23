//! Feature `pq`, AlphaNet's profile: the rules of the ten types of PerpetualFutures (231 to 240) as AlphaNet's build `c755b98`
//! has them, and what they predict. `docs/post-quantum/alphanet-own-rules-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_own_perps -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::own::*;
use authority_world::*;
use serde_json::{json, Value};
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::set_parent_close_time;

const EX: [u8; 32] = [7; 32];
const MARKET: [u8; 32] = [8; 32];
const POOL: [u8; 20] = [0x51; 20];
const NO: &str = "tecNO_PERMISSION";
const BAD: &str = "temMALFORMED";
const NONE: &str = "tecNO_ENTRY";
const OK: &str = "tesSUCCESS";

fn with(mut e: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().unwrap() {
        e[k] = v.clone();
    }
    e
}

/// The exchange's owner `o`, a trader `a`, another `b`, a stranger `x`, an issuer of dollars `g`.
fn cast(n: u8) -> ([Key; 5], World) {
    start(&["PerpetualFutures", "PermissionedDomains", "LendingProtocolV1_1", "LendingProtocolV1_2"]);
    let k = [secp(n), secp(n + 1), secp(n + 2), secp(n + 3), secp(n + 4)];
    let mut w = World::new().root(&POOL, 0, json!({"PerpExchangeID": h(&EX), "Balance": "900"}));
    for who in &k[..4] {
        w = w.root(&who.id(), 0, json!({}));
    }
    w = w.root(&k[4].id(), DEFAULT_RIPPLE, json!({}));
    (k, w)
}

fn exchange(w: World, o: &Key, extra: Value) -> World {
    put(w, EX, with(json!({"LedgerEntryType": "PerpExchange", "Flags": 0, "Owner": o.addr(), "Sequence": 3, "Account": addr(&POOL),
        "Asset": {"currency": "XRP"}, "Scale": 0, "MakerFee": 10, "TakerFee": 20, "OwnerFeeShare": 30, "BuilderFeeMax": 40, "CoverRateMinimum": 50,
        "LiquidationPenalty": 60, "LiquidationChunkMin": "1", "AssetsTotal": "0", "CoverAvailable": "100", "OwnerFees": "10", "BadDebt": "0",
        "OpenInterestNotional": "0", "MarketCount": 0, "MarginAccountCount": 0, "OwnerNode": "0"}), extra))
}

fn tiers(t: &[(&str, u32, u32)]) -> Value {
    json!(t.iter().map(|(n, i, m)| json!({"MarginTier": {"NotionalMax": n, "InitialMarginRate": i, "MaintenanceMarginRate": m}})).collect::<Vec<_>>())
}

fn market(w: World, extra: Value) -> World {
    put(w, MARKET, with(json!({"LedgerEntryType": "PerpMarket", "Flags": 0, "ExchangeID": h(&EX), "BaseAsset": "BTC", "QuoteAsset": "USD",
        "MarginTiers": tiers(&[("100", 200, 100)]), "OpenInterestMax": "50", "OrderPriceBand": 70, "OrderCount": 0, "OwnerNode": "0"}), extra))
}

fn margin_key(k: &Key) -> [u8; 32] {
    index(b'4', &[&k.id(), &EX])
}

fn margin(w: World, k: &Key) -> World {
    put(w, margin_key(k), json!({"LedgerEntryType": "MarginAccount", "Flags": 0, "Account": k.addr(), "ExchangeID": h(&EX), "Cash": "5", "OwnerNode": "0"}))
}

fn send(kind: &str, k: &Key, f: Value) -> Vec<u8> {
    single(typed(kind, k, 100, f), k)
}

/// PerpExchangeSet and PerpExchangeDelete.
#[test]
fn an_exchange() {
    let _g = serial();
    let ([o, a, _, x, g], w) = cast(1);
    let set = |k: &Key, f: Value| send("PerpExchangeSet", k, f);
    let new = |f: Value| set(&o, with(json!({"Asset": {"currency": "XRP"}, "LiquidationPenalty": 60, "LiquidationChunkMin": "1"}), f));
    let mut t = Rows::default();
    t.says("E1 a new one", &new(json!({})), &w, OK);
    for (n, f, v) in [("E2 no asset", "Asset", ()), ("E3 no penalty", "LiquidationPenalty", ()), ("E4 no chunk", "LiquidationChunkMin", ())] {
        let () = v;
        let mut tx = json!({"Asset": {"currency": "XRP"}, "LiquidationPenalty": 60, "LiquidationChunkMin": "1"});
        tx.as_object_mut().unwrap().remove(f);
        t.bad(n, &set(&o, tx), &w, BAD);
    }
    for (f, most) in [("MakerFee", 10_000u32), ("TakerFee", 10_000), ("BuilderFeeMax", 10_000), ("OwnerFeeShare", 100_000), ("CoverRateMinimum", 100_000)] {
        t.says(&format!("E5 the most of {f}"), &new(json!({f: most})), &w, OK);
        t.bad(&format!("E6 one more of {f}"), &new(json!({f: most + 1})), &w, BAD);
    }
    t.bad("E7 a chunk of nothing", &new(json!({"LiquidationChunkMin": "0"})), &w, BAD);
    t.bad("E8 a reward below nothing", &new(json!({"LiquidationRewardMin": "-1"})), &w, BAD);
    t.bad("E9 a domain of zeros", &new(json!({"DomainID": h(&[0; 32])})), &w, BAD);
    t.says("E10 a domain there is not", &new(json!({"DomainID": h(&[3; 32])})), &w, NONE);
    t.bad("E11 257 bytes of data", &new(json!({"Data": "AB".repeat(257)})), &w, BAD);
    t.bad("E12 a scale, in XRP", &new(json!({"Scale": 1})), &w, BAD);
    let usd = |f: Value| new(with(json!({"Asset": issue("USD", &g)}), f));
    t.says("E13 a scale of 10, in dollars", &usd(json!({"Scale": 10})), &w, OK);
    t.bad("E14 of 11", &usd(json!({"Scale": 11})), &w, BAD);
    t.says("E15 dollars, frozen", &usd(json!({})), &w.clone().root(&g.id(), GLOBAL_FREEZE | DEFAULT_RIPPLE, json!({})), "tecFROZEN");
    t.says("E16 dollars of a pseudo-account", &usd(json!({})), &w.clone().root(&g.id(), DEFAULT_RIPPLE, json!({"VaultID": h(&[1; 32])})), "tecWRONG_ASSET");
    t.row("E17 dollars whose issuer does not ripple", &usd(json!({})), &w.clone().root(&g.id(), 0, json!({})), ("Held terNO_RIPPLE", "none"));
    let id = token_id(4, &g);
    let mpt = new(json!({"Asset": {"mpt_issuance_id": h(&id)}}));
    t.says("E18 a token that is not to be moved", &mpt, &issuance(w.clone(), &id, 0, json!({})), NO);
    t.says("E19 one that is", &mpt, &issuance(w.clone(), &id, 0x20, json!({})), OK);
    let has = |d: u64| w.clone().root(&o.id(), 0, json!({"Balance": d.to_string()}));
    t.says("E20 its reserve, two entries", &new(json!({})), &has(1_400_000), OK);
    t.says("E21 a drop less", &new(json!({})), &has(1_399_999), "tecINSUFFICIENT_RESERVE");

    let there = exchange(w.clone(), &o, json!({}));
    let change = |k: &Key, f: Value| set(k, with(json!({"ExchangeID": h(&EX)}), f));
    t.says("E22 a lower fee", &change(&o, json!({"MakerFee": 10})), &there, OK);
    t.says("E23 a higher one", &change(&o, json!({"MakerFee": 11})), &there, NO);
    t.says("E24 a higher penalty", &change(&o, json!({"LiquidationPenalty": 61})), &there, OK);
    t.says("E25 a lower one", &change(&o, json!({"LiquidationPenalty": 59})), &there, NO);
    t.bad("E26 another asset", &change(&o, json!({"Asset": {"currency": "XRP"}})), &there, BAD);
    t.says("E27 by another", &change(&x, json!({})), &there, NO);
    t.says("E28 there is none", &change(&o, json!({})), &w, NONE);
    t.bad("E29 zeros", &set(&o, json!({"ExchangeID": h(&[0; 32])})), &there, BAD);

    let gone = |k: &Key| send("PerpExchangeDelete", k, json!({"ExchangeID": h(&EX)}));
    t.says("D1 deleted", &gone(&o), &there, OK);
    t.says("D2 by another", &gone(&a), &there, NO);
    for f in ["MarketCount", "MarginAccountCount"] {
        t.says(&format!("D3 {f} 1"), &gone(&o), &exchange(w.clone(), &o, json!({f: 1})), "tecHAS_OBLIGATIONS");
    }
    t.says("D4 a debt", &gone(&o), &exchange(w.clone(), &o, json!({"BadDebt": "1"})), "tecHAS_OBLIGATIONS");
    t.says("D5 there is none", &gone(&o), &w, NONE);
    t.finish();
}

/// PerpMarketSet and PerpMarketDelete.
#[test]
fn a_market() {
    let _g = serial();
    let ([o, a, ..], w) = cast(11);
    let ex = exchange(w.clone(), &o, json!({}));
    let oracle = |n: u32| json!({"IndexOracle": {"Owner": a.addr(), "OracleDocumentID": n}});
    let base = json!({"ExchangeID": h(&EX), "BaseAsset": "BTC", "QuoteAsset": "USD", "IndexOracles": [oracle(1)], "IndexMaxLedgers": 5, "PriceTick": "0.1",
        "LotSize": "1", "MarginTiers": tiers(&[("100", 200, 100), ("200", 300, 150)]), "OpenInterestMax": "50", "OrderPriceBand": 70});
    let set = |k: &Key, f: Value| send("PerpMarketSet", k, f);
    let new = |f: Value| set(&o, with(base.clone(), f));
    let mut t = Rows::default();
    // What its oracles say decides the rest.
    t.says("M1 a new one", &new(json!({})), &ex, "unknown");
    for f in ["IndexOracles", "PriceTick", "MarginTiers", "OrderPriceBand", "QuoteAsset"] {
        let mut tx = base.clone();
        tx.as_object_mut().unwrap().remove(f);
        t.bad(&format!("M2 no {f}"), &set(&o, tx), &ex, BAD);
    }
    t.bad("M3 dollars in dollars", &new(json!({"BaseAsset": "USD"})), &ex, BAD);
    t.bad("M4 six oracles", &new(json!({"IndexOracles": (1..7).map(oracle).collect::<Vec<_>>()})), &ex, BAD);
    t.bad("M5 one twice", &new(json!({"IndexOracles": [oracle(1), oracle(1)]})), &ex, BAD);
    t.bad("M6 settled as it is made", &new(json!({"Flags": 0x0001_0000})), &ex, BAD);
    for (n, list) in [("M7 four tiers", vec![("1", 20, 10), ("2", 30, 15), ("3", 40, 20), ("4", 50, 25)]), ("M8 initial no more than maintenance", vec![("1", 10, 10)]),
                      ("M9 not rising", vec![("2", 20, 10), ("2", 30, 15)]), ("M10 of nothing", vec![("0", 20, 10)]), ("M11 above the whole", vec![("1", 100_001, 10)])] {
        t.bad(n, &new(json!({"MarginTiers": tiers(&list)})), &ex, BAD);
    }
    t.bad("M12 a tick of nothing", &new(json!({"PriceTick": "0"})), &ex, BAD);
    t.bad("M13 a band above the whole", &new(json!({"OrderPriceBand": 100_001})), &ex, BAD);
    t.says("M14 by another", &set(&a, base.clone()), &ex, NO);
    t.says("M15 there is no exchange", &new(json!({})), &w, NONE);
    let key = index(b'3', &[&EX, &currency("BTC"), &currency("USD")]);
    t.says("M16 there is one", &new(json!({})), &put(ex.clone(), key, json!({"LedgerEntryType": "PerpMarket", "Flags": 0})), "tecDUPLICATE");
    t.says("M17 the exchange has 64", &new(json!({})), &exchange(w.clone(), &o, json!({"MarketCount": 64})), "tecPERP_MARKET_LIMIT");

    let there = market(ex.clone(), json!({}));
    let change = |k: &Key, f: Value| set(k, with(json!({"MarketID": h(&MARKET)}), f));
    t.says("U1 a lower cap", &change(&o, json!({"OpenInterestMax": "50"})), &there, OK);
    t.says("U2 a higher one", &change(&o, json!({"OpenInterestMax": "51"})), &there, NO);
    t.says("U3 a wider band", &change(&o, json!({"OrderPriceBand": 71})), &there, NO);
    t.says("U4 tighter tiers", &change(&o, json!({"MarginTiers": tiers(&[("99", 201, 101)])})), &there, OK);
    t.says("U5 looser ones", &change(&o, json!({"MarginTiers": tiers(&[("101", 201, 101)])})), &there, NO);
    t.says("U6 one tier more", &change(&o, json!({"MarginTiers": tiers(&[("99", 201, 101), ("199", 301, 151)])})), &there, NO);
    t.bad("U7 another tick", &change(&o, json!({"PriceTick": "1"})), &there, BAD);
    t.says("U8 settled", &change(&o, json!({"Flags": 0x0001_0000})), &there, "unknown");
    t.says("U9 there is none", &change(&o, json!({})), &ex, NONE);

    let gone = |k: &Key| send("PerpMarketDelete", k, json!({"MarketID": h(&MARKET)}));
    t.says("G1 deleted", &gone(&o), &there, OK);
    t.says("G2 by another", &gone(&a), &there, NO);
    t.says("G3 an order is there", &gone(&o), &market(ex.clone(), json!({"OrderCount": 1})), "tecHAS_OBLIGATIONS");
    t.says("G4 a position is", &gone(&o), &market(ex, json!({"OpenInterestLong": "1"})), "tecHAS_OBLIGATIONS");
    t.finish();
}

/// MarginDeposit and MarginWithdraw.
#[test]
fn a_margin() {
    let _g = serial();
    let ([o, a, b, _, g], w) = cast(21);
    let ex = exchange(w.clone(), &o, json!({}));
    let (cover, fees, close) = (0x0001_0000, 0x0002_0000, 0x0004_0000);
    let pay = |k: &Key, v: Value, flags: u32| send("MarginDeposit", k, json!({"ExchangeID": h(&EX), "Amount": v, "Flags": flags}));
    let mut t = Rows::default();
    t.says("P1 5 drops", &pay(&a, json!("5"), 0), &ex, OK);
    t.bad("P2 none", &pay(&a, json!("0"), 0), &ex, "temBAD_AMOUNT");
    t.says("P3 dollars", &pay(&a, iou("USD", &g, "1"), 0), &ex, "tecWRONG_ASSET");
    t.says("P4 there is no exchange", &pay(&a, json!("5"), 0), &w, NONE);
    t.says("P5 its cover, by its owner", &pay(&o, json!("5"), cover), &ex, OK);
    t.says("P6 by another", &pay(&a, json!("5"), cover), &ex, NO);
    // 1,000,000,000 drops; 1,200,000 stay with one entry more, and the fee is 100.
    t.says("P7 all above the reserve", &pay(&a, json!("998799900"), 0), &ex, OK);
    t.says("P8 a drop more", &pay(&a, json!("998799901"), 0), &ex, "tecINSUFFICIENT_FUNDS");
    t.says("P9 the reserve of an entry", &pay(&a, json!("5"), 0), &ex.clone().root(&a.id(), 0, json!({"Balance": "1199999"})), "tecINSUFFICIENT_RESERVE");
    // Kept to those a domain knows.
    let domain = [3; 32];
    let closed = |w: World| put(exchange(w, &o, json!({"DomainID": h(&domain)})), domain, json!({"LedgerEntryType": "PermissionedDomain", "Flags": 0, "Owner": o.addr(),
        "Sequence": 3, "AcceptedCredentials": [{"Credential": {"Issuer": g.addr(), "CredentialType": "AB"}}], "OwnerNode": "0"}));
    let known = |flags: u32| {
        put(closed(w.clone()), keylet::credential_key(&a.id(), &g.id(), &[0xAB]).0, json!({"LedgerEntryType": "Credential", "Flags": flags, "Subject": a.addr(),
            "Issuer": g.addr(), "CredentialType": "AB", "IssuerNode": "0", "SubjectNode": "0"}))
    };
    t.says("P10 a stranger to its domain", &pay(&a, json!("5"), 0), &closed(w.clone()), "tecNO_AUTH");
    t.says("P11 one with its credential", &pay(&a, json!("5"), 0), &known(0x0001_0000), OK);
    t.says("P12 one that has not accepted it", &pay(&a, json!("5"), 0), &known(0), "tecNO_AUTH");
    t.says("P13 the domain's owner", &pay(&o, json!("5"), 0), &closed(w.clone()), OK);

    let rich = margin(ex.clone(), &a);
    let take = |k: &Key, v: &str, flags: u32| send("MarginWithdraw", k, json!({"ExchangeID": h(&EX), "Amount": v, "Flags": flags}));
    t.says("W1 5 drops", &take(&a, "5", 0), &rich, "unknown");
    t.says("W2 by who has no margin", &take(&b, "5", 0), &rich, NONE);
    t.bad("W3 none", &take(&a, "0", 0), &rich, "temBAD_AMOUNT");
    t.says("W4 none, closing it", &take(&a, "0", close), &rich, "unknown");
    t.bad("W5 two flags", &take(&o, "5", cover | fees), &rich, "temINVALID_FLAG");
    t.says("W6 100 of its cover's 100", &take(&o, "100", cover), &rich, OK);
    t.says("W7 101", &take(&o, "101", cover), &rich, "tecINSUFFICIENT_FUNDS");
    t.says("W8 its owner's fees", &take(&o, "10", fees), &rich, OK);
    t.says("W9 by another", &take(&a, "10", fees), &rich, NO);
    // 50 of 100,000 of 100,000 at risk: 50 must stay.
    let risk = exchange(w.clone(), &o, json!({"OpenInterestNotional": "100000"}));
    t.says("W10 50, 50 must stay", &take(&o, "50", cover), &risk, OK);
    t.says("W11 51", &take(&o, "51", cover), &risk, "tecPERP_INSUFFICIENT_COVER");
    t.says("W12 with a debt", &take(&o, "1", cover), &exchange(w.clone(), &o, json!({"BadDebt": "1"})), "tecPERP_INSUFFICIENT_COVER");
    let to = |id: &[u8; 20]| send("MarginWithdraw", &a, json!({"ExchangeID": h(&EX), "Amount": "5", "Destination": addr(id)}));
    t.bad("W13 to the zero account", &to(&[0; 20]), &rich, BAD);
    t.says("W14 to the exchange's own account", &to(&POOL), &rich, "tecPSEUDO_ACCOUNT");
    t.finish();
}

/// PerpOrderCreate, PerpOrderCancel, PerpLiquidate and PerpRefresh.
#[test]
fn an_order() {
    let _g = serial();
    let ([o, a, b, x, _], w) = cast(31);
    let base = market(exchange(w.clone(), &o, json!({})), json!({}));
    let ready = margin(margin(base.clone(), &a), &b);
    let order = |k: &Key, f: Value| send("PerpOrderCreate", k, with(json!({"MarketID": h(&MARKET), "LimitPrice": "10", "Size": "1"}), f));
    let mut t = Rows::default();
    t.says("O1 an order", &order(&a, json!({})), &ready, "unknown");
    t.bad("O2 at nothing", &order(&a, json!({"LimitPrice": "0"})), &ready, BAD);
    t.bad("O3 of nothing", &order(&a, json!({"Size": "0"})), &ready, BAD);
    t.says("O4 a price of 16 digits", &order(&a, json!({"LimitPrice": "1234567890123456"})), &ready, "unknown");
    t.bad("O5 of 17", &order(&a, json!({"LimitPrice": "12345678901234567"})), &ready, BAD);
    t.bad("O6 only posted, and at once", &order(&a, json!({"Flags": 0x0012_0000})), &ready, "temINVALID_FLAG");
    t.bad("O7 in place of order 0", &order(&a, json!({"OfferSequence": 0})), &ready, "temBAD_SEQUENCE");
    t.bad("O8 it ends at 0", &order(&a, json!({"Expiration": 0})), &ready, "temBAD_EXPIRATION");
    t.bad("O9 a builder without a fee", &order(&a, json!({"Builder": b.addr()})), &ready, BAD);
    t.says("O10 with one", &order(&a, json!({"Builder": b.addr(), "BuilderFee": 40})), &ready, "unknown");
    t.says("O11 above the exchange's most", &order(&a, json!({"Builder": b.addr(), "BuilderFee": 41})), &ready, NO);
    t.says("O12 a builder without a margin", &order(&a, json!({"Builder": x.addr(), "BuilderFee": 1})), &ready, NONE);
    t.says("O13 there is no market", &order(&a, json!({})), &margin(w.clone(), &a), NONE);
    t.says("O14 by who has no margin", &order(&x, json!({})), &ready, NONE);
    t.says("O15 it has ended", &order(&a, json!({"Expiration": NOW})), &ready, "tecEXPIRED");

    let placed = |f: Value| {
        put(ready.clone(), index(b'6', &[&a.id(), &9u32.to_be_bytes()]), with(json!({"LedgerEntryType": "PerpOrder", "Flags": 0, "Account": a.addr(), "Sequence": 9,
            "MarketID": h(&MARKET), "LimitPrice": "1", "Size": "1", "OwnerNode": "0"}), f))
    };
    let cancel = |k: &Key, f: Value| send("PerpOrderCancel", k, with(json!({"OfferSequence": 9}), f));
    let his = json!({"Owner": a.addr()});
    t.says("C1 its own", &cancel(&a, json!({})), &placed(json!({})), OK);
    t.bad("C2 order 0", &cancel(&a, json!({"OfferSequence": 0})), &placed(json!({})), "temBAD_SEQUENCE");
    t.says("C3 another's", &cancel(&b, his.clone()), &placed(json!({})), NO);
    t.says("C4 another's that has ended", &cancel(&b, his.clone()), &placed(json!({"Expiration": NOW})), OK);
    let settled = market(placed(json!({})), json!({"MarketStatus": 2}));
    t.says("C5 another's in a settled market", &cancel(&b, his), &settled, OK);
    t.says("C6 there is none", &cancel(&b, json!({})), &placed(json!({})), NONE);

    let hold = |w: World, size: &str| {
        put(w, index(b'5', &[&margin_key(&a), &MARKET]), json!({"LedgerEntryType": "MarginPosition", "Flags": 0, "MarginAccountID": h(&margin_key(&a)),
            "MarketID": h(&MARKET), "Size": size, "OwnerNode": "0"}))
    };
    let (book, over) = (0x0001_0000, 0x0002_0000);
    let force = |k: &Key, flags: u32, f: Value| {
        send("PerpLiquidate", k, with(json!({"MarginAccountID": h(&margin_key(&a)), "MarketID": h(&MARKET), "Flags": flags}), f))
    };
    let long = hold(ready.clone(), "3");
    t.says("L1 to the book", &force(&b, book, json!({})), &long, "unknown");
    t.bad("L2 no flag", &force(&b, 0, json!({})), &long, "temINVALID_FLAG");
    t.bad("L3 both", &force(&b, book | over, json!({})), &long, "temINVALID_FLAG");
    t.bad("L4 of nothing", &force(&b, book, json!({"Size": "0"})), &long, BAD);
    t.says("L5 by who has no margin", &force(&x, book, json!({})), &long, NONE);
    t.says("L6 it holds none", &force(&b, book, json!({})), &hold(ready.clone(), "0"), NONE);
    t.says("L7 there is no position", &force(&b, book, json!({})), &ready, NONE);
    t.says("L8 one's own taken over", &force(&a, over, json!({})), &long, NO);
    t.says("L9 another's", &force(&b, over, json!({})), &long, "unknown");

    let fresh = |f: Value| send("PerpRefresh", &x, f);
    t.says("R1 a market", &fresh(json!({"MarketID": h(&MARKET)})), &ready, "unknown");
    t.bad("R2 nothing named", &fresh(json!({})), &ready, BAD);
    t.bad("R3 zeros", &fresh(json!({"MarketID": h(&[0; 32])})), &ready, BAD);
    t.bad("R4 settled without a market", &fresh(json!({"MarginAccountID": h(&margin_key(&a)), "Flags": 0x0001_0000})), &ready, BAD);
    t.says("R5 no such market", &fresh(json!({"MarketID": h(&[9; 32])})), &ready, NONE);
    t.says("R6 no such margin", &fresh(json!({"MarginAccountID": h(&[9; 32])})), &ready, NONE);
    set_parent_close_time(None);
    t.says("O16 an end, the time not known", &order(&a, json!({"Expiration": NOW})), &ready, "unknown");
    t.finish();
}
