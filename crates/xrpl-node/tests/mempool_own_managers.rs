//! Feature `pq`, AlphaNet's profile: the rules of the six types of ManagedVault (244 to 249) as AlphaNet's build `c755b98` has
//! them, and what they predict. `docs/post-quantum/alphanet-own-rules-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_own_managers -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::own::*;
use authority_world::*;
use serde_json::{json, Value};
use xrpl_ledger::ledger::keylet;

const VAULT: [u8; 32] = [7; 32];
const POOL: [u8; 20] = [0x51; 20];
const DESK: [u8; 20] = [0x52; 20];
const NO: &str = "tecNO_PERMISSION";

fn with(mut e: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().unwrap() {
        e[k] = v.clone();
    }
    e
}

/// The owner, the manager, the valuer, the guardian, an issuer of dollars and euros, and a stranger.
struct Cast {
    o: Key,
    m: Key,
    v: Key,
    u: Key,
    g: Key,
    x: Key,
}

fn cast(n: u8) -> (Cast, World) {
    start(&["ManagedVault"]);
    let c = Cast { o: secp(n), m: secp(n + 1), v: secp(n + 2), u: secp(n + 3), g: secp(n + 4), x: secp(n + 5) };
    let mut w = World::new().root(&POOL, 0, json!({"VaultID": h(&VAULT)})).root(&DESK, 0, json!({"VaultManagerID": h(&[8; 32])}));
    for k in [&c.o, &c.m, &c.v, &c.u, &c.x] {
        w = w.root(&k.id(), 0, json!({}));
    }
    w = w.root(&c.g.id(), DEFAULT_RIPPLE, json!({}));
    (c, w)
}

fn vault(w: World, o: &Key, extra: Value) -> World {
    put(w, VAULT, with(json!({"LedgerEntryType": "Vault", "Flags": 0, "Owner": o.addr(), "Account": addr(&POOL), "Asset": {"currency": "XRP"},
        "Sequence": 3, "AssetsAvailable": "100", "AssetsTotal": "100", "ShareMPTID": h(&[6; 24]), "OwnerNode": "0", "VaultKind": 1,
        "SubscriptionDate": NOW - 9, "RedemptionDate": NOW + 9}), extra))
}

fn mandate(assets: &[Value]) -> Value {
    json!(assets.iter().map(|a| json!({"MandateEntry": {"Asset": a}})).collect::<Vec<_>>())
}

fn manager(w: World, c: &Cast, extra: Value) -> World {
    let e = json!({"LedgerEntryType": "VaultManager", "Flags": 0, "OwnerNode": "0", "VaultID": h(&VAULT), "Account": addr(&DESK),
        "Manager": c.m.addr(), "Valuer": c.v.addr(), "Guardian": c.u.addr(), "Mandate": mandate(&[issue("USD", &c.g)]), "CoverAvailable": "50",
        "DeployedMaximum": "0", "MarkMoveLimit": 5, "MarkHaltPeriod": 5, "MarkStaleAfter": 100, "Timelock": 5});
    put(w, index(b'9', &[&VAULT]), with(e, extra))
}

fn position(w: World, g: &Key, marked: u32) -> World {
    let key = index(b'!', &[&VAULT, &g.id(), &currency("USD")]);
    put(w, key, json!({"LedgerEntryType": "VaultPosition", "Flags": 0, "OwnerNode": "0", "VaultID": h(&VAULT), "Asset": issue("USD", g),
        "MarkPrice": "2", "LastMarkTime": marked, "CostBasis": "1"}))
}

