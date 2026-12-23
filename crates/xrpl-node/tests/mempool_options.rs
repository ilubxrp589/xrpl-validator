//! Feature `pq`, AlphaNet's profile: the rules of OptionPairCreate, OptionCreate and OptionSettle (250 to 252, amendment
//! `Options`) as AlphaNet's build `c755b98` has them, and what they predict. The rules and the drill:
//! `docs/post-quantum/alphanet-own-rules-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_options -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::own::*;
use authority_world::*;
use serde_json::{json, Value};
use xrpl_core::crypto::signing::sha512_half;
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::{context, note_in_flight, set_in_flight, set_parent_close_time};

const PUT: u32 = 0x0001_0000;
const MARKET: u32 = 0x0002_0000;
const SELL: u32 = 0x0008_0000;
const EXPIRE: u32 = 0x0001_0000;
const CLOSE: u32 = 0x0002_0000;
const EXERCISE: u32 = 0x0004_0000;

fn begin() {
    start(&["Options"]);
}

/// `keylet::optionPair`: the two issues in order, each by its currency and then its issuer, hashed issuer first.
fn pair_key(a: (&str, &Key), b: (&str, &Key)) -> [u8; 32] {
    let of = |(code, k): (&str, &Key)| (currency(code), if code == "XRP" { [0; 20] } else { k.id() });
    let (x, y) = (of(a), of(b));
    let (lo, hi) = if x <= y { (x, y) } else { (y, x) };
    sha512_half(&[&[0x00, b'#'][..], &lo.1, &lo.0, &hi.1, &hi.0].concat())
}

fn pair(w: World, a: (&str, &Key), b: (&str, &Key)) -> World {
    put(w, pair_key(a, b), json!({"LedgerEntryType": "OptionPair", "Account": addr(&[0x50; 20]), "Asset": issue(a.0, a.1),
                                  "Asset2": issue(b.0, b.1), "OwnerNode": "0", "Flags": 0}))
}

/// OptionPairCreate: what it refuses, a pair there is already in either order, and what it costs.
#[test]
fn a_pair_of_assets() {
    let _g = serial();
    begin();
    let (a, g) = (secp(1), secp(2));
    let w = World::new().root(&a.id(), 0, json!({})).root(&g.id(), 0, json!({}));
    let make = |x: Value, y: Value, fee: u64| single(typed("OptionPairCreate", &a, fee, json!({"Asset": x, "Asset2": y})), &a);
    let (gme, usd, xrp) = (issue("GME", &g), issue("USD", &g), json!({"currency": "XRP"}));
    // The three letters XRP as an issued currency's code.
    let fake = json!({"currency": "0000000000000000000000005852500000000000", "issuer": g.addr()});
    let mut t = Rows::default();
    t.row("P1 two issued", &make(gme.clone(), usd.clone(), 200_000), &w, ("Valid", "tesSUCCESS"));
    t.row("P2 XRP and one issued", &make(xrp.clone(), usd.clone(), 200_000), &w, ("Valid", "tesSUCCESS"));
    t.row("P3 one asset twice", &make(usd.clone(), usd.clone(), 200_000), &w, ("Invalid temMALFORMED", "none"));
    t.row("P4 XRP twice", &make(xrp.clone(), xrp.clone(), 200_000), &w, ("Invalid temMALFORMED", "none"));
    t.row("P5 one code, two issuers", &make(usd.clone(), issue("USD", &a), 200_000), &w, ("Valid", "tesSUCCESS"));
    t.row("P6 'XRP' as a code, first", &make(fake.clone(), usd.clone(), 200_000), &w, ("Invalid temBAD_CURRENCY", "none"));
    t.row("P7 'XRP' as a code, second", &make(usd.clone(), fake, 200_000), &w, ("Invalid temBAD_CURRENCY", "none"));
    t.row("P8 a drop short", &make(gme.clone(), usd.clone(), 199_999), &w, ("Held telINSUF_FEE_P", "none"));
    let there = pair(w.clone(), ("GME", &g), ("USD", &g));
    t.row("P9 there already", &make(gme.clone(), usd.clone(), 200_000), &there, ("Valid", "tecDUPLICATE"));
    t.row("P10 there already, the other way round", &make(usd.clone(), gme.clone(), 200_000), &there, ("Valid", "tecDUPLICATE"));
    let there = pair(w.clone(), ("USD", &g), ("XRP", &g));
    t.row("P11 XRP's, there already", &make(xrp, usd.clone(), 200_000), &there, ("Valid", "tecDUPLICATE"));
    amendments(&["fixCleanup3_4_0"]);
    t.row("P12 Options off", &make(gme.clone(), usd.clone(), 200_000), &w, ("Invalid temDISABLED", "none"));
    context::force_amendments(None);
    t.row("P13 the amendments not known", &make(usd.clone(), usd, 200_000), &w, ("Invalid temMALFORMED", "none"));
    t.finish();
}

