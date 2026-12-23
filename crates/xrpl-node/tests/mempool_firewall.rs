//! Feature `pq`, AlphaNet's profile (build `c755b98`), the signing-authority check switched on: what an account's firewall
//! lets out (`Transactor::checkFirewall`), the Firewall's own types' `preflight` and `isLoosening`, and what a `Delegate`
//! may do (`Transactor::checkPermission`, the granular permissions). The rules and the drill:
//! `docs/post-quantum/firewall-and-delegates-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test mempool_firewall -- --nocapture
#![cfg(feature = "pq")]

mod authority_world;

use authority_world::*;
use serde_json::{json, Value};
use xrpl_core::crypto::signing::sha512_half;
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::{context, set_firewall_next, set_parent_close_time};

const BLOCK: &str = "Invalid tefFIREWALL_BLOCK";
const LIMIT: &str = "Invalid tefFIREWALL_LIMIT";
const NO_PERMISSION: &str = "Held terNO_DELEGATE_PERMISSION";
/// The ledger's time in these tests.
const NOW: u32 = 10_000;
/// AlphaNet's amendments these rules read.
const ON: [&str; 13] = ["Firewall", "FirewallLimits", "PermissionDelegationV1_1", "Sponsor", "SingleAssetVault", "LendingProtocol",
                        "BatchV1_1", "MPTokensV1", "Credentials", "Cosign", "Beneficiary", "fixCleanup3_4_0", "NFTokenMintOffer"];

/// The entry of `Account` and another account that lets value past the firewall (`keylet::withdrawPreauth`).
fn preauth(mut w: World, owner: &Key, to: &[u8; 20], tag: u32) -> World {
    let e = json!({"LedgerEntryType": "WithdrawPreauth", "Account": owner.addr(), "Authorize": addr(to), "DestinationTag": tag,
                   "Flags": 0, "OwnerNode": "0"});
    let key = sha512_half(&[&[0x00, 0x57][..], &owner.id()[..], &to[..], &tag.to_be_bytes()].concat());
    w.entries.insert(key, DEFS.encode(&e).unwrap());
    w
}

fn put(mut w: World, key: [u8; 32], e: Value) -> World {
    w.entries.insert(key, DEFS.encode(&e).unwrap());
    w
}

fn usd() -> [u8; 20] {
    let mut c = [0u8; 20];
    c[12..15].copy_from_slice(b"USD");
    c
}

fn iou(issuer: &Key, value: &str) -> Value {
    json!({"currency": "USD", "issuer": issuer.addr(), "value": value})
}

/// The trust line of `mine` and `peer`: `flags`, `mine`'s limit, `mine`'s balance, and a firewall limit on `mine`'s side.
fn line(w: World, mine: &Key, peer: &Key, flags: u32, limit: &str, balance: &str, wall: Option<Value>) -> World {
    let low = mine.id() < peer.id();
    let (lo, hi) = if low { (mine, peer) } else { (peer, mine) };
    let zero = |k: &Key| iou(k, "0");
    let mut e = json!({"LedgerEntryType": "RippleState", "Flags": flags,
                       "Balance": {"currency": "USD", "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": balance},
                       "LowLimit": zero(lo), "HighLimit": zero(hi)});
    e[if low { "LowLimit" } else { "HighLimit" }] = iou(mine, limit);
    if let Some(l) = wall {
        e[if low { "LowFirewallLimit" } else { "HighFirewallLimit" }] = l;
    }
    put(w, keylet::ripple_state_key(&mine.id(), &peer.id(), &usd()).0, e)
}

/// `mine`'s flag on its line with `peer`: the low side's `low`, the high side's twice that.
fn side(mine: &Key, peer: &Key, low: u32) -> u32 {
    if mine.id() < peer.id() { low } else { low << 1 }
}

fn channel(w: World, id: [u8; 32], from: &Key, to: &Key, tag: Option<u32>) -> World {
    let mut e = json!({"LedgerEntryType": "PayChannel", "Account": from.addr(), "Destination": to.addr(), "Amount": "9000000",
                       "Balance": "0", "PublicKey": h(from.pk()), "SettleDelay": 60, "Flags": 0, "OwnerNode": "0"});
    if let Some(t) = tag {
        e["DestinationTag"] = json!(t);
    }
    put(w, id, e)
}

fn pay(from: &Key, to: &Key, amount: Value) -> Value {
    typed("Payment", from, 100, json!({"Destination": to.addr(), "Amount": amount}))
}

fn with(mut t: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().unwrap() {
        t[k] = v.clone();
    }
    t
}

/// Each `(name, blob, world, want)`, judged with every check on; the refusal's code, or `Valid`.
fn reasons(rows: &[(&str, Vec<u8>, &World, &str)]) {
    let mut bad = Vec::new();
    for (name, blob, w, want) in rows {
        let got = reason(blob, w);
        if got.split(':').next() != Some(want) {
            bad.push(format!("{name}: {got}, want {want}"));
        }
    }
    done();
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), rows.len(), bad.join("\n"));
    println!("{} rows as expected", rows.len());
}