/// VaultManagerSet: a vault's owner names who trades, who values and who guards.
#[test]
fn a_manager_named() {
    let _g = serial();
    let (c, w) = cast(1);
    let there = vault(w.clone(), &c.o, json!({}));
    let set = |k: &Key, f: Value| single(typed("VaultManagerSet", k, 100, with(json!({"VaultID": h(&VAULT)}), f)), k);
    let all = |f: Value| {
        with(json!({"Manager": c.m.addr(), "Valuer": c.v.addr(), "Guardian": c.u.addr(), "Mandate": mandate(&[issue("USD", &c.g)]),
            "DeployedMaximum": "50", "MarkMoveLimit": 1_000, "MarkHaltPeriod": 60, "MarkStaleAfter": 60, "Timelock": 60}), f)
    };
    let new = |f: Value| set(&c.o, all(f));
    let mut t = Rows::default();
    t.says("M1 named", &new(json!({})), &there, "tesSUCCESS");
    t.bad("M2 no vault", &new(json!({"VaultID": h(&[0; 32])})), &there, "temMALFORMED");
    t.bad("M3 two flags", &set(&c.o, json!({"Flags": 0x0003_0000})), &there, "temINVALID_FLAG");
    t.bad("M4 a flag and a field", &set(&c.o, json!({"Flags": 0x0001_0000, "Timelock": 5})), &there, "temMALFORMED");
    t.bad("M5 the zero account", &new(json!({"Valuer": addr(&[0; 20])})), &there, "temMALFORMED");
    t.bad("M6 a mandate of nothing", &new(json!({"Mandate": []})), &there, "temMALFORMED");
    let usd = issue("USD", &c.g);
    t.bad("M7 one asset twice", &new(json!({"Mandate": mandate(&[usd.clone(), usd.clone()])})), &there, "temMALFORMED");
    let many: Vec<Value> = (0..17).map(|n| json!({"currency": format!("A{n:02}"), "issuer": c.g.addr()})).collect();
    t.says("M8 sixteen assets", &new(json!({"Mandate": mandate(&many[..16])})), &there, "tesSUCCESS");
    t.bad("M9 seventeen", &new(json!({"Mandate": mandate(&many)})), &there, "temMALFORMED");
    let entry = |f: Value| json!({"Mandate": [{"MandateEntry": with(json!({"Asset": usd}), f)}]});
    t.bad("M10 at most less than none", &new(entry(json!({"PositionMaximum": "-1"}))), &there, "temMALFORMED");
    t.bad("M11 a domain of zeros", &new(entry(json!({"DomainID": h(&[0; 32])}))), &there, "temMALFORMED");
    t.bad("M12 marked by something else", &new(entry(json!({"MarkSource": 1}))), &there, "temMALFORMED");
    for (n, f, most) in [("move limit", "MarkMoveLimit", 100_000u32), ("halt", "MarkHaltPeriod", 946_708_560), ("timelock", "Timelock", 946_708_560)] {
        t.bad(&format!("M13 a {n} of nothing"), &new(json!({f: 0})), &there, "temMALFORMED");
        t.says(&format!("M14 the most of a {n}"), &new(json!({f: most})), &there, "tesSUCCESS");
        t.bad(&format!("M15 one more of a {n}"), &new(json!({f: most + 1})), &there, "temMALFORMED");
    }
    for (f, most) in [("ManagementFeeRate", 10_000u32), ("PerformanceFeeRate", 100_000), ("CoverRateMinimum", 100_000), ("CoverRateLiquidation", 100_000)] {
        t.says(&format!("M16 the most of {f}"), &new(json!({f: most})), &there, "tesSUCCESS");
        t.bad(&format!("M17 one more of {f}"), &new(json!({f: most + 1})), &there, "temMALFORMED");
    }
    t.says("M18 no such vault", &new(json!({})), &w, "tecNO_ENTRY");
    t.says("M19 by another", &set(&c.x, all(json!({}))), &there, NO);
    t.says("M20 an open vault", &new(json!({})), &vault(w.clone(), &c.o, json!({"VaultKind": 0})), NO);
    t.says("M21 a rolling one", &new(json!({})), &vault(w.clone(), &c.o, json!({"VaultKind": 2})), "tesSUCCESS");
    let mut short = all(json!({}));
    short.as_object_mut().unwrap().remove("Timelock");
    t.bad("M22 a new one without a timelock", &set(&c.o, short), &there, "temMALFORMED");
    t.says("M23 to trade in what it holds", &new(json!({"Mandate": mandate(&[json!({"currency": "XRP"})])})), &there, "tecWRONG_ASSET");
    t.says("M24 in dollars of nobody", &new(json!({"Mandate": mandate(&[json!({"currency": "USD", "issuer": addr(&[9; 20])})])})), &there, "tecNO_ISSUER");
    t.says("M25 in a token there is not", &new(json!({"Mandate": mandate(&[json!({"mpt_issuance_id": h(&[5; 24])})])})), &there, "tecOBJECT_NOT_FOUND");
    let role = "tecROLE_CONFLICT";
    t.says("M26 the manager values", &new(json!({"Valuer": c.m.addr()})), &there, role);
    t.says("M27 the owner guards", &new(json!({"Guardian": c.o.addr()})), &there, role);
    t.says("M28 the owner trades", &new(json!({"Manager": c.o.addr()})), &there, "tesSUCCESS");
    let root = keylet::owner_dir_key(&POOL).0;
    let lends = put(put(there.clone(), root, json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": addr(&POOL), "RootIndex": h(&root),
        "Indexes": [h(&[3; 32])]})), [3; 32], json!({"LedgerEntryType": "LoanBroker", "Flags": 0, "Owner": c.o.addr(), "VaultID": h(&VAULT)}));
    t.says("M29 the owner trades, and lends from it", &new(json!({"Manager": c.o.addr()})), &lends, role);
    // Two entries of reserve, asked of the balance before the fee.
    let has = |d: u64| there.clone().root(&c.o.id(), 0, json!({"Balance": d.to_string()}));
    t.says("M30 its reserve", &new(json!({})), &has(1_400_000), "tesSUCCESS");
    t.says("M31 a drop less", &new(json!({})), &has(1_399_999), "tecINSUFFICIENT_RESERVE");

    // Changed, and its flags: veto and halt are the guardian's, cancelling the owner's.
    let run = |f: Value| manager(there.clone(), &c, f);
    t.says("U1 another timelock", &set(&c.o, json!({"Timelock": 9})), &run(json!({})), "tesSUCCESS");
    t.says("U2 the valuer made the manager", &set(&c.o, json!({"Manager": c.v.addr()})), &run(json!({})), role);
    t.says("U3 an asset dropped that it holds", &set(&c.o, json!({"Mandate": mandate(&[issue("EUR", &c.g)])})), &position(run(json!({})), &c.g, NOW), "tecHAS_OBLIGATIONS");
    t.says("U4 one it does not", &set(&c.o, json!({"Mandate": mandate(&[issue("EUR", &c.g)])})), &run(json!({})), "tesSUCCESS");
    let (veto, cancel, halt) = (json!({"Flags": 0x0001_0000}), json!({"Flags": 0x0002_0000}), json!({"Flags": 0x0004_0000}));
    t.says("U5 halted by its guardian", &set(&c.u, halt.clone()), &run(json!({})), "tesSUCCESS");
    t.says("U6 by its owner", &set(&c.o, halt.clone()), &run(json!({})), NO);
    t.says("U7 there is no manager", &set(&c.u, halt), &there, "tecNO_ENTRY");
    let waiting = |until: u32| run(json!({"PendingUpdate": {"Guardian": c.x.addr()}, "PendingUntil": until}));
    t.says("U8 a change vetoed", &set(&c.u, veto.clone()), &waiting(NOW + 1), "tesSUCCESS");
    t.says("U9 cancelled", &set(&c.o, cancel), &waiting(NOW + 1), "tesSUCCESS");
    t.says("U10 there is none", &set(&c.u, veto.clone()), &run(json!({})), "tecNO_ENTRY");
    // Due now: the new guardian is in place, the old one is not.
    t.says("U11 one that is due, by the old guardian", &set(&c.u, veto.clone()), &waiting(NOW), NO);
    t.says("U12 by the new one: nothing waits", &set(&c.x, veto), &waiting(NOW), "tecNO_ENTRY");
    t.finish();
}