/// OptionCreate: the quantity, the pair, and whether a seller has what it must lock.
#[test]
fn an_offer_of_an_option() {
    let _g = serial();
    begin();
    let (a, g) = (secp(11), secp(12));
    // An XRP balance of 1,000 XRP; 50 GME, 900 USD.
    let bare = World::new().root(&a.id(), 0, json!({})).root(&g.id(), 0, json!({}));
    let w = pair(line(line(bare.clone(), &a, &g, "GME", "150", 0), &a, &g, "USD", "900", 0), ("GME", &g), ("USD", &g));
    let make = |flags: u32, quantity: u32, extra: Value| {
        let mut t = typed("OptionCreate", &a, 100, json!({"StrikePrice": iou("USD", &g, "5"), "Asset": issue("GME", &g),
            "Expiration": NOW + 1_000, "Premium": iou("USD", &g, "0.5"), "Quantity": quantity, "Flags": flags}));
        for (k, v) in extra.as_object().unwrap() {
            t[k] = v.clone();
        }
        single(t, &a)
    };
    let (none, ok) = (json!({}), ("Valid", "unknown"));
    let mut t = Rows::default();
    t.row("C1 buy a call", &make(0, 100, none.clone()), &w, ok);
    t.row("C2 150", &make(0, 150, none.clone()), &w, ("Invalid temMALFORMED", "none"));
    t.row("C3 99", &make(SELL, 99, none.clone()), &w, ("Invalid temMALFORMED", "none"));
    t.row("C4 none at all", &make(0, 0, none.clone()), &w, ok);
    t.row("C5 no such pair", &make(0, 100, none.clone()), &bare, ("Valid", "tecNO_ENTRY"));
    t.row("C6 no such pair, by the strike's currency", &make(0, 100, json!({"StrikePrice": "5"})), &w, ("Valid", "tecNO_ENTRY"));
    t.row("C7 sell a call, has 100 of 150", &make(SELL, 100, none.clone()), &w, ok);
    t.row("C8 sell a call, not 200", &make(SELL, 200, none.clone()), &w, ("Valid", "tecINSUFFICIENT_FUNDS"));
    t.row("C9 sell a put, 500 USD of 900", &make(SELL | PUT, 100, none.clone()), &w, ok);
    t.row("C10 sell a put, not 1,000", &make(SELL | PUT, 200, none.clone()), &w, ("Valid", "tecINSUFFICIENT_FUNDS"));
    t.row("C11 at the market, not 1,000", &make(SELL | PUT | MARKET, 200, none.clone()), &w, ("Valid", "tecINSUFFICIENT_FUNDS"));
    t.row("C12 buy a put for more than one has", &make(PUT, 200, none.clone()), &w, ok);
    // The issuer froze the holder's line, or everything.
    let side = if a.id() < g.id() { 0x0080_0000 } else { 0x0040_0000 };
    let frozen = line(w.clone(), &a, &g, "GME", "150", side);
    t.row("C13 sell a call from a frozen line", &make(SELL, 100, none.clone()), &frozen, ("Valid", "tecINSUFFICIENT_FUNDS"));
    let all = w.clone().root(&g.id(), 0x0040_0000, json!({}));
    t.row("C14 sell a call, the issuer froze all", &make(SELL, 100, none.clone()), &all, ("Valid", "tecINSUFFICIENT_FUNDS"));
    // XRP: the strike in drops, against the balance the fee leaves (999,999,900 drops), reserve or not.
    let x = pair(w.clone(), ("GME", &g), ("XRP", &g));
    let drops = |n: u64| json!({"StrikePrice": n.to_string(), "Premium": "1"});
    // Nothing is left for the reserve: but a buyer's premium may arrive before that is asked.
    t.row("C15 sell a put for 999,999,900 drops", &make(SELL | PUT, 100, drops(9_999_999)), &x, ok);
    t.row("C16 for 1,000,000,000", &make(SELL | PUT, 100, drops(10_000_000)), &x, ("Valid", "tecUNFUNDED_PAYMENT"));
    t.row("C17 for 500,000,000", &make(SELL | PUT, 100, drops(5_000_000)), &x, ok);
    // An offer that has expired already is not refused.
    t.row("C18 an expiration that is past", &make(0, 100, json!({"Expiration": NOW - 1})), &w, ok);
    // The strike is kept as a whole number of 64 bits: xrpld throws on a larger one, pair or no pair.
    let strike = |v: &str| json!({"StrikePrice": iou("USD", &g, v)});
    t.row("C20 a strike of 10^19", &make(0, 100, strike("1e19")), &w, ("Invalid tefEXCEPTION", "none"));
    t.row("C21 of 9 x 10^18", &make(0, 100, strike("9e18")), &w, ok);
    t.row("C22 of 9.3 x 10^18", &make(0, 100, strike("93e17")), &w, ("Invalid tefEXCEPTION", "none"));
    t.row("C23 of a tenth", &make(SELL | PUT, 9_100, strike("0.1")), &w, ("Valid", "tecINSUFFICIENT_FUNDS"));
    t.row("C24 of a tenth, 900 to lock", &make(SELL | PUT, 9_000, strike("0.1")), &w, ok);
    context::force_amendments(None);
    t.row("C19 the amendments not known", &make(0, 150, none.clone()), &w, ("Invalid temMALFORMED", "none"));
    t.finish();
}