/// What an account behind a firewall may send (`checkFirewall`): a type is blocked, let through, or let through only to a
/// destination it allowed (with its tag); a few of those let through are looked at more closely.
#[test]
fn what_a_firewall_lets_out() {
    let _g = serial();
    amendments(&ON);
    set_parent_close_time(Some(NOW));
    // a: behind the firewall; c: its counterparty; d: an allowed destination; n: another account; i: an issuer.
    let (a, c, d, n, i) = (secp(141), secp(142), secp(143), secp(144), secp(145));
    let mut plain = World::new();
    for k in [&a, &c, &d, &n, &i] {
        plain = plain.root(&k.id(), 0, json!({}));
    }
    let open = plain.clone();
    let w = preauth(preauth(firewall(plain.clone(), &a, &c, json!({})), &a, &d.id(), 0), &a, &n.id(), 7);
    let mut t = Table::default();
    let one = |x: Value| single(x, &a);
    let xrp = json!("1000000");

    t.row("P1 to an allowed destination", &one(pay(&a, &d, xrp.clone())), &w, "Valid", false);
    t.row("P2 to another", &one(pay(&a, &c, xrp.clone())), &w, BLOCK, false);
    t.row("P3 to another, no firewall", &one(pay(&a, &c, xrp.clone())), &open, "Valid", false);
    t.row("P4 allowed with a tag, sent without", &one(pay(&a, &n, xrp.clone())), &w, BLOCK, false);
    t.row("P5 allowed with a tag, sent with it", &one(with(pay(&a, &n, xrp.clone()), json!({"DestinationTag": 7}))), &w, "Valid", false);
    t.row("P6 allowed without a tag, sent with one", &one(with(pay(&a, &d, xrp.clone()), json!({"DestinationTag": 7}))), &w, BLOCK, false);
    t.row("P7 tag 0 is no tag", &one(with(pay(&a, &d, xrp.clone()), json!({"DestinationTag": 0}))), &w, "Valid", false);
    let path = json!({"Paths": [[{"account": i.addr(), "type": 1}]]});
    let same = with(pay(&a, &d, iou(&i, "1")), json!({"SendMax": iou(&i, "2")}));
    t.row("P8 the same asset sent and delivered", &one(same.clone()), &w, "Valid", false);
    t.row("P9 with paths", &one(with(same, path)), &w, BLOCK, false);
    t.row("P10 another asset sent than delivered", &one(with(pay(&a, &d, iou(&i, "1")), json!({"SendMax": "2000000"}))), &w, BLOCK, false);
    t.row("P11 to itself", &one(with(pay(&a, &a, iou(&i, "1")), json!({"SendMax": "2000000"}))), &w, BLOCK, false);
    t.row("P12 from the other side: no firewall of its own", &single(pay(&c, &n, xrp.clone()), &c), &w, "Valid", false);

    // The other types that name a destination.
    let to = |kind: &str, who: Option<&Key>, extra: Value| {
        let mut x = typed(kind, &a, 100, extra);
        if let Some(k) = who {
            x["Destination"] = json!(k.addr());
        }
        x
    };
    let token = h(&[0xAB; 32]);
    let kinds: Vec<(&str, Value)> = vec![
        ("EscrowCreate", json!({"Amount": "5", "FinishAfter": 900_000_000})),
        ("PaymentChannelCreate", json!({"Amount": "5", "SettleDelay": 60, "PublicKey": h(a.pk())})),
        ("CheckCreate", json!({"SendMax": "5"})),
        ("NFTokenCreateOffer", json!({"NFTokenID": token, "Amount": "5", "Flags": 1})),
        ("NFTokenMint", json!({"NFTokenTaxon": 0, "Amount": "5"})),
    ];
    for (kind, extra) in &kinds {
        t.row(&format!("C1 {kind} to an allowed destination"), &one(to(kind, Some(&d), extra.clone())), &w, "Valid", false);
        t.row(&format!("C2 {kind} to another"), &one(to(kind, Some(&c), extra.clone())), &w, BLOCK, false);
    }
    t.row("C3 an NFT minted, no destination", &one(typed("NFTokenMint", &a, 100, json!({"NFTokenTaxon": 0}))), &w, BLOCK, false);
    t.row("C4 an NFT offered to anybody", &one(to("NFTokenCreateOffer", None, kinds[3].1.clone())), &w, BLOCK, false);

    // Blocked types, whatever they name.
    let blocked: Vec<(&str, Value)> = vec![
        ("OfferCreate", json!({"TakerPays": iou(&i, "1"), "TakerGets": "5"})),
        ("NFTokenAcceptOffer", json!({"NFTokenSellOffer": token})),
        ("AMMDeposit", json!({"Asset": {"currency": "XRP"}, "Asset2": {"currency": "USD", "issuer": i.addr()}, "Amount": "5", "Flags": 0x0008_0000})),
        ("VaultDeposit", json!({"VaultID": token, "Amount": "5"})),
        ("LoanPay", json!({"LoanID": token, "Amount": "5"})),
        ("TransactionProposalCreate", json!({"Expiration": NOW + 9, "ProposedTransaction": {"TransactionType": "AccountSet", "Account": a.addr(), "Fee": "0",
                                             "Sequence": 9, "Flags": 0x4000_0000u32, "SigningPubKey": ""}})),
        ("BeneficiarySet", json!({"Beneficiary": d.addr(), "TimeLock": 5})),
    ];
    // The pool one of them pays into.
    let usd = {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(b"USD");
        c
    };
    let pool = json!({"LedgerEntryType": "AMM", "Account": addr(&[0x77; 20]), "Asset": {"currency": "XRP"}, "Asset2": {"currency": "USD", "issuer": i.addr()},
                      "LPTokenBalance": {"currency": "03930D02208264E2E40EC1B0C09E4DB96EE197B1", "issuer": addr(&[0x77; 20]), "value": "5"},
                      "OwnerNode": "0", "Flags": 0});
    let key = xrpl_ledger::ledger::keylet::amm_key(&[0; 20], &[0; 20], &usd, &i.id()).0;
    let (open, w) = (put(open, key, pool.clone()), put(w, key, pool));
    for (kind, extra) in &blocked {
        let x = one(typed(kind, &a, 100, extra.clone()));
        t.row(&format!("B1 {kind}, no firewall"), &x, &open, "Valid", false);
        t.row(&format!("B2 {kind}"), &x, &w, BLOCK, false);
    }

    // Types let through, and what of them is not.
    let set = |x: Value| typed("AccountSet", &a, 100, x);
    t.row("A1 an AccountSet", &one(set(json!({"Domain": "6162"}))), &w, "Valid", false);
    t.row("A2 its master key disabled", &one(set(json!({"SetFlag": 4}))), &w, BLOCK, false);
    t.row("A3 its lines rippling by default", &one(set(json!({"SetFlag": 8}))), &w, BLOCK, false);
    t.row("A4 no longer rippling by default", &one(set(json!({"ClearFlag": 8}))), &w, "Valid", false);
    t.row("A5 another flag", &one(set(json!({"SetFlag": 1}))), &w, "Valid", false);
    for (name, x) in [
        ("an OfferCancel", typed("OfferCancel", &a, 100, json!({"OfferSequence": 3}))),
        ("a TicketCreate", typed("TicketCreate", &a, 100, json!({"TicketCount": 1}))),
        ("a CheckCash", typed("CheckCash", &a, 100, json!({"CheckID": token, "Amount": "5"}))),
        ("an AccountDelete", typed("AccountDelete", &a, 200_000, json!({"Destination": c.addr()}))),
        ("a CredentialCreate", typed("CredentialCreate", &a, 100, json!({"Subject": c.addr(), "CredentialType": "AB"}))),
    ] {
        t.row(&format!("A6 {name}"), &one(x), &w, "Valid", false);
    }

    // Trust lines: one that ripples on the account's side, with a limit there, is blocked.
    let trust = |limit: &str, flags: u32| {
        let mut x = typed("TrustSet", &a, 100, json!({"LimitAmount": iou(&i, limit)}));
        x["Flags"] = json!(flags);
        one(x)
    };
    let (set_no_ripple, clear_no_ripple) = (0x0002_0000, 0x0004_0000);
    let mine = side(&a, &i, 0x0010_0000);
    let theirs = side(&i, &a, 0x0010_0000);
    let lined = |flags: u32| line(w.clone(), &a, &i, flags, "5", "0", None);
    t.row("T1 a new line that ripples", &trust("10", 0), &w, BLOCK, false);
    t.row("T2 the same, no firewall", &trust("10", 0), &open, "Valid", false);
    t.row("T3 a new line that does not", &trust("10", set_no_ripple), &w, "Valid", false);
    t.row("T4 no limit on it", &trust("0", 0), &w, "Valid", false);
    t.row("T5 a line that does not ripple already", &trust("10", 0), &lined(mine), "Valid", false);
    t.row("T6 one where only the other side does not", &trust("10", 0), &lined(theirs), BLOCK, false);
    t.row("T7 one made to ripple again", &trust("10", clear_no_ripple), &lined(mine), BLOCK, false);
    t.row("T8 one made to ripple again, no limit", &trust("0", clear_no_ripple), &lined(mine), "Valid", false);

    // Payment channels: funding one and paying from one ask about the channel's destination.
    let (c1, c2, c3, c4) = ([0xC1; 32], [0xC2; 32], [0xC3; 32], [0xC4; 32]);
    let ch = channel(channel(channel(channel(w.clone(), c1, &a, &d, None), c2, &a, &c, None), c3, &a, &n, Some(7)), c4, &c, &a, None);
    let fund = |id: &[u8; 32]| one(typed("PaymentChannelFund", &a, 100, json!({"Channel": h(id), "Amount": "5"})));
    let claim = |id: &[u8; 32], balance: bool| {
        let mut x = typed("PaymentChannelClaim", &a, 100, json!({"Channel": h(id)}));
        if balance {
            x["Balance"] = json!("5");
        }
        one(x)
    };
    t.row("L1 funded, to an allowed destination", &fund(&c1), &ch, "Valid", false);
    t.row("L2 funded, to another", &fund(&c2), &ch, BLOCK, false);
    t.row("L3 funded, allowed with the channel's tag", &fund(&c3), &ch, "Valid", false);
    t.row("L4 funded, no such channel", &fund(&[0xC9; 32]), &ch, BLOCK, false);
    t.row("L5 paid from, to an allowed destination", &claim(&c1, true), &ch, "Valid", false);
    t.row("L6 paid from, to another", &claim(&c2, true), &ch, BLOCK, false);
    t.row("L7 named, nothing paid", &claim(&c2, false), &ch, "Valid", false);
    t.row("L8 no such channel", &claim(&[0xC9; 32], true), &ch, "Valid", false);

    amendments(&ON[2..]);
    t.row("X1 the amendment off", &one(pay(&a, &c, xrp)), &w, "Valid", false);
    set_parent_close_time(None);
    t.finish();
}