/// VaultTrade, VaultMark, VaultManagerClaim and VaultManagerDelete.
#[test]
fn a_manager_at_work() {
    let _g = serial();
    let (c, w) = cast(11);
    let base = |v: Value, m: Value| manager(vault(w.clone(), &c.o, v), &c, m);
    let run = base(json!({}), json!({}));
    let of = |kind: &str, k: &Key, f: Value| single(typed(kind, k, 100, with(json!({"VaultID": h(&VAULT)}), f)), k);
    let usd = |v: &str| iou("USD", &c.g, v);
    let buy = |f: Value| of("VaultTrade", &c.m, with(json!({"Amount": usd("5"), "SendMax": "50"}), f));
    let mut t = Rows::default();
    t.says("T1 dollars bought", &buy(json!({})), &run, "unknown");
    t.bad("T2 none", &buy(json!({"Amount": usd("0")})), &run, "temBAD_AMOUNT");
    t.bad("T3 XRP for XRP", &buy(json!({"Amount": "5"})), &run, "temMALFORMED");
    t.bad("T4 a least without the flag", &buy(json!({"DeliverMin": usd("1")})), &run, "temBAD_AMOUNT");
    t.says("T5 with it", &buy(json!({"DeliverMin": usd("1"), "Flags": 0x0002_0000})), &run, "unknown");
    t.bad("T6 a least above the amount", &buy(json!({"DeliverMin": usd("6"), "Flags": 0x0002_0000})), &run, "temBAD_AMOUNT");
    t.bad("T7 a domain of zeros", &buy(json!({"DomainID": h(&[0; 32])})), &run, "temMALFORMED");
    t.bad("T8 a token, without MPTokensV2", &buy(json!({"Amount": token(&[5; 24], "1")})), &run, "temDISABLED");
    t.says("T9 by the owner", &of("VaultTrade", &c.o, json!({"Amount": usd("5"), "SendMax": "50"})), &run, NO);
    t.says("T10 there is no manager", &buy(json!({})), &vault(w.clone(), &c.o, json!({})), "tecNO_ENTRY");
    t.says("T11 neither is the vault's", &buy(json!({"SendMax": iou("EUR", &c.g, "1")})), &run, "tecWRONG_ASSET");
    t.says("T12 not in the mandate", &buy(json!({"Amount": iou("EUR", &c.g, "1")})), &run, "tecWRONG_ASSET");
    t.says("T13 more than the vault has", &buy(json!({"SendMax": "101"})), &run, "tecINSUFFICIENT_FUNDS");
    t.says("T14 while dealing is halted", &buy(json!({})), &base(json!({"MarkHaltUntil": NOW + 1}), json!({})), "tecDEALING_HALTED");
    t.says("T15 once it pays back", &buy(json!({})), &base(json!({"RedemptionDate": NOW}), json!({})), NO);
    let confined = json!({"Mandate": [{"MandateEntry": {"Asset": issue("USD", &c.g), "DomainID": h(&[4; 32])}}]});
    t.says("T16 outside the mandate's domain", &buy(json!({})), &base(json!({}), confined), NO);
    t.says("T17 in a domain there is not", &buy(json!({"DomainID": h(&[4; 32])})), &run, NO);
    t.says("T18 the dollars are frozen", &buy(json!({})), &run.clone().root(&c.g.id(), GLOBAL_FREEZE, json!({})), "tecFROZEN");
    let drops = json!({"PendingUpdate": {"Mandate": mandate(&[issue("EUR", &c.g)])}, "PendingUntil": NOW + 1});
    t.says("T19 what a waiting mandate drops", &buy(json!({})), &base(json!({}), drops), NO);
    let sell = |v: &str| of("VaultTrade", &c.m, json!({"Amount": "50", "SendMax": usd(v)}));
    let held = put(run.clone(), keylet::ripple_state_key(&POOL, &c.g.id(), &currency("USD")).0, {
        let low = POOL < c.g.id();
        let side = |a: &str| json!({"currency": "USD", "issuer": a, "value": "0"});
        let (p, g) = (addr(&POOL), c.g.addr());
        json!({"LedgerEntryType": "RippleState", "Flags": 0, "Balance": {"currency": "USD", "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji",
            "value": if low { "7" } else { "-7" }}, "LowLimit": side(if low { &p } else { &g }), "HighLimit": side(if low { &g } else { &p })})
    });
    t.says("T20 7 of 7 dollars sold", &sell("7"), &held, "unknown");
    t.says("T21 8 of them", &sell("8"), &held, "tecINSUFFICIENT_FUNDS");

    let mark = |k: &Key, price: &str| of("VaultMark", k, json!({"Asset": issue("USD", &c.g), "MarkPrice": price}));
    let open = position(run.clone(), &c.g, NOW - 100);
    t.says("K1 valued", &mark(&c.v, "2"), &open, "tesSUCCESS");
    t.bad("K2 at nothing", &mark(&c.v, "0"), &open, "temMALFORMED");
    t.says("K3 by the manager", &mark(&c.m, "2"), &open, NO);
    t.says("K4 what it does not hold", &mark(&c.v, "2"), &run, "tecNO_ENTRY");

    let claim = |k: &Key| of("VaultManagerClaim", k, json!({}));
    t.says("F1 its fees", &claim(&c.m), &open, "unknown");
    t.says("F2 by the owner", &claim(&c.o), &open, NO);
    t.says("F3 a value too old", &claim(&c.m), &position(run.clone(), &c.g, NOW - 101), "tecSTALE_MARK");
    t.says("F4 while dealing is halted", &claim(&c.m), &base(json!({"MarkHaltUntil": NOW + 1}), json!({})), "tecDEALING_HALTED");
    t.says("F5 there is no manager", &claim(&c.m), &vault(w.clone(), &c.o, json!({})), "tecNO_ENTRY");

    let gone = |k: &Key| of("VaultManagerDelete", k, json!({}));
    t.says("D1 let go", &gone(&c.o), &base(json!({}), json!({"CoverAvailable": "0"})), "tesSUCCESS");
    t.says("D2 its cover is there", &gone(&c.o), &run, "tecHAS_OBLIGATIONS");
    t.says("D3 it holds something", &gone(&c.o), &base(json!({"ManagedPositionCount": 1}), json!({"CoverAvailable": "0"})), "tecHAS_OBLIGATIONS");
    t.says("D4 by itself", &gone(&c.m), &base(json!({}), json!({"CoverAvailable": "0"})), NO);
    t.says("D5 there is none", &gone(&c.o), &vault(w.clone(), &c.o, json!({})), "tecNO_ENTRY");
    t.finish();
}