fn offer(w: World, id: [u8; 32], owner: &Key, g: &Key, flags: u32, expiration: u32, sealed: Value) -> World {
    put(w, id, json!({"LedgerEntryType": "OptionOffer", "Owner": owner.addr(), "OwnerNode": "0", "Flags": flags,
        "StrikePrice": iou("USD", g, "5"), "Asset": issue("GME", g), "Expiration": expiration,
        "Premium": iou("USD", g, "0.5"), "Quantity": 100, "Amount": "0", "OpenInterest": 100, "SealedOptions": sealed,
        "BookDirectory": h(&[9; 32]), "BookNode": "0", "PreviousTxnID": h(&[8; 32]), "PreviousTxnLgrSeq": 3}))
}

/// OptionSettle: its three flags, one at a time, and what it names.
#[test]
fn settling_an_option() {
    let _g = serial();
    begin();
    let (a, b, g) = (secp(21), secp(22), secp(23));
    let (option, mine, sold, his, old, matched) = ([1; 32], [2; 32], [3; 32], [4; 32], [5; 32], [6; 32]);
    let mut w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({})).root(&g.id(), 0x0008_0000, json!({}));
    w = put(w, option, json!({"LedgerEntryType": "Option", "OwnerNode": "0", "StrikePrice": iou("USD", &g, "5"),
        "Asset": issue("GME", &g), "Expiration": NOW + 1_000, "Flags": 0, "PreviousTxnID": h(&[8; 32]), "PreviousTxnLgrSeq": 3}));
    w = pair(w, ("GME", &g), ("USD", &g));
    let later = NOW + 1_000;
    let seal = json!([{"SealedOption": {"Owner": b.addr(), "OptionOfferID": h(&his), "Quantity": 100}}]);
    w = offer(w, mine, &a, &g, 0, later, json!([]));
    w = offer(w, sold, &a, &g, SELL, later, json!([]));
    w = offer(w, his, &b, &g, SELL, later, json!([]));
    w = offer(w, old, &a, &g, 0, NOW, json!([]));
    w = offer(w, matched, &a, &g, 0, later, seal);
    let make = |flags: u32, option: [u8; 32], offer: [u8; 32]| {
        single(typed("OptionSettle", &a, 100, json!({"OptionID": h(&option), "OptionOfferID": h(&offer), "Flags": flags})), &a)
    };
    let mut t = Rows::default();
    let flag = ("Invalid temINVALID_FLAG", "none");
    for (n, f) in [("S1 no flag", 0), ("S2 two", EXPIRE | CLOSE), ("S3 two", CLOSE | EXERCISE), ("S4 all", 0x0007_0000)] {
        t.row(n, &make(f, option, mine), &w, flag);
    }
    t.row("S5 no such option", &make(CLOSE, [7; 32], mine), &w, ("Valid", "tecNO_ENTRY"));
    t.row("S6 no such offer", &make(CLOSE, option, [7; 32]), &w, ("Valid", "tecNO_TARGET"));
    t.row("S7 exercise what one sold", &make(EXERCISE, option, sold), &w, ("Valid", "tecNO_PERMISSION"));
    t.row("S8 another's offer", &make(CLOSE, option, his), &w, ("Valid", "tecNO_PERMISSION"));
    t.row("S9 close, nobody took it", &make(CLOSE, option, mine), &w, ("Valid", "tesSUCCESS"));
    t.row("S10 exercise, nobody took it", &make(EXERCISE, option, mine), &w, ("Valid", "tesSUCCESS"));
    t.row("S11 expire, before its time", &make(EXPIRE, option, mine), &w, ("Valid", "tecEXPIRED"));
    t.row("S12 close, its time is past", &make(CLOSE, option, old), &w, ("Valid", "tecEXPIRED"));
    t.row("S13 exercise with a counterparty", &make(EXERCISE, option, matched), &w, ("Valid", "unknown"));
    t.row("S14 expire with a counterparty", &make(EXPIRE, option, matched), &w, ("Valid", "tecEXPIRED"));
    // A seller's offer that nobody took, closed: it is only deleted. Shares stay locked; of XRP the ledger's own check says that
    // some is gone, and stops it (both seen on a private network).
    t.says("S20 a sold call closed, nobody took it", &make(CLOSE, option, sold), &w, "tesSUCCESS");
    let mut e = json!({"LedgerEntryType": "OptionOffer", "Owner": a.addr(), "OwnerNode": "0", "Flags": SELL | PUT, "StrikePrice": "50000",
        "Asset": issue("GME", &g), "Expiration": later, "Premium": "1", "Quantity": 100, "Amount": "5000000", "OpenInterest": 100,
        "SealedOptions": [], "BookDirectory": h(&[9; 32]), "BookNode": "0", "PreviousTxnID": h(&[8; 32]), "PreviousTxnLgrSeq": 3});
    let x = put(w.clone(), sold, e.clone());
    t.says("S21 a sold put that locked XRP, closed", &make(CLOSE, option, sold), &x, "tecINVARIANT_FAILED");
    e["Amount"] = json!("0");
    t.says("S22 one that locked none", &make(CLOSE, option, sold), &put(w.clone(), sold, e), "tesSUCCESS");
    // An offer ID that names an entry of a type without an Owner: xrpld throws (tefEXCEPTION, final). The issuer's root
    // has the bit tfSell among its flags, so exercising it is answered before the Owner is asked for.
    let root = |k: &Key| keylet::account_root_key(&k.id()).0;
    t.row("S15 an account root as the offer", &make(CLOSE, option, root(&a)), &w, ("Invalid tefEXCEPTION", "none"));
    t.row("S16 the same, exercised", &make(EXERCISE, option, root(&a)), &w, ("Invalid tefEXCEPTION", "none"));
    t.row("S17 a root with that bit, exercised", &make(EXERCISE, option, root(&g)), &w, ("Valid", "tecNO_PERMISSION"));
    set_parent_close_time(None);
    t.row("S18 the time not known", &make(CLOSE, option, mine), &w, ("Valid", "unknown"));
    context::force_amendments(None);
    t.row("S19 the amendments not known", &make(0, option, mine), &w, flag);
    t.finish();
}