/// The firewall's MaxFee caps what the account that pays the fee may pay: the sender, its delegate, or its sponsor.
#[test]
fn a_firewalls_fee_cap() {
    let _g = serial();
    amendments(&ON);
    let (a, c, d, s, g) = (secp(151), secp(152), secp(153), secp(154), secp(155));
    let mut plain = World::new();
    for k in [&a, &c, &d, &s, &g] {
        plain = plain.root(&k.id(), 0, json!({}));
    }
    let cap = |w: World, who: &Key| preauth(firewall(w, who, &c, json!({"MaxFee": "5000"})), who, &d.id(), 0);
    let tx = |fee: u64| {
        let mut t = pay(&a, &d, json!("5"));
        t["Fee"] = json!(fee.to_string());
        t
    };
    let mut t = Table::default();
    let own = cap(plain.clone(), &a);
    t.row("F1 at the cap", &single(tx(5_000), &a), &own, "Valid", false);
    t.row("F2 a drop above", &single(tx(5_001), &a), &own, BLOCK, false);
    let none = preauth(firewall(plain.clone(), &a, &c, json!({})), &a, &d.id(), 0);
    t.row("F3 a firewall without a cap", &single(tx(5_001), &a), &none, "Valid", false);
    // The counterparty's signature does not lift it (AlphaNet's build; XRPLF's `xrplf/firewall` branch lifts it).
    let id = h(&firewall_key(&a));
    let mut lift = typed("FirewallSet", &a, 5_001, json!({"FirewallID": id, "MaxFee": "9000"}));
    let co = |t: Value| cosigned(t, &a, "CounterpartySignature", CPT, &[(c.id(), &c)], false);
    t.row("F4 the counterparty signs to raise it, above it", &co(lift.clone()), &own, BLOCK, false);
    lift["Fee"] = json!("5000");
    t.row("F5 the same, at it", &co(lift), &own, "Valid", false);

    let sponsored = |fee: u64, flags: u32| {
        let mut x = tx(fee);
        (x["Sponsor"], x["SponsorFlags"]) = (json!(s.addr()), json!(flags));
        cosigned(x, &a, "SponsorSignature", (b"SPN\0", b"SPM\0"), &[(s.id(), &s)], false)
    };
    t.row("F6 a sponsor pays, above the sender's cap", &sponsored(5_001, 1), &own, "Valid", false);
    t.row("F7 a sponsor pays, above its own", &sponsored(5_001, 1), &cap(plain.clone(), &s), BLOCK, false);
    t.row("F8 a sponsor of the reserve alone, above the sender's", &sponsored(5_001, 2), &own, BLOCK, false);
    let may = |w: World| {
        let e = json!({"LedgerEntryType": "Delegate", "Account": a.addr(), "Authorize": g.addr(), "Flags": 0, "OwnerNode": "0",
                       "Permissions": [{"Permission": {"PermissionValue": 1}}]});
        put(w, sha512_half(&[&[0x00, 0x45][..], &a.id()[..], &g.id()[..]].concat()), e)
    };
    let by = |fee: u64| single(with(tx(fee), json!({"Delegate": g.addr()})), &g);
    t.row("F9 the delegate pays, above the account's cap", &by(5_001), &may(own.clone()), "Valid", false);
    t.row("F10 the delegate pays, above its own", &by(5_001), &may(cap(plain, &g)), BLOCK, false);
    t.finish();
}

/// The firewall's spending limits (`checkFirewallLimits`): what the transaction's own fields let out, beside what the
/// period has spent; and an asset with no limit while the firewall refuses those.
#[test]
fn a_firewalls_spending_limits() {
    let _g = serial();
    amendments(&ON);
    set_parent_close_time(Some(NOW));
    // b: the backup (`authority_world::firewall`).
    let (a, c, d, i) = (secp(161), secp(162), secp(163), secp(164));
    let b = [0x66; 20];
    let mut plain = World::new();
    for k in [&a, &c, &d, &i] {
        plain = plain.root(&k.id(), 0, json!({}));
    }
    let wall = |w: World, extra: Value| preauth(preauth(firewall(w, &a, &c, extra), &a, &d.id(), 0), &a, &b, 0);
    let limit = |amount: Value, spent: Value, start: u32| json!({"LimitAmount": amount, "Period": 3_600, "Spent": spent, "StartDate": start});
    // 5 XRP an hour, 3 spent, the period begun at `start`.
    let xrp = |start: u32| wall(plain.clone().root(&a.id(), 0, json!({"FirewallLimit": limit(json!("5000000"), json!("3000000"), start)})), json!({}));
    let one = |x: Value| single(x, &a);
    let send = |drops: &str| one(pay(&a, &d, json!(drops)));
    let mut t = Table::default();
    t.row("L1 the rest of it", &send("2000000"), &xrp(NOW - 100), "Valid", false);
    t.row("L2 a drop more", &send("2000001"), &xrp(NOW - 100), LIMIT, false);
    t.row("L3 the period's last second", &send("2000001"), &xrp(NOW - 3_599), LIMIT, false);
    t.row("L4 the next period: all of it", &send("5000000"), &xrp(NOW - 3_600), "Valid", false);
    t.row("L5 the next period: a drop more", &send("5000001"), &xrp(NOW - 3_600), LIMIT, false);
    let mut home = pay(&a, &d, json!("9000000"));
    home["Destination"] = json!(addr(&b));
    t.row("L6 to the backup, more than the limit", &one(home.clone()), &xrp(NOW - 100), "Valid", false);
    let refuses = wall(plain.clone(), json!({"UnlistedAssets": 1}));
    t.row("L7 no limit, and unlisted assets are refused", &send("1"), &refuses, LIMIT, false);
    t.row("L8 the same, to the backup", &one(home), &refuses, "Valid", false);
    t.row("L9 no limit, unlisted assets are not refused", &send("9000000"), &wall(plain.clone(), json!({})), "Valid", false);

    // The other types that commit value.
    let to = |kind: &str, extra: Value| one(with(typed(kind, &a, 100, json!({"Destination": d.addr()})), extra));
    let near = xrp(NOW - 100);
    for (n, want) in [("2000000", "Valid"), ("2000001", LIMIT)] {
        t.row(&format!("V1 an escrow of {n}"), &to("EscrowCreate", json!({"Amount": n, "FinishAfter": 900_000_000})), &near, want, false);
        let open = json!({"Amount": n, "SettleDelay": 60, "PublicKey": h(a.pk())});
        t.row(&format!("V2 a channel of {n}"), &to("PaymentChannelCreate", open), &near, want, false);
        t.row(&format!("V3 a check of {n}"), &to("CheckCreate", json!({"SendMax": n})), &near, want, false);
        let buy = json!({"NFTokenID": h(&[0xAB; 32]), "Amount": n, "Owner": c.addr()});
        t.row(&format!("V4 an NFT bid of {n}"), &to("NFTokenCreateOffer", buy), &near, want, false);
        let ch = channel(near.clone(), [0xC1; 32], &a, &d, None);
        let more = one(typed("PaymentChannelFund", &a, 100, json!({"Channel": h(&[0xC1; 32]), "Amount": n})));
        t.row(&format!("V5 a channel's {n} more"), &more, &ch, want, false);
    }
    let sell = json!({"NFTokenID": h(&[0xAB; 32]), "Amount": "9000000", "Flags": 1});
    t.row("V6 an NFT asked 9 XRP for", &to("NFTokenCreateOffer", sell), &near, "Valid", false);
    t.row("V7 a TicketCreate", &one(typed("TicketCreate", &a, 100, json!({"TicketCount": 1}))), &near, "Valid", false);

    // Issued money: the limit is on the account's side of its line; SendMax is what may leave.
    let dollars = |spent: &str| {
        let l = limit(iou(&i, "5"), iou(&i, spent), NOW - 100);
        line(wall(plain.clone(), json!({})), &a, &i, 0, "100", if a.id() < i.id() { "50" } else { "-50" }, Some(l))
    };
    let usd_pay = |v: &str, max: Option<&str>| {
        let mut x = pay(&a, &d, iou(&i, v));
        if let Some(m) = max {
            x["SendMax"] = iou(&i, m);
        }
        one(x)
    };
    t.row("I1 the rest of it", &usd_pay("2", None), &dollars("3"), "Valid", false);
    t.row("I2 a little more", &usd_pay("2.000000000000001", None), &dollars("3"), LIMIT, false);
    t.row("I3 SendMax is what counts", &usd_pay("1", Some("2.5")), &dollars("3"), LIMIT, false);
    t.row("I4 sixteen digits below the limit", &usd_pay("1", None), &dollars("4.000000000000001"), LIMIT, false);
    // The limit on the peer's side is the peer's.
    let theirs = {
        let l = limit(iou(&i, "5"), iou(&i, "3"), NOW - 100);
        let balance = if a.id() < i.id() { "50" } else { "-50" };
        line(wall(plain.clone(), json!({})), &i, &a, 0, "0", balance, Some(l))
    };
    t.row("I5 a limit on the other side of the line", &usd_pay("9", None), &theirs, "Valid", false);
    // Its own money has no limit anywhere: refused only when unlisted assets are.
    let mine = |v: &str| one(pay(&a, &d, iou(&a, v)));
    t.row("I6 its own money", &mine("9"), &near, "Valid", false);
    t.row("I7 its own money, unlisted assets refused", &mine("9"), &refuses, LIMIT, false);

    let mut token = [0u8; 24];
    token[..4].copy_from_slice(&7u32.to_be_bytes());
    token[4..].copy_from_slice(&i.id());
    let mpt = |v: &str| json!({"mpt_issuance_id": h(&token), "value": v});
    let e = json!({"LedgerEntryType": "MPToken", "Account": a.addr(), "MPTokenIssuanceID": h(&token), "Flags": 0, "OwnerNode": "0",
                   "MPTAmount": "50", "FirewallLimit": limit(mpt("5"), mpt("3"), NOW - 100)});
    let holds = put(wall(plain.clone(), json!({})), keylet::mptoken_key(&keylet::mpt_issuance_key(&token), &a.id()).0, e);
    t.row("M1 the rest of a token's", &one(pay(&a, &d, mpt("2"))), &holds, "Valid", false);
    t.row("M2 one more", &one(pay(&a, &d, mpt("3"))), &holds, LIMIT, false);

    // The time is asked for only when the answer turns on it.
    set_parent_close_time(None);
    t.row("Z1 the time not known, within the limit anyway", &send("2000000"), &xrp(NOW - 100), "Valid", false);
    t.row("Z2 the time not known, above the whole limit", &send("5000001"), &xrp(NOW - 100), LIMIT, false);
    t.row("Z3 the time not known, and it decides", &send("2000001"), &xrp(NOW - 100), "Valid", true);
    set_parent_close_time(Some(NOW));
    let off: Vec<&str> = ON.iter().filter(|n| **n != "FirewallLimits").copied().collect();
    amendments(&off);
    t.row("Z4 FirewallLimits off", &send("9000000"), &xrp(NOW - 100), "Valid", false);
    set_parent_close_time(None);
    t.finish();
}