/// VaultManagerCover: what a manager stakes, takes back, or loses to the asset's issuer.
#[test]
fn a_managers_cover() {
    let _g = serial();
    let (c, w) = cast(21);
    let run = |v: Value, m: Value| manager(vault(w.clone(), &c.o, v), &c, m);
    let xrp = run(json!({}), json!({})).root(&DESK, 0, json!({"Balance": "50", "VaultManagerID": h(&[8; 32])}));
    let of = |k: &Key, flag: u32, v: Value| single(typed("VaultManagerCover", k, 100, json!({"VaultID": h(&VAULT), "Amount": v, "Flags": flag})), k);
    let (put_in, take, claw) = (0x0001_0000, 0x0002_0000, 0x0004_0000);
    let mut t = Rows::default();
    t.says("C1 staked", &of(&c.m, put_in, json!("5")), &xrp, "tesSUCCESS");
    t.bad("C2 no flag", &of(&c.m, 0, json!("5")), &xrp, "temINVALID_FLAG");
    t.bad("C3 two", &of(&c.m, put_in | take, json!("5")), &xrp, "temINVALID_FLAG");
    t.bad("C4 nothing", &of(&c.m, put_in, json!("0")), &xrp, "temBAD_AMOUNT");
    t.bad("C5 XRP clawed back", &of(&c.g, claw, json!("5")), &xrp, "temMALFORMED");
    t.says("C6 by the owner", &of(&c.o, put_in, json!("5")), &xrp, NO);
    t.says("C7 in dollars", &of(&c.m, put_in, iou("USD", &c.g, "5")), &xrp, "tecWRONG_ASSET");
    t.says("C8 more than it has", &of(&c.m, put_in, json!("999000001")), &xrp, "tecINSUFFICIENT_FUNDS");
    t.says("C9 50 of 50 taken back", &of(&c.m, take, json!("50")), &xrp, "tesSUCCESS");
    t.says("C10 51", &of(&c.m, take, json!("51")), &xrp, "tecINSUFFICIENT_FUNDS");
    t.says("C11 there is no manager", &of(&c.m, take, json!("5")), &vault(w.clone(), &c.o, json!({})), "tecNO_ENTRY");
    // What the vault holds is worth 7 x 2 drops; a tenth of it, rounded up, must stay: 2.
    let low = POOL < c.g.id();
    let side = |a: &str| json!({"currency": "USD", "issuer": a, "value": "0"});
    let (p, g) = (addr(&POOL), c.g.addr());
    let line = json!({"LedgerEntryType": "RippleState", "Flags": 0, "Balance": {"currency": "USD", "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji",
        "value": if low { "7" } else { "-7" }}, "LowLimit": side(if low { &p } else { &g }), "HighLimit": side(if low { &g } else { &p })});
    let deployed = manager(vault(xrp.clone(), &c.o, json!({"ManagedPositionCount": 1})), &c, json!({"CoverRateMinimum": 10_000}));
    let deployed = put(position(deployed, &c.g, NOW), keylet::ripple_state_key(&POOL, &c.g.id(), &currency("USD")).0, line);
    t.says("C12 48, 2 must stay", &of(&c.m, take, json!("48")), &deployed, "tesSUCCESS");
    t.says("C13 49", &of(&c.m, take, json!("49")), &deployed, "tecINSUFFICIENT_FUNDS");
    // Dollars, by their issuer.
    let usd = run(json!({"Asset": issue("USD", &c.g)}), json!({"Mandate": mandate(&[issue("EUR", &c.g)])}));
    let may = usd.clone().root(&c.g.id(), 0x8000_0000, json!({}));
    t.says("C14 clawed back by the issuer", &of(&c.g, claw, iou("USD", &c.g, "5")), &may, "tesSUCCESS");
    t.says("C15 one that may not", &of(&c.g, claw, iou("USD", &c.g, "5")), &usd, NO);
    t.says("C16 by anybody else", &of(&c.x, claw, iou("USD", &c.g, "5")), &may, NO);
    let bare = run(json!({"Asset": issue("USD", &c.g)}), json!({"CoverAvailable": "0"})).root(&c.g.id(), 0x8000_0000, json!({}));
    t.says("C17 there is no cover", &of(&c.g, claw, iou("USD", &c.g, "5")), &bare, "tecINSUFFICIENT_FUNDS");
    t.finish();
}