/// An offer made a moment ago is in no validated ledger yet: settling it is not foretold, nor is a pair made twice.
#[test]
fn an_option_that_is_pending() {
    let _g = serial();
    begin();
    set_in_flight(true);
    let (a, g) = (secp(31), secp(32));
    let bare = World::new().root(&a.id(), 0, json!({})).root(&g.id(), 0, json!({}));
    let made = json!({"Asset": issue("GME", &g), "Asset2": issue("USD", &g)});
    let pair_tx = |seq: u32| {
        let mut t = typed("OptionPairCreate", &a, 200_000, made.clone());
        t["Sequence"] = json!(seq);
        single(t, &a)
    };
    let mut t = Rows::default();
    t.row("F1 a pair", &pair_tx(5), &bare, ("Valid", "tesSUCCESS"));
    assert!(note_in_flight(&pair_tx(5)));
    t.row("F2 the same again, the first pending", &pair_tx(6), &bare, ("Valid", "unknown"));
    let w = pair(bare, ("GME", &g), ("USD", &g));
    let mut buy = typed("OptionCreate", &a, 100, json!({"StrikePrice": iou("USD", &g, "5"), "Asset": issue("GME", &g),
        "Expiration": NOW + 1_000, "Premium": iou("USD", &g, "0.5"), "Quantity": 100}));
    buy["Sequence"] = json!(7);
    assert!(note_in_flight(&single(buy, &a)));
    let series = sha512_half(&[&[0x00, b'$'][..], &g.id(), &currency("GME"), &5i64.to_be_bytes(), &(NOW + 1_000).to_be_bytes()].concat());
    let offer = sha512_half(&[&[0x00, b'%'][..], &a.id(), &7u32.to_be_bytes()].concat());
    let mut close = typed("OptionSettle", &a, 100, json!({"OptionID": h(&series), "OptionOfferID": h(&offer), "Flags": CLOSE}));
    close["Sequence"] = json!(8);
    t.row("F3 its offer closed at once", &single(close, &a), &w, ("Valid", "unknown"));
    set_in_flight(false);
    t.finish();
}