/// A FirewallLimitSet nobody else signed may only tighten (`isLoosening`).
#[test]
fn whether_a_limit_loosens() {
    let _g = serial();
    amendments(&ON);
    let (a, c, i) = (secp(171), secp(172), secp(173));
    let plain = [&a, &c, &i].iter().fold(World::new(), |w, k| w.root(&k.id(), 0, json!({})));
    let has = |refuses: bool, limited: bool| {
        let root = if limited {
            json!({"FirewallLimit": {"LimitAmount": "5000000", "Period": 3_600, "Spent": "0", "StartDate": 0}})
        } else {
            json!({})
        };
        firewall(plain.clone().root(&a.id(), 0, root), &a, &c, if refuses { json!({"UnlistedAssets": 1}) } else { json!({}) })
    };
    let set = |amount: &str, period: u32| {
        single(typed("FirewallLimitSet", &a, 100, json!({"Asset": {"currency": "XRP"}, "LimitAmount": amount, "Period": period})), &a)
    };
    let gone = single(typed("FirewallLimitSet", &a, 100, json!({"Asset": {"currency": "XRP"}, "Flags": 1})), &a);
    let bad = "Invalid temBAD_SIGNER";
    let mut t = Table::default();
    t.row("S1 a first limit", &set("5000000", 3_600), &has(false, false), "Valid", false);
    t.row("S2 a first limit, unlisted assets refused until now", &set("5000000", 3_600), &has(true, false), bad, false);
    t.row("S3 the same again", &set("5000000", 3_600), &has(false, true), "Valid", false);
    t.row("S4 a lower amount", &set("4999999", 3_600), &has(false, true), "Valid", false);
    t.row("S5 a higher amount", &set("5000001", 3_600), &has(false, true), bad, false);
    t.row("S6 a longer period", &set("5000000", 3_601), &has(false, true), "Valid", false);
    t.row("S7 a shorter period", &set("5000000", 3_599), &has(false, true), bad, false);
    t.row("S8 a lower amount, a shorter period", &set("1", 3_599), &has(false, true), bad, false);
    t.row("S9 the limit deleted", &gone, &has(false, true), bad, false);
    t.row("S10 deleted, unlisted assets refused after", &gone, &has(true, true), "Valid", false);
    // On a line, by value.
    let l = |v: &str| json!({"LimitAmount": iou(&i, v), "Period": 3_600, "Spent": iou(&i, "0"), "StartDate": 0});
    let w = line(has(false, false), &a, &i, side(&a, &i, 0x0001_0000), "100", "0", Some(l("5")));
    let on_usd = |v: &str| {
        let asset = json!({"currency": "USD", "issuer": i.addr()});
        single(typed("FirewallLimitSet", &a, 100, json!({"Asset": asset, "LimitAmount": iou(&i, v), "Period": 3_600})), &a)
    };
    t.row("S11 a line's, lower", &on_usd("4.999999999999999"), &w, "Valid", false);
    t.row("S12 a line's, higher", &on_usd("5.000000000000001"), &w, bad, false);
    t.row("S13 a line's, ten times", &on_usd("50"), &w, bad, false);
    t.finish();
}

/// The Firewall's own types' `preflight`.
#[test]
fn the_firewalls_types_well_formed() {
    let _g = serial();
    amendments(&ON);
    let (a, c, i) = (secp(181), secp(182), secp(183));
    let w = [&a, &c, &i].iter().fold(World::new(), |w, k| w.root(&k.id(), 0, json!({})));
    let id = h(&firewall_key(&a));
    let zero = addr(&[0; 20]);
    let set = |x: Value| single(typed("FirewallSet", &a, 100, x), &a);
    let co = |kind: &str, x: Value| cosigned(typed(kind, &a, 100, x), &a, "CounterpartySignature", CPT, &[(c.id(), &c)], false);
    let new = |x: Value| set(with(json!({"Counterparty": c.addr(), "Backup": i.addr()}), x));
    let change = |x: Value| co("FirewallSet", with(json!({"FirewallID": id}), x));
    let pre = |x: Value| co("WithdrawPreauth", with(json!({"FirewallID": id}), x));
    let limit = |x: Value| single(typed("FirewallLimitSet", &a, 100, with(json!({"Asset": {"currency": "XRP"}}), x)), &a);
    let of = |issuer: &Key| json!({"currency": "USD", "issuer": issuer.addr()});
    let mut own = [0u8; 24];
    own[4..].copy_from_slice(&a.id());
    let m = "temMALFORMED";
    reasons(&[
        ("N1 a new firewall", new(json!({"UnlistedAssets": 1, "MaxFee": "0"})), &w, "Valid"),
        ("N2 no counterparty", set(json!({"Backup": i.addr()})), &w, m),
        ("N3 its own counterparty", set(json!({"Counterparty": a.addr(), "Backup": i.addr()})), &w, m),
        ("N4 no backup", set(json!({"Counterparty": c.addr()})), &w, m),
        ("N5 its own backup", set(json!({"Counterparty": c.addr(), "Backup": a.addr()})), &w, m),
        ("N6 neither 0 nor 1", new(json!({"UnlistedAssets": 2})), &w, m),
        ("N7 a cap that is not XRP", new(json!({"MaxFee": iou(&i, "1")})), &w, "temBAD_AMOUNT"),
        ("N8 a negative cap", new(json!({"MaxFee": "-5"})), &w, "temBAD_AMOUNT"),
        ("N9 a flag it does not have", new(json!({"Flags": 1})), &w, "temINVALID_FLAG"),
        ("H1 a change", change(json!({"MaxFee": "5000"})), &w, "Valid"),
        ("H2 a change of the backup", change(json!({"Backup": i.addr()})), &w, m),
        ("H3 a change to itself", change(json!({"Counterparty": a.addr()})), &w, m),
        ("W1 a destination allowed", pre(json!({"Authorize": i.addr()})), &w, "Valid"),
        ("W2 one allowed and one taken back", pre(json!({"Authorize": i.addr(), "Unauthorize": c.addr()})), &w, m),
        ("W3 neither", pre(json!({})), &w, m),
        ("W4 the zero account", pre(json!({"Authorize": zero})), &w, "temINVALID_ACCOUNT_ID"),
        ("W5 itself", pre(json!({"Authorize": a.addr()})), &w, "temCANNOT_PREAUTH_SELF"),
        ("W6 itself taken back", pre(json!({"Unauthorize": a.addr()})), &w, "Valid"),
        ("M1 a limit", limit(json!({"LimitAmount": "5", "Period": 60})), &w, "Valid"),
        ("M2 a year", limit(json!({"LimitAmount": "5", "Period": 31_536_000})), &w, "Valid"),
        ("M3 under a minute", limit(json!({"LimitAmount": "5", "Period": 59})), &w, m),
        ("M4 over a year", limit(json!({"LimitAmount": "5", "Period": 31_536_001})), &w, m),
        ("M5 no amount", limit(json!({"Period": 60})), &w, m),
        ("M6 no period", limit(json!({"LimitAmount": "5"})), &w, m),
        ("M7 an amount of another asset", limit(json!({"LimitAmount": iou(&i, "5"), "Period": 60})), &w, "temBAD_AMOUNT"),
        ("M8 a negative amount", limit(json!({"LimitAmount": "-5", "Period": 60})), &w, "temBAD_AMOUNT"),
        ("M9 nothing at all", limit(json!({"LimitAmount": "0", "Period": 60})), &w, "Valid"),
        ("M10 deleted, with an amount", limit(json!({"LimitAmount": "5", "Flags": 1})), &w, m),
        ("M11 deleted", limit(json!({"Flags": 1})), &w, "Valid"),
        ("M12 a flag it does not have", limit(json!({"LimitAmount": "5", "Period": 60, "Flags": 2})), &w, "temINVALID_FLAG"),
        ("M13 on its own money", limit(json!({"Asset": of(&a), "LimitAmount": iou(&a, "5"), "Period": 60})), &w, "temBAD_ISSUER"),
        ("M14 on its own token", limit(json!({"Asset": {"mpt_issuance_id": h(&own)}, "LimitAmount": "5", "Period": 60})), &w, "temBAD_ISSUER"),
    ]);
    rules();
    let off: Vec<&str> = ON.iter().filter(|n| **n != "FirewallLimits").copied().collect();
    amendments(&off);
    reasons(&[
        ("O1 UnlistedAssets, FirewallLimits off", new(json!({"UnlistedAssets": 1})), &w, "temDISABLED"),
        ("O2 a change nobody else signed, FirewallLimits off", set(json!({"FirewallID": id, "MaxFee": "5"})), &w, "temBAD_SIGNER"),
    ]);
}

/// A transaction its `Delegate` signs (`checkPermission`): the account gave it that type, or a granular permission the
/// transaction keeps to; then its signature is judged as any account's.
#[test]
fn what_a_delegate_may_do() {
    let _g = serial();
    amendments(&ON);
    let (a, g, c, d, i) = (secp(191), secp(192), secp(193), secp(194), secp(195));
    let plain = [&a, &g, &c, &d, &i].iter().fold(World::new(), |w, k| w.root(&k.id(), 0, json!({})));
    let may = |w: &World, p: &[u32]| {
        let list: Vec<Value> = p.iter().map(|v| json!({"Permission": {"PermissionValue": v}})).collect();
        let e = json!({"LedgerEntryType": "Delegate", "Account": a.addr(), "Authorize": g.addr(), "Flags": 0, "OwnerNode": "0",
                       "Permissions": list});
        put(w.clone(), sha512_half(&[&[0x00, 0x45][..], &a.id()[..], &g.id()[..]].concat()), e)
    };
    let by = |x: Value, k: &Key| single(with(x, json!({"Delegate": g.addr()})), k);
    let p = || pay(&a, &d, json!("5"));
    let mut t = Table::default();
    t.row("D1 the type given", &by(p(), &g), &may(&plain, &[1]), "Valid", false);
    t.row("D2 nothing given", &by(p(), &g), &plain, NO_PERMISSION, false);
    t.row("D3 another type given", &by(p(), &g), &may(&plain, &[2, 21]), NO_PERMISSION, false);
    t.row("D4 the account's own key signs", &by(p(), &a), &may(&plain, &[1]), "Invalid tefBAD_AUTH", false);
    t.row("D5 another key signs", &by(p(), &c), &may(&plain, &[1]), "Invalid tefBAD_AUTH", false);
    let regular = plain.clone().root(&g.id(), 0, json!({"RegularKey": c.addr()}));
    t.row("D6 the delegate's regular key", &by(p(), &c), &may(&regular, &[1]), "Valid", false);
    let off = plain.clone().root(&g.id(), DISABLE_MASTER, json!({"RegularKey": c.addr()}));
    t.row("D7 the delegate's master key, disabled", &by(p(), &g), &may(&off, &[1]), "Invalid tefMASTER_DISABLED", false);
    let listed = plain.clone().signer_list(&g.id(), 1, &[(c.id(), 1)]);
    let many = multi(with(p(), json!({"Delegate": g.addr()})), &[(c.id(), &c)]);
    t.row("D8 the delegate's signer list", &many, &may(&listed, &[1]), "Valid", false);
    t.row("D9 signers, and it has no list", &many, &may(&plain, &[1]), "Invalid tefNOT_MULTI_SIGNING", false);

    // Trust lines: one of three acts, on a line there is, its limit unchanged.
    let (set_auth, freeze, thaw) = (0x0001_0000, 0x0010_0000, 0x0020_0000);
    // Who authorizes a line must have asked for it.
    let lined = line(plain.clone().root(&a.id(), 0x0004_0000, json!({})), &a, &i, 0, "10", "0", None);
    let trust = |limit: &str, flags: u32, extra: Value| {
        by(with(typed("TrustSet", &a, 100, json!({"LimitAmount": iou(&i, limit), "Flags": flags})), extra), &g)
    };
    for (what, given, flag) in [("authorized", 65_537, set_auth), ("frozen", 65_538, freeze), ("thawed", 65_539, thaw)] {
        t.row(&format!("G1 a line {what}"), &trust("10", flag, json!({})), &may(&lined, &[given]), "Valid", false);
        let other = if given == 65_538 { 65_539 } else { 65_538 };
        t.row(&format!("G2 a line {what}, another permission"), &trust("10", flag, json!({})), &may(&lined, &[other]), NO_PERMISSION, false);
    }
    t.row("G3 frozen, its limit changed", &trust("11", freeze, json!({})), &may(&lined, &[65_538]), NO_PERMISSION, false);
    t.row("G4 frozen, no such line", &trust("10", freeze, json!({})), &may(&plain, &[65_538]), NO_PERMISSION, false);
    t.row("G5 frozen, with QualityIn", &trust("10", freeze, json!({"QualityIn": 5})), &may(&lined, &[65_538]), NO_PERMISSION, false);
    t.row("G6 frozen and authorized, both given", &trust("10", freeze | set_auth, json!({})), &may(&lined, &[65_537, 65_538]), "Valid", false);
    t.row("G7 the whole type given", &trust("11", freeze, json!({"QualityIn": 5})), &may(&plain, &[21]), "Valid", false);

    // An AccountSet: one field each.
    let set = |x: Value| by(typed("AccountSet", &a, 100, x), &g);
    let key = h(c.pk());
    for (what, given, field) in [
        ("Domain", 65_540, json!({"Domain": "6162"})),
        ("EmailHash", 65_541, json!({"EmailHash": h(&[7; 16])})),
        ("MessageKey", 65_542, json!({"MessageKey": key})),
        ("TransferRate", 65_543, json!({"TransferRate": 1_100_000_000})),
        ("TickSize", 65_544, json!({"TickSize": 5})),
    ] {
        t.row(&format!("S1 {what}"), &set(field.clone()), &may(&plain, &[given]), "Valid", false);
        let other = if given == 65_540 { 65_541 } else { 65_540 };
        t.row(&format!("S2 {what}, another permission"), &set(field), &may(&plain, &[other]), NO_PERMISSION, false);
    }
    t.row("S3 two fields, one given", &set(json!({"Domain": "6162", "TickSize": 5})), &may(&plain, &[65_540]), NO_PERMISSION, false);
    t.row("S4 two fields, both given", &set(json!({"Domain": "6162", "TickSize": 5})), &may(&plain, &[65_540, 65_544]), "Valid", false);
    t.row("S5 a flag set", &set(json!({"SetFlag": 1})), &may(&plain, &[65_540]), NO_PERMISSION, false);
    t.row("S6 with a memo and a source tag", &set(json!({"Domain": "6162", "SourceTag": 3, "LastLedgerSequence": 900,
           "Memos": [{"Memo": {"MemoData": "AB"}}]})), &may(&plain, &[65_540]), "Valid", false);

    // Money the account issues (65,545) or gives back to its issuer (65,546).
    let (mint, burn) = (65_545, 65_546);
    let own = |v: &str| by(pay(&a, &d, iou(&a, v)), &g);
    let back = |v: &str| by(pay(&a, &i, iou(&i, v)), &g);
    // d trusts a for 100 and holds `held` of it (negative: d issued to a).
    let holder = |limit: &str, held: i64| {
        let balance = if d.id() < a.id() { held } else { -held };
        line(plain.clone(), &d, &a, 0, limit, &balance.to_string(), None)
    };
    t.row("P1 issued to a holder", &own("5"), &may(&holder("100", 0), &[mint]), "Valid", false);
    t.row("P2 issued, only giving back allowed", &own("5"), &may(&holder("100", 0), &[burn]), NO_PERMISSION, false);
    t.row("P3 issued to one that does not trust it", &own("5"), &may(&holder("0", 0), &[mint]), NO_PERMISSION, false);
    t.row("P4 issued, no line", &own("5"), &may(&plain, &[mint]), NO_PERMISSION, false);
    let owns = |held: i64| {
        let balance = if a.id() < i.id() { held } else { -held };
        line(plain.clone(), &a, &i, 0, "100", &balance.to_string(), None)
    };
    t.row("P5 given back", &back("5"), &may(&owns(50), &[burn]), "Valid", false);
    t.row("P6 given back, all of it", &back("50"), &may(&owns(50), &[burn]), "Valid", false);
    t.row("P7 given back, more than it holds", &back("50.00000000000001"), &may(&owns(50), &[burn]), NO_PERMISSION, false);
    t.row("P8 given back, only issuing allowed", &back("5"), &may(&owns(50), &[mint]), NO_PERMISSION, false);
    t.row("P9 to a third account", &by(pay(&a, &d, iou(&i, "5")), &g), &may(&owns(50), &[mint, burn]), NO_PERMISSION, false);
    t.row("P10 XRP", &by(p(), &g), &may(&plain, &[mint, burn]), NO_PERMISSION, false);
    let max = by(with(pay(&a, &i, iou(&i, "5")), json!({"SendMax": "9"})), &g);
    t.row("P11 another asset sent", &max, &may(&owns(50), &[burn]), NO_PERMISSION, false);
    let partial = by(with(pay(&a, &i, iou(&i, "5")), json!({"SendMax": iou(&i, "6"), "Flags": 0x0002_0000})), &g);
    t.row("P12 a partial payment", &partial, &may(&owns(50), &[burn]), NO_PERMISSION, false);
    let token = |issuer: &Key| {
        let mut id = [0u8; 24];
        id[3] = 7;
        id[4..].copy_from_slice(&issuer.id());
        json!({"mpt_issuance_id": h(&id), "value": "5"})
    };
    t.row("P13 its own token issued", &by(pay(&a, &d, token(&a)), &g), &may(&plain, &[mint]), "Valid", false);
    t.row("P14 a token given back", &by(pay(&a, &i, token(&i)), &g), &may(&plain, &[burn]), "Valid", false);
    t.row("P15 a token to a third account", &by(pay(&a, &d, token(&i)), &g), &may(&plain, &[mint, burn]), NO_PERMISSION, false);

    let lock = |flag: u32| {
        let mut id = [0u8; 24];
        id[4..].copy_from_slice(&a.id());
        by(typed("MPTokenIssuanceSet", &a, 100, json!({"MPTokenIssuanceID": h(&id), "Holder": d.addr(), "Flags": flag})), &g)
    };
    t.row("K1 a token locked", &lock(1), &may(&plain, &[65_547]), "Valid", false);
    t.row("K2 a token unlocked", &lock(2), &may(&plain, &[65_548]), "Valid", false);
    t.row("K3 a token unlocked, only locking given", &lock(2), &may(&plain, &[65_547]), NO_PERMISSION, false);
    t.finish();
}

/// A delegate behind the account's firewall, and one a sponsor pays for.
#[test]
fn a_delegate_with_a_firewall_or_a_sponsor() {
    let _g = serial();
    amendments(&ON);
    set_parent_close_time(Some(NOW));
    let (a, g, c, d, s) = (secp(201), secp(202), secp(203), secp(204), secp(205));
    let plain = [&a, &g, &c, &d, &s].iter().fold(World::new(), |w, k| w.root(&k.id(), 0, json!({})));
    let may = |w: World| {
        let e = json!({"LedgerEntryType": "Delegate", "Account": a.addr(), "Authorize": g.addr(), "Flags": 0, "OwnerNode": "0",
                       "Permissions": [{"Permission": {"PermissionValue": 1}}]});
        put(w, sha512_half(&[&[0x00, 0x45][..], &a.id()[..], &g.id()[..]].concat()), e)
    };
    let by = |to: &Key| single(with(pay(&a, to, json!("5")), json!({"Delegate": g.addr()})), &g);
    let mut t = Table::default();
    let behind = may(preauth(firewall(plain.clone(), &a, &c, json!({})), &a, &d.id(), 0));
    t.row("W1 the account's firewall, an allowed destination", &by(&d), &behind, "Valid", false);
    t.row("W2 the account's firewall, another", &by(&c), &behind, BLOCK, false);
    t.row("W3 the delegate's own firewall is not asked", &by(&c), &may(firewall(plain.clone(), &g, &c, json!({}))), "Valid", false);

    let sponsored = |flags: u32, signed: bool| {
        let x = with(pay(&a, &d, json!("5")), json!({"Delegate": g.addr(), "Sponsor": s.addr(), "SponsorFlags": flags}));
        if signed { cosigned(x, &g, "SponsorSignature", (b"SPN\0", b"SPM\0"), &[(s.id(), &s)], false) } else { single(x, &g) }
    };
    t.row("S1 a sponsor that signed", &sponsored(1, true), &may(plain.clone()), "Valid", false);
    t.finish();

    rules();
    amendments(&ON);
    let agreed = |with_whom: &Key| {
        let e = json!({"LedgerEntryType": "Sponsorship", "Owner": s.addr(), "Sponsee": with_whom.addr(), "FeeAmount": "1000", "Flags": 0,
                       "OwnerNode": "0", "SponseeNode": "0"});
        put(may(plain.clone()), sha512_half(&[&[0x00, 0x3E][..], &s.id()[..], &with_whom.id()[..]].concat()), e)
    };
    reasons(&[
        ("S2 unsigned, agreed with the delegate", sponsored(1, false), &agreed(&g), "Valid"),
        ("S3 unsigned, agreed with the account", sponsored(1, false), &agreed(&a), "terNO_PERMISSION"),
        ("S4 the reserve sponsored too", sponsored(3, true), &may(plain.clone()), "temINVALID"),
    ]);
    set_parent_close_time(None);
}

/// Which types a `Delegate` may stand on at all (`preflight1`), and what a DelegateSet may give (`DelegateSet::preflight`).
#[test]
fn what_can_be_delegated() {
    let _g = serial();
    amendments(&ON);
    let (a, g) = (secp(211), secp(212));
    let w = [&a, &g].iter().fold(World::new(), |w, k| w.root(&k.id(), 0, json!({})));
    let by = |kind: &str, x: Value| single(with(typed(kind, &a, 200_000, x), json!({"Delegate": g.addr()})), &g);
    let give = |p: &[u32]| {
        let list: Vec<Value> = p.iter().map(|v| json!({"Permission": {"PermissionValue": v}})).collect();
        single(typed("DelegateSet", &a, 100, json!({"Authorize": g.addr(), "Permissions": list})), &a)
    };
    let m = "temMALFORMED";
    reasons(&[
        ("T1 a SetRegularKey", by("SetRegularKey", json!({})), &w, "temINVALID"),
        ("T2 a SignerListSet", by("SignerListSet", json!({"SignerQuorum": 0})), &w, "temINVALID"),
        ("T3 an AccountDelete", by("AccountDelete", json!({"Destination": g.addr()})), &w, "temINVALID"),
        ("T4 a FirewallSet", by("FirewallSet", json!({"Counterparty": g.addr(), "Backup": addr(&[0x66; 20])})), &w, "temINVALID"),
        ("T5 an AccountSet: parts of it may be", by("AccountSet", json!({"Domain": "61"})), &w, "terNO_DELEGATE_PERMISSION"),
        ("T6 a TicketCreate", by("TicketCreate", json!({"TicketCount": 1})), &w, "terNO_DELEGATE_PERMISSION"),
        ("G1 a Payment given", give(&[1]), &w, "Valid"),
        ("G2 nothing given (tecNO_ENTRY later)", give(&[]), &w, "Valid"),
        ("G3 the same twice", give(&[1, 1]), &w, m),
        ("G4 eleven of them", give(&[1, 2, 3, 5, 8, 9, 11, 14, 15, 16, 17]), &w, "temARRAY_TOO_LARGE"),
        ("G5 an AccountSet given whole", give(&[4]), &w, m),
        ("G6 a part of one", give(&[65_540]), &w, "Valid"),
        ("G7 a granular one there is not", give(&[65_549]), &w, m),
        ("G8 a type there is not", give(&[7]), &w, m),
        ("G9 nothing's number", give(&[0]), &w, m),
        ("G10 a type whose amendment is off (DIDSet)", give(&[50]), &w, m),
        ("G11 one of AlphaNet's own, off (OptionCreate)", give(&[252]), &w, m),
        ("G12 a CredentialCreate", give(&[59]), &w, "Valid"),
        ("G13 to itself", single(typed("DelegateSet", &a, 100, json!({"Authorize": a.addr(), "Permissions": []})), &a), &w, m),
    ]);
}

// ---- what XRPLF has published and AlphaNet does not run yet (`set_firewall_next`) -----------------------------------------

/// A WithdrawPreauth with `DestinationLimits` (array 242, which AlphaNet's definitions do not have): each limit's fields.
fn limited(mut w: World, owner: &Key, to: &[u8; 20], limits: &[Value]) -> World {
    w = preauth(w, owner, to, 0);
    let key = sha512_half(&[&[0x00, 0x57][..], &owner.id()[..], &to[..], &0u32.to_be_bytes()].concat());
    let mut e = w.entries[&key].clone();
    e.extend_from_slice(&[0xF0, 242]);
    for l in limits {
        e.extend_from_slice(&[0xE0, 247]);
        e.extend_from_slice(&DEFS.encode(l).unwrap());
        e.push(0xE1);
    }
    e.push(0xF1);
    w.entries.insert(key, e);
    w
}

/// `xrplf/firewall` (172270878b): the counterparty's signature lifts the fee cap, once it is good, on the five types that
/// branch names; and it may not be made by an account or a key that signs the transaction itself (`temMALFORMED`).
#[test]
fn next_the_counterparty_lifts_the_fee_cap() {
    let _g = serial();
    amendments(&ON);
    let (a, c, x, s, m) = (secp(221), secp(222), secp(223), secp(224), secp(225));
    let plain = [&a, &c, &x, &s].iter().fold(World::new(), |w, k| w.root(&k.id(), 0, json!({})));
    let w = firewall(plain.clone(), &a, &c, json!({"MaxFee": "50"}));
    let id = h(&firewall_key(&a));
    let co = |t: Value, k: &Key| cosigned(t, &a, "CounterpartySignature", CPT, &[(k.id(), k)], false);
    let raise = || typed("FirewallSet", &a, 100, json!({"FirewallID": id, "MaxFee": "9000"}));
    let gone = || typed("FirewallDelete", &a, 100, json!({"FirewallID": id}));
    let allow = || typed("WithdrawPreauth", &a, 100, json!({"FirewallID": id, "Authorize": x.addr()}));
    let regkey = || typed("SetRegularKey", &a, 100, json!({"RegularKey": x.addr()}));
    let list = || {
        typed("SignerListSet", &a, 100,
              json!({"SignerQuorum": 1, "SignerEntries": [{"SignerEntry": {"Account": x.addr(), "SignerWeight": 1}}]}))
    };
    let limit = || typed("FirewallLimitSet", &a, 100, json!({"Asset": {"currency": "XRP"}, "LimitAmount": "5", "Period": 3_600}));
    let bad = "Invalid tefBAD_AUTH";
    let mut t = Table::default();
    for (next, name) in [(false, "now"), (true, "next")] {
        set_firewall_next(next);
        let or = |then: &'static str| if next { then } else { BLOCK };
        t.row(&format!("F1 {name}: raised"), &co(raise(), &c), &w, or("Valid"), false);
        t.row(&format!("F2 {name}: raised, a stranger signs"), &co(raise(), &x), &w, or(bad), false);
        t.row(&format!("F3 {name}: deleted"), &co(gone(), &c), &w, or("Valid"), false);
        t.row(&format!("F4 {name}: a destination allowed"), &co(allow(), &c), &w, or("Valid"), false);
        t.row(&format!("F5 {name}: a new regular key"), &co(regkey(), &c), &w, or("Valid"), false);
        t.row(&format!("F6 {name}: a new signer list"), &co(list(), &c), &w, or("Valid"), false);
        t.row(&format!("F7 {name}: a limit, which the branch does not name"), &co(limit(), &c), &w, BLOCK, false);
        t.row(&format!("F8 {name}: nobody else signs"), &single(regkey(), &a), &w, BLOCK, false);
        let sponsored = |k: &Key| {
            let t = with(raise(), json!({"Sponsor": s.addr(), "SponsorFlags": 1}));
            let mut one = cosigned_only(t, &a, "CounterpartySignature", b"CPT\0", k);
            one = cosigned_only(one, &a, "SponsorSignature", b"SPN\0", &s);
            single(one, &a)
        };
        let capped = firewall(w.clone(), &s, &c, json!({"MaxFee": "50"}));
        t.row(&format!("F9 {name}: a sponsor pays"), &sponsored(&c), &w, "Valid", false);
        t.row(&format!("F10 {name}: a sponsor above its own cap"), &sponsored(&c), &capped, BLOCK, false);
    }
    t.finish();

    // Who may be the counterparty's signer.
    rules();
    amendments(&ON);
    let w = firewall(plain, &a, &c, json!({}));
    let own = w.clone().root(&c.id(), 0, json!({"RegularKey": a.addr()}));
    let many = |who: &[([u8; 20], &Key)]| cosigned(regkey(), &a, "CounterpartySignature", CPT, who, true);
    let both = w.clone().signer_list(&c.id(), 1, &[(a.id(), 1), (m.id(), 1)]);
    let rows = |same: &'static str| {
        vec![
            ("S1 the account's key, the counterparty's regular key", co(regkey(), &a), &own, same),
            ("S2 the account in the counterparty's list", many(&[(a.id(), &a)]), &both, same),
            ("S3 another of the list", many(&[(m.id(), &m)]), &both, "Valid"),
            ("S4 the two of them", many(&[(a.id(), &a), (m.id(), &m)]), &both, same),
        ]
    };
    reasons(&rows("Valid"));
    rules();
    amendments(&ON);
    set_firewall_next(true);
    reasons(&rows("temMALFORMED"));
}

/// `xrplf/firewall-destination-limits` (c2f773ea82): a destination the account allowed is bound by its own limits alone; any
/// other by what is left of the account's limit, which is now an allowance for anybody.
#[test]
fn next_a_limit_for_each_destination() {
    let _g = serial();
    amendments(&ON);
    set_parent_close_time(Some(NOW));
    let (a, c, d, e, n, i) = (secp(231), secp(232), secp(233), secp(234), secp(235), secp(236));
    let limit = |amount: Value, spent: Value, start: u32| json!({"LimitAmount": amount, "Period": 3_600, "Spent": spent, "StartDate": start});
    let xrp = |start: u32| limit(json!("5000000"), json!("3000000"), start);
    let roots = |own: Value| {
        let w = [&c, &d, &e, &n, &i].iter().fold(World::new(), |w, k| w.root(&k.id(), 0, json!({})));
        w.root(&a.id(), 0, own)
    };
    // d: allowed, no limits. e: allowed, 5 XRP an hour, 3 spent. n: not allowed. The account's own limit is the same.
    let make = |own: Value, wall: Value, start: u32| {
        limited(preauth(firewall(roots(own), &a, &c, wall), &a, &d.id(), 0), &a, &e.id(), &[xrp(start)])
    };
    let w = make(json!({"FirewallLimit": xrp(NOW - 100)}), json!({}), NOW - 100);
    let none = make(json!({}), json!({}), NOW - 3_600);
    let refuses = make(json!({}), json!({"UnlistedAssets": 1}), NOW - 100);
    let send = |to: &Key, amount: Value| single(pay(&a, to, amount), &a);
    let token = h(&[0xAB; 32]);
    let offer = |to: &Key, drops: &str, sell: u32| {
        let mut t = typed("NFTokenCreateOffer", &a, 100, json!({"NFTokenID": token, "Amount": drops, "Destination": to.addr()}));
        if sell == 0 {
            t["Owner"] = json!(c.addr());
        }
        t["Flags"] = json!(sell);
        single(t, &a)
    };
    let ch = channel(channel(w.clone(), [0xC1; 32], &a, &n, None), [0xC2; 32], &a, &e, None);
    let fund = |id: [u8; 32], drops: &str| single(typed("PaymentChannelFund", &a, 100, json!({"Channel": h(&id), "Amount": drops})), &a);
    let mut t = Table::default();
    // (what, the transaction, the ledger, AlphaNet's answer now, the next one)
    let rows: Vec<(&str, Vec<u8>, &World, &str, &str)> = vec![
        ("R1 allowed, no limits of its own: more than the account's", send(&d, json!("9000000")), &w, LIMIT, "Valid"),
        ("R2 allowed, the 2 left of its limit", send(&e, json!("2000000")), &w, "Valid", "Valid"),
        ("R3 a drop more", send(&e, json!("2000001")), &w, LIMIT, LIMIT),
        ("R4 the same, no limit on the account", send(&e, json!("5000001")), &none, "Valid", LIMIT),
        ("R5 its next period", send(&e, json!("5000000")), &none, "Valid", "Valid"),
        ("R6 allowed, an asset its limits do not name", send(&e, iou(&i, "1")), &w, "Valid", LIMIT),
        ("R7 not allowed, the 2 left of the account's", send(&n, json!("2000000")), &w, BLOCK, "Valid"),
        ("R8 not allowed, a drop more", send(&n, json!("2000001")), &w, BLOCK, BLOCK),
        ("R9 not allowed, no limit on the account", send(&n, json!("1")), &none, BLOCK, BLOCK),
        ("R10 not allowed, an asset without a limit", send(&n, iou(&i, "1")), &w, BLOCK, BLOCK),
        ("R11 allowed, unlisted assets refused", send(&d, json!("1")), &refuses, LIMIT, "Valid"),
        ("R12 an NFT bid, allowed, more than the account's", offer(&d, "2000001", 0), &w, LIMIT, LIMIT),
        ("R13 an NFT bid, not allowed", offer(&n, "1", 0), &w, BLOCK, BLOCK),
        ("R14 a channel, not allowed, what is left", fund([0xC1; 32], "2000000"), &ch, BLOCK, "Valid"),
        ("R15 a channel, not allowed, more", fund([0xC1; 32], "2000001"), &ch, BLOCK, BLOCK),
        ("R16 a channel, allowed, more than its limit", fund([0xC2; 32], "2000001"), &ch, LIMIT, LIMIT),
        ("R17 no such channel", fund([0xC9; 32], "1"), &ch, BLOCK, BLOCK),
        ("R18 to itself", single(with(pay(&a, &a, iou(&i, "1")), json!({"SendMax": "2000000"})), &a), &w, BLOCK, BLOCK),
    ];
    for (next, name) in [(false, "now"), (true, "next")] {
        set_firewall_next(next);
        for (what, blob, w, now, then) in &rows {
            t.row(&format!("{name}: {what}"), blob, w, if next { then } else { now }, false);
        }
    }
    set_parent_close_time(None);
    t.row("next: Z1 the time not known, and a destination's limit turns on it", &send(&e, json!("2000001")), &w, "Valid", true);
    t.row("next: Z2 the time not known, and the allowance turns on it", &send(&n, json!("2000001")), &w, "Valid", true);
    t.row("next: Z3 the time not known, more than the whole allowance", &send(&n, json!("5000001")), &w, BLOCK, false);
    t.finish();
}

/// The same branch: a FirewallLimitSet for one destination, a WithdrawPreauth with a limit, and what loosens.
#[test]
fn next_who_may_limit_a_destination() {
    let _g = serial();
    amendments(&ON);
    let (a, c, d, e, n, i) = (secp(241), secp(242), secp(243), secp(244), secp(245), secp(246));
    let l = |amount: Value, zero: Value| json!({"LimitAmount": amount, "Period": 3_600, "Spent": zero, "StartDate": 0});
    let plain = [&a, &c, &d, &e, &n, &i].iter().fold(World::new(), |w, k| w.root(&k.id(), 0, json!({})));
    let w = preauth(firewall(plain, &a, &c, json!({})), &a, &d.id(), 0);
    let one = limited(w.clone(), &a, &e.id(), &[l(json!("5000000"), json!("0"))]);
    let two = limited(w, &a, &e.id(), &[l(json!("5000000"), json!("0")), l(iou(&i, "5"), iou(&i, "0"))]);
    let backup = preauth(one.clone(), &a, &[0x66; 20], 0);
    let xrp = json!({"currency": "XRP"});
    let of = |k: &Key| json!({"currency": "USD", "issuer": k.addr()});
    let set = |x: Value| single(typed("FirewallLimitSet", &a, 100, x), &a);
    let to = |k: &str, asset: &Value, amount: Value, period: u32| {
        set(json!({"Destination": k, "Asset": asset, "LimitAmount": amount, "Period": period}))
    };
    let gone = |asset: &Value| set(json!({"Destination": e.addr(), "Asset": asset, "Flags": 1}));
    let bad = "Invalid temBAD_SIGNER";
    set_firewall_next(true);
    let mut t = Table::default();
    t.row("L1 its first limit", &to(&d.addr(), &xrp, json!("9000000"), 3_600), &one, "Valid", false);
    t.row("L2 lowered", &to(&e.addr(), &xrp, json!("4000000"), 3_600), &one, "Valid", false);
    t.row("L3 raised", &to(&e.addr(), &xrp, json!("5000001"), 3_600), &one, bad, false);
    t.row("L4 a shorter period", &to(&e.addr(), &xrp, json!("5000000"), 3_599), &one, bad, false);
    t.row("L5 another asset, which it could not have had", &to(&e.addr(), &of(&i), iou(&i, "1"), 3_600), &one, bad, false);
    t.row("L6 the last limit deleted", &gone(&xrp), &one, bad, false);
    t.row("L7 one of two deleted", &gone(&xrp), &two, "Valid", false);
    t.row("L8 one that is not there (tecNO_ENTRY)", &gone(&of(&i)), &one, "Valid", false);
    t.row("L9 a destination not allowed (tecNO_ENTRY)", &to(&n.addr(), &xrp, json!("1"), 3_600), &one, "Valid", false);
    t.row("L10 the backup (tecNO_PERMISSION)", &to(&addr(&[0x66; 20]), &xrp, json!("1"), 3_600), &backup, "Valid", false);
    let mine = |amount: &str| set(json!({"Asset": {"currency": "XRP"}, "LimitAmount": amount, "Period": 3_600}));
    t.row("A1 the account's first limit: an allowance for anybody", &mine("5"), &one, bad, false);
    t.row("A2 the account's first limit, nothing", &mine("0"), &one, "Valid", false);
    let by_c = cosigned(typed("FirewallLimitSet", &a, 100, json!({"Destination": e.addr(), "Asset": xrp, "LimitAmount": "9000000", "Period": 60})),
                        &a, "CounterpartySignature", CPT, &[(c.id(), &c)], false);
    t.row("L11 raised, the counterparty signs", &by_c, &one, "Valid", false);
    let by_n = cosigned(typed("FirewallLimitSet", &a, 100, json!({"Destination": e.addr(), "Asset": xrp, "LimitAmount": "9000000", "Period": 60})),
                        &a, "CounterpartySignature", CPT, &[(n.id(), &n)], false);
    t.row("L12 raised, a stranger signs", &by_n, &one, "Invalid tefBAD_AUTH", false);
    t.finish();

    rules();
    amendments(&ON);
    set_firewall_next(true);
    let id = h(&firewall_key(&a));
    let pre = |x: Value| {
        let t = typed("WithdrawPreauth", &a, 100, with(json!({"FirewallID": id}), x));
        cosigned(t, &a, "CounterpartySignature", CPT, &[(c.id(), &c)], false)
    };
    let allow = |x: Value| pre(with(json!({"Authorize": n.addr()}), x));
    let mut own = [0u8; 24];
    own[4..].copy_from_slice(&a.id());
    let own = json!({"mpt_issuance_id": h(&own), "value": "5"});
    let m = "temMALFORMED";
    reasons(&[
        ("P1 allowed with a limit", allow(json!({"LimitAmount": "5", "Period": 60})), &one, "Valid"),
        ("P2 no period", allow(json!({"LimitAmount": "5"})), &one, m),
        ("P3 no amount", allow(json!({"Period": 60})), &one, m),
        ("P4 taken back with a limit", pre(json!({"Unauthorize": e.addr(), "LimitAmount": "5", "Period": 60})), &one, m),
        ("P5 a negative amount", allow(json!({"LimitAmount": "-5", "Period": 60})), &one, "temBAD_AMOUNT"),
        ("P6 under a minute", allow(json!({"LimitAmount": "5", "Period": 59})), &one, m),
        ("P7 its own token", allow(json!({"LimitAmount": own, "Period": 60})), &one, "temBAD_ISSUER"),
        ("P8 its own money", allow(json!({"LimitAmount": iou(&a, "5"), "Period": 60})), &one, "Valid"),
        ("P9 a tag without a destination", set(json!({"Asset": xrp, "LimitAmount": "0", "Period": 60, "DestinationTag": 7})), &one, m),
        ("P10 a destination's limit in its own money", to(&d.addr(), &of(&a), iou(&a, "5"), 60), &one, "Valid"),
        ("P11 the account's in its own money", set(json!({"Asset": of(&a), "LimitAmount": iou(&a, "5"), "Period": 60})), &one, "temBAD_ISSUER"),
    ]);
}
