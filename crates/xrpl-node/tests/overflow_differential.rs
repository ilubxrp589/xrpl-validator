//! IOU overflow in the payment engine and OfferCreate's crossing (port-3.5.0 worker "overflow": G1, G2, P1-P5)
//! against libxrpl through the shim: the same crafted pre-state, the same transaction, both legs, compared result
//! and objects.
//!
//! The pre-state is built by libxrpl itself: accounts, trust lines, FeeSettings and mainnet's Amendments object
//! (taken from the pinned mainnet vector `payment_with_credentials_into_a_deposit_auth_destination_107093959`) are
//! written by hand; every resting offer is then placed by an OfferCreate libxrpl applies, so the offers and their
//! directories are exactly what libxrpl writes. The scenario's transaction runs unsigned under `tapDRY_RUN` (as
//! the 3.4.1 differential's mutants do) on libxrpl and on our engine (`native_apply_one`,
//! `XRPL_FLOW_ENGINE=port`, as the live validator runs).
//!
//! - `OVERFLOW_DIFF_FIX350=1`: fixCleanup3_5_0 joins the Amendments object (both legs). Meaningful only against a
//!   libxrpl that knows it (3.5.0); 3.4.1 ignores an unknown amendment.
//! - `OVERFLOW_DIFF_LIBXRPL=<version>`: the libxrpl version the binary must be linked against (checked first).
//!
//! One `DIFF` line per scenario: AGREE (same result, same objects, same bytes), NOOP[side:key:type] (as AGREE but
//! for objects one side wrote back unchanged — rippled drops such a Modify from the metadata and leaves the bytes
//! as they were, ApplyStateTable.cpp:155) or a difference, with what differs. Needs `--features ffi`.
//!
//! On .220 (2026-12-04), in a p350 worker tree with `ffi/vendor/rippled -> ~/ffi-build/rippled-VER` and
//! `ffi/build -> ~/xrpl-build/p350/ffi350/shim/VER` (ffi350's shims):
//! `OVERFLOW_DIFF_LIBXRPL=VER [OVERFLOW_DIFF_FIX350=1] cargo test -p xrpl-node --features ffi --test
//! overflow_differential -- --nocapture`. Result at p350/overflow: all 12 scenarios AGREE with 3.4.1 and with
//! 3.5.0 (fixCleanup3_5_0 off); with it on, 10 AGREE and 2 NOOP (gross_up_offer, tip_quality: libxrpl writes the
//! destination's AccountRoot back unchanged).
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use xrpl_core::types::Hash256;
use xrpl_ffi::{MutationKind, SleProvider};
use xrpl_ledger::ledger::header::LedgerHeader;
use xrpl_ledger::ledger::keylet;
use xrpl_ledger::ledger::sandbox::SandboxEntry;
use xrpl_ledger::ledger::state::LedgerState;
use xrpl_ledger::shamap::hash::{sha512_half, sha512_half_prefixed, HASH_PREFIX_TRANSACTION_ID};
use xrpl_node::native_apply::{build_txfields, canon_for_encode, hexify_addresses, native_apply_one};

type Key = [u8; 32];
type Pre = BTreeMap<Key, Vec<u8>>;
/// key → (0 created / 1 modified / 2 deleted, object bytes)
type MutMap = BTreeMap<Key, (u8, Vec<u8>)>;

const TAP_DRY_RUN: u32 = 0x1000;
const SEQ: u32 = 108_000_000;
const PCT: u32 = 818_000_000;
const TOTAL_COINS: u64 = 99_986_000_000_000_000;
const PARENT_HASH: Key = [0x5A; 32];
const ZERO_TXID: &str = "0000000000000000000000000000000000000000000000000000000000000000";

const GW: [u8; 20] = [0xA0; 20];
const EGW: [u8; 20] = [0xA1; 20];
const ALICE: [u8; 20] = [0x11; 20];
const BOB: [u8; 20] = [0x12; 20];
const MAKER1: [u8; 20] = [0x13; 20];
const MAKER2: [u8; 20] = [0x14; 20];
const MAKER3: [u8; 20] = [0x15; 20];
const MAKER4: [u8; 20] = [0x16; 20];
const MAX: &str = "9999999999999999e80";
const TF_PASSIVE: u64 = 0x0001_0000;
const TF_PARTIAL: u64 = 0x0002_0000;
const TF_SELL: u64 = 0x0008_0000;
const NO_RIPPLE_HIGH: u64 = 0x0020_0000;

fn small(i: u8) -> [u8; 20] {
    [0x20 + i; 20]
}

fn addr(id: &[u8; 20]) -> String {
    xrpl_core::AccountId::from_bytes(*id).to_address()
}

fn encode(jv: &Value) -> Vec<u8> {
    let mut jv = jv.clone();
    canon_for_encode(&mut jv);
    xrpl_core::codec::encode::encode_transaction_json(&jv, false).unwrap_or_else(|e| panic!("encode {jv}: {e:?}"))
}

fn decode(bytes: &[u8]) -> Value {
    xrpl_core::codec::decode::decode_transaction_binary(bytes).unwrap_or(Value::Null)
}

fn usd(v: &str) -> Value {
    json!({"currency": "USD", "issuer": addr(&GW), "value": v})
}

fn eur(v: &str) -> Value {
    json!({"currency": "EUR", "issuer": addr(&EGW), "value": v})
}

struct Provider<'a> {
    pre: &'a Pre,
    misses: RefCell<BTreeSet<Key>>,
}

impl SleProvider for Provider<'_> {
    fn read(&self, key: &Key) -> Option<&[u8]> {
        let hit = self.pre.get(key).map(|v| v.as_slice());
        if hit.is_none() {
            self.misses.borrow_mut().insert(*key);
        }
        hit
    }
    fn succ(&self, key: &Key, last: Option<&Key>) -> Option<Key> {
        use std::ops::Bound::{Excluded, Unbounded};
        let (k, _) = self.pre.range((Excluded(*key), Unbounded)).next()?;
        last.is_none_or(|l| k < l).then_some(*k)
    }
}

/// The transaction's bytes and id (unsigned: empty SigningPubKey).
fn tx_bytes(tx: &Value) -> (Vec<u8>, String) {
    let bytes = encode(tx);
    let id = hex::encode_upper(sha512_half_prefixed(&HASH_PREFIX_TRANSACTION_ID, &bytes).0);
    (bytes, id)
}

fn amendments_of(pre: &Pre) -> Vec<Key> {
    let jv = decode(pre.get(&keylet::amendments_key().0).expect("Amendments"));
    jv["Amendments"].as_array().unwrap().iter().filter_map(Value::as_str).map(|s| <[u8; 32]>::try_from(hex::decode(s).unwrap().as_slice()).unwrap()).collect()
}

fn lib_apply(pre: &Pre, tx: &Value) -> (String, MutMap, String) {
    let (ter, muts, log, misses) = lib_apply_misses(pre, tx);
    let log = if misses.is_empty() { log } else { format!("{log} [libxrpl read, absent: {}]", misses.iter().map(hex::encode_upper).collect::<Vec<_>>().join(" ")) };
    (ter, muts, log)
}

fn lib_apply_misses(pre: &Pre, tx: &Value) -> (String, MutMap, String, Vec<Key>) {
    let (bytes, _) = tx_bytes(tx);
    let info = xrpl_ffi::LedgerInfo {
        seq: SEQ,
        parent_close_time: PCT,
        close_time_resolution: 10,
        total_drops: TOTAL_COINS,
        parent_hash: PARENT_HASH,
        base_fee_drops: 10,
        reserve_drops: 1_000_000,
        increment_drops: 200_000,
    };
    let provider = Provider { pre, misses: RefCell::new(BTreeSet::new()) };
    let out = xrpl_ffi::apply_with_mutations(&bytes, &amendments_of(pre), &info, &provider, TAP_DRY_RUN, 0).expect("the shim returned no result");
    let muts = out
        .mutations
        .iter()
        .map(|m| match m.kind {
            MutationKind::Created => (m.key, (0, m.data.clone())),
            MutationKind::Modified => (m.key, (1, m.data.clone())),
            MutationKind::Deleted => (m.key, (2, Vec::new())),
        })
        .collect();
    (out.ter_name, muts, out.last_fatal, provider.misses.into_inner().into_iter().collect())
}

fn our_apply(pre: &Pre, tx: &Value) -> (String, MutMap) {
    let header = LedgerHeader {
        sequence: SEQ - 1,
        total_coins: TOTAL_COINS,
        parent_hash: Hash256(PARENT_HASH),
        transaction_hash: Hash256([0; 32]),
        account_hash: Hash256([0; 32]),
        parent_close_time: PCT,
        close_time: PCT,
        close_time_resolution: 10,
        close_flags: 0,
    };
    let mut state = LedgerState::new_unverified(header);
    for (k, bytes) in pre {
        let mut jv = decode(bytes);
        hexify_addresses(&mut jv);
        state.state_map.insert(Hash256(*k), serde_json::to_vec(&jv).unwrap()).unwrap();
    }
    let (_, id) = tx_bytes(tx);
    let mut txj = tx.clone();
    txj["hash"] = Value::String(id.clone());
    let txf = build_txfields(&txj).expect("build_txfields");
    let (ter, mut mods) = native_apply_one(&state, &txf);
    xrpl_ledger::ledger::threading::stamp_threading(&mut mods, &|k| state.state_map.lookup(k).map(|b| b.to_vec()), &id, SEQ);
    let enc = |b: &[u8]| serde_json::from_slice::<Value>(b).map(|jv| encode(&jv)).unwrap_or_default();
    let muts = mods
        .iter()
        .map(|(k, e)| match e {
            SandboxEntry::Created(b) => (k.0, (0, enc(b))),
            SandboxEntry::Modified(b) => (k.0, (1, enc(b))),
            SandboxEntry::Deleted => (k.0, (2, Vec::new())),
        })
        .collect();
    (ter, muts)
}

/// A crafted ledger, written as libxrpl would read it.
struct World {
    pre: Pre,
    seqs: BTreeMap<[u8; 20], u32>,
}

impl World {
    fn new(fix350: bool) -> World {
        let mut pre = Pre::new();
        // mainnet's enabled amendments, from a pinned mainnet bundle's pre-state.
        let vector: Value = serde_json::from_str(include_str!("vectors/payment_with_credentials_into_a_deposit_auth_destination_107093959.json")).unwrap();
        let key = keylet::amendments_key().0;
        let mut am = decode(&hex::decode(vector["pre"][hex::encode_upper(key)].as_str().unwrap()).unwrap());
        if fix350 {
            let id = hex::encode_upper(sha512_half(b"fixCleanup3_5_0").0);
            am["Amendments"].as_array_mut().unwrap().push(Value::String(id));
        }
        pre.insert(key, encode(&am));
        pre.insert(
            keylet::fee_settings_key().0,
            encode(&json!({"LedgerEntryType": "FeeSettings", "Flags": 0, "BaseFeeDrops": "10", "ReserveBaseDrops": "1000000", "ReserveIncrementDrops": "200000"})),
        );
        World { pre, seqs: BTreeMap::new() }
    }

    fn account(&mut self, id: &[u8; 20], transfer_rate: Option<u32>) {
        let mut a = json!({
            "LedgerEntryType": "AccountRoot", "Account": addr(id), "Balance": "10000000000", "Flags": 0,
            "OwnerCount": 0, "Sequence": 1, "PreviousTxnID": ZERO_TXID, "PreviousTxnLgrSeq": 1,
        });
        if let Some(r) = transfer_rate {
            a["TransferRate"] = json!(r);
        }
        self.pre.insert(keylet::account_root_key(id).0, encode(&a));
        self.seqs.insert(*id, 1);
    }

    /// `holder`'s line to `issuer`, holding `held` under `limit`.
    fn line(&mut self, holder: &[u8; 20], issuer: &[u8; 20], code: &str, held: &str, limit: &str, extra_flags: u64) {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(code.as_bytes());
        let low = holder < issuer;
        let (lo, hi) = if low { (holder, issuer) } else { (issuer, holder) };
        let balance = if low || held == "0" { held.to_string() } else { format!("-{held}") };
        let reserve: u64 = if low { 0x0001_0000 } else { 0x0002_0000 };
        let v = json!({
            "LedgerEntryType": "RippleState", "Flags": reserve | extra_flags,
            "Balance": {"currency": code, "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": balance},
            "LowLimit": {"currency": code, "issuer": addr(lo), "value": if low { limit } else { "0" }},
            "HighLimit": {"currency": code, "issuer": addr(hi), "value": if low { "0" } else { limit }},
            "LowNode": "0", "HighNode": "0", "PreviousTxnID": ZERO_TXID, "PreviousTxnLgrSeq": 1,
        });
        self.pre.insert(keylet::ripple_state_key(holder, issuer, &c).0, encode(&v));
        // The holder's reserve for the line.
        let k = keylet::account_root_key(holder).0;
        let mut a = decode(&self.pre[&k]);
        a["OwnerCount"] = json!(a["OwnerCount"].as_u64().unwrap() + 1);
        self.pre.insert(k, encode(&a));
    }

    fn tx(&mut self, account: &[u8; 20], fields: Value) -> Value {
        let seq = self.seqs[account];
        let mut tx = fields;
        tx["Account"] = json!(addr(account));
        tx["Fee"] = json!("10");
        tx["Sequence"] = json!(seq);
        tx["SigningPubKey"] = json!("");
        tx
    }

    /// A resting offer, placed by libxrpl.
    fn offer(&mut self, owner: &[u8; 20], pays: Value, gets: Value) {
        let tx = self.tx(owner, json!({"TransactionType": "OfferCreate", "TakerPays": pays, "TakerGets": gets, "Flags": 0}));
        self.commit(owner, tx);
    }

    /// Rewrite one object of the pre-state (a crafted change no transaction
    /// makes in one step: a line drained or frozen after its offer was placed).
    fn edit(&mut self, key: Key, f: impl FnOnce(&mut Value)) {
        let mut v = decode(&self.pre[&key]);
        f(&mut v);
        self.pre.insert(key, encode(&v));
    }

    /// Any transaction `account` submits, applied by libxrpl and committed.
    fn commit(&mut self, account: &[u8; 20], tx: Value) {
        let owner = account;
        let (ter, muts, log) = lib_apply(&self.pre, &tx);
        if ter != "tesSUCCESS" {
            let lines: Vec<String> = self.pre.iter().map(|(k, b)| format!("{} {}", hex::encode_upper(k), decode(b))).collect();
            panic!("applying a transaction of {} ({}): {ter} {log}\npre-state:\n{}", addr(owner), tx, lines.join("\n"));
        }
        for (k, (kind, b)) in muts {
            if kind == 2 {
                self.pre.remove(&k);
            } else {
                self.pre.insert(k, b);
            }
        }
        *self.seqs.get_mut(owner).unwrap() += 1;
    }
}

fn strip_threading(b: &[u8]) -> Value {
    let mut v = decode(b);
    if let Some(o) = v.as_object_mut() {
        o.remove("PreviousTxnID");
        o.remove("PreviousTxnLgrSeq");
    }
    v
}

/// AGREE / NOOP (naming the objects one side wrote back unchanged), or what differs.
fn compare(pre: &Pre, lib: &MutMap, ours: &MutMap) -> Result<String, Vec<String>> {
    let unchanged = |k: &Key, kind: u8, b: &[u8]| kind == 1 && pre.get(k).is_some_and(|p| strip_threading(p) == strip_threading(b));
    let mut diffs = Vec::new();
    let mut noop = Vec::new();
    let keys: BTreeSet<&Key> = lib.keys().chain(ours.keys()).collect();
    for k in keys {
        let kh = hex::encode_upper(k);
        match (ours.get(k), lib.get(k)) {
            (Some((ok, ob)), Some((lk, lb))) => {
                if ok != lk {
                    diffs.push(format!("{kh}: ours kind {ok} / libxrpl kind {lk}"));
                } else if ob != lb {
                    diffs.push(format!("{kh}: ours {} / libxrpl {}", decode(ob), decode(lb)));
                }
            }
            (Some((ok, ob)), None) if unchanged(k, *ok, ob) => noop.push(format!("ours:{}:{}", &kh[..12], decode(ob)["LedgerEntryType"].as_str().unwrap_or("?"))),
            (None, Some((lk, lb))) if unchanged(k, *lk, lb) => noop.push(format!("libxrpl:{}:{}", &kh[..12], decode(lb)["LedgerEntryType"].as_str().unwrap_or("?"))),
            (Some((ok, ob)), None) => diffs.push(format!("{kh}: only ours (kind {ok}) {}", decode(ob))),
            (None, Some((lk, lb))) => diffs.push(format!("{kh}: only libxrpl (kind {lk}) {}", decode(lb))),
            (None, None) => {}
        }
    }
    if diffs.is_empty() {
        Ok(if noop.is_empty() { "AGREE".to_string() } else { format!("NOOP[{}]", noop.join(" ")) })
    } else {
        Err(diffs)
    }
}

// ---- the scenarios ------------------------------------------------------

type Scenario = fn(bool) -> (World, Value);

fn payment(w: &mut World, amount: Value, send_max: Value, paths: Value, flags: u64) -> Value {
    w.tx(&ALICE, json!({"TransactionType": "Payment", "Destination": addr(&BOB), "Amount": amount, "SendMax": send_max, "Paths": paths, "Flags": flags}))
}

fn eur_path() -> Value {
    json!([[{"currency": "EUR", "issuer": addr(&EGW)}]])
}

/// P1 / G2: rippled FlowMPT_test testStepInputSumOverflow (IOU): the BookStep's input sum past the range.
fn step_input_sum(fix: bool) -> (World, Value) {
    let mut w = World::new(fix);
    for id in [GW, EGW, MAKER1, MAKER2, ALICE, BOB] {
        w.account(&id, None);
    }
    for i in 0..8 {
        w.account(&small(i), None);
    }
    for m in [MAKER1, MAKER2] {
        w.line(&m, &GW, "USD", "0", MAX, 0);
        w.line(&m, &EGW, "EUR", "100", "1000", 0);
    }
    w.line(&ALICE, &GW, "USD", MAX, MAX, 0);
    w.line(&BOB, &EGW, "EUR", "0", "1000", 0);
    for i in 0..8 {
        w.line(&small(i), &GW, "USD", "0", MAX, 0);
        w.line(&small(i), &EGW, "EUR", "5", "1000", 0);
    }
    w.offer(&MAKER1, usd("6e95"), eur("100"));
    w.offer(&MAKER2, usd("6e95"), eur("100"));
    for i in 0..8 {
        w.offer(&small(i), usd("3e94"), eur("5"));
    }
    let tx = payment(&mut w, eur("1000"), usd(MAX), eur_path(), TF_PARTIAL);
    (w, tx)
}

/// G2: an offer owner's trust line past the range when the offer is consumed.
fn owner_balance(fix: bool) -> (World, Value) {
    let mut w = World::new(fix);
    for id in [GW, EGW, MAKER1, ALICE, BOB] {
        w.account(&id, None);
    }
    w.line(&MAKER1, &GW, "USD", "9e95", MAX, 0);
    w.line(&MAKER1, &EGW, "EUR", "10", "1000", 0);
    w.line(&ALICE, &GW, "USD", "9e95", MAX, 0);
    w.line(&BOB, &EGW, "EUR", "0", "1000", 0);
    w.offer(&MAKER1, usd("9e95"), eur("10"));
    let tx = payment(&mut w, eur("10"), usd("9e95"), eur_path(), 0);
    (w, tx)
}

/// P3 / G2: the tip offer's gross-up by the in issuer's 50% fee is past the range.
fn gross_up_offer(fix: bool) -> (World, Value) {
    let mut w = World::new(fix);
    w.account(&GW, Some(1_500_000_000));
    for id in [EGW, MAKER1, MAKER2, ALICE, BOB] {
        w.account(&id, None);
    }
    w.line(&MAKER1, &GW, "USD", "0", MAX, 0);
    w.line(&MAKER1, &EGW, "EUR", "9e95", MAX, 0);
    w.line(&MAKER2, &GW, "USD", "0", "1000", 0);
    w.line(&MAKER2, &EGW, "EUR", "5", "1000", 0);
    w.line(&ALICE, &GW, "USD", "100", "1000", 0);
    w.line(&BOB, &EGW, "EUR", "0", "1000", 0);
    w.offer(&MAKER1, usd("9e95"), eur("9e95"));
    w.offer(&MAKER2, usd("10"), eur("5"));
    let tx = payment(&mut w, eur("5"), usd("100"), eur_path(), 0);
    (w, tx)
}

/// P2 / G2: two strands ranked; one book's tip quality composed with the fee is past the range.
fn tip_quality(fix: bool) -> (World, Value) {
    let mut w = World::new(fix);
    w.account(&GW, Some(1_500_000_000));
    for id in [EGW, MAKER1, MAKER3, MAKER4, ALICE, BOB] {
        w.account(&id, None);
    }
    w.line(&MAKER1, &GW, "USD", "0", MAX, 0);
    w.line(&MAKER1, &EGW, "EUR", "10", "1000", 0);
    w.line(&MAKER3, &GW, "USD", "0", "1000", 0);
    w.line(&MAKER4, &EGW, "EUR", "10", "1000", 0);
    w.line(&ALICE, &GW, "USD", "100", "1000", 0);
    w.line(&BOB, &EGW, "EUR", "0", "1000", 0);
    w.offer(&MAKER1, usd("9e95"), eur("1"));
    w.offer(&MAKER3, usd("10"), json!("10000000"));
    w.offer(&MAKER4, json!("10000000"), eur("10"));
    let paths = json!([[{"currency": "EUR", "issuer": addr(&EGW)}], [{"currency": "XRP"}, {"currency": "EUR", "issuer": addr(&EGW)}]]);
    let tx = payment(&mut w, eur("1"), usd("100"), paths, 0);
    (w, tx)
}

/// The crossings' world: USD's issuer charges `rate`; alice holds 100 USD (her line's flags `alice_flags`) and
/// has an EUR line; bob offers 10 XRP for 10 USD and 10 EUR for 10 USD.
fn crossing_world(fix: bool, rate: Option<u32>, alice_flags: u64) -> World {
    let mut w = World::new(fix);
    w.account(&GW, rate);
    for id in [EGW, ALICE, BOB] {
        w.account(&id, None);
    }
    w.line(&ALICE, &GW, "USD", "100", MAX, alice_flags);
    w.line(&ALICE, &EGW, "EUR", "0", "1000", 0);
    w.line(&BOB, &GW, "USD", "0", "1000", 0);
    w.line(&BOB, &EGW, "EUR", "10", "1000", 0);
    w.offer(&BOB, usd("10"), json!("10000000"));
    w.offer(&BOB, usd("10"), eur("10"));
    w
}

fn offer_create(w: &mut World, pays: Value, gets: Value, flags: u64) -> Value {
    w.tx(&ALICE, json!({"TransactionType": "OfferCreate", "TakerPays": pays, "TakerGets": gets, "Flags": flags}))
}

/// G1 / P4: alice sells up to 9.999e95 USD for 1000 drops; the gross-up by the 0.2% fee is past the range.
fn gross_up_cross(fix: bool) -> (World, Value) {
    let mut w = crossing_world(fix, Some(1_002_000_000), 0);
    let tx = offer_create(&mut w, json!("1000"), usd(MAX), 0);
    (w, tx)
}

/// G1 / P4 with the strand refused (issuer-side NoRipple on alice's USD line).
fn gross_up_cross_refused(fix: bool) -> (World, Value) {
    let mut w = crossing_world(fix, Some(1_002_000_000), NO_RIPPLE_HIGH);
    let tx = offer_create(&mut w, json!("1000"), usd(MAX), 0);
    (w, tx)
}

/// G1 / P4, the own price at one drop: the fee-adjusted threshold overflows too.
fn gross_up_cross_one_drop(fix: bool) -> (World, Value) {
    let mut w = crossing_world(fix, Some(1_002_000_000), 0);
    let tx = offer_create(&mut w, json!("1"), usd(MAX), 0);
    (w, tx)
}

/// P5: passive, 9e95 USD for 1e-11 EUR (own price not representable, no fee).
fn passive_zero(fix: bool) -> (World, Value) {
    let mut w = crossing_world(fix, None, 0);
    let tx = offer_create(&mut w, eur("1e-11"), usd("9e95"), TF_PASSIVE);
    (w, tx)
}

/// The same, not passive: the zero threshold admits nothing (was answered Malformed by the engine's crossing).
fn nonpassive_zero(fix: bool) -> (World, Value) {
    let mut w = crossing_world(fix, None, 0);
    let tx = offer_create(&mut w, eur("1e-11"), usd("9e95"), 0);
    (w, tx)
}

/// P5 + tfSell: the crossing goes ahead (before fixCleanup3_5_0) and afterCross divides by the own rate, zero.
fn passive_zero_sell(fix: bool) -> (World, Value) {
    let mut w = crossing_world(fix, None, 0);
    let tx = offer_create(&mut w, eur("1e-11"), usd("9e95"), TF_PASSIVE | TF_SELL);
    (w, tx)
}

/// G4: USD's issuer has TickSize 5 and alice's price (9e95 USD for 1e-11 EUR) is not representable: a sell is
/// "rounded to zero" (fee only), a buy divides by the zero rate (tefEXCEPTION).
fn tick_size_world(fix: bool) -> World {
    let mut w = crossing_world(fix, None, 0);
    let k = keylet::account_root_key(&GW).0;
    let mut a = decode(&w.pre[&k]);
    a["TickSize"] = json!(5);
    w.pre.insert(k, encode(&a));
    w
}

fn tick_size_sell(fix: bool) -> (World, Value) {
    let mut w = tick_size_world(fix);
    let tx = offer_create(&mut w, eur("1e-11"), usd("9e95"), TF_SELL);
    (w, tx)
}

fn tick_size_buy(fix: bool) -> (World, Value) {
    let mut w = tick_size_world(fix);
    let tx = offer_create(&mut w, eur("1e-11"), usd("9e95"), 0);
    (w, tx)
}

#[test]
fn overflow_scenarios_against_libxrpl() {
    // The live validator's engine.
    std::env::set_var("XRPL_FLOW_ENGINE", "port");
    let version = xrpl_ffi::libxrpl_version();
    println!("DIFF libxrpl {version}");
    if let Ok(want) = std::env::var("OVERFLOW_DIFF_LIBXRPL") {
        assert!(version.contains(&want), "linked against libxrpl {version}, expected {want}");
    }
    let fix = std::env::var("OVERFLOW_DIFF_FIX350").is_ok_and(|v| v == "1");
    let scenarios: &[(&str, Scenario)] = &[
        ("step_input_sum", step_input_sum),
        ("owner_balance", owner_balance),
        ("gross_up_offer", gross_up_offer),
        ("tip_quality", tip_quality),
        ("gross_up_cross", gross_up_cross),
        ("gross_up_cross_refused", gross_up_cross_refused),
        ("gross_up_cross_one_drop", gross_up_cross_one_drop),
        ("passive_zero", passive_zero),
        ("nonpassive_zero", nonpassive_zero),
        ("passive_zero_sell", passive_zero_sell),
        ("tick_size_sell", tick_size_sell),
        ("tick_size_buy", tick_size_buy),
    ];
    let mut failed = Vec::new();
    for (name, build) in scenarios {
        let (w, tx) = build(fix);
        let (lib_ter, lib, log) = lib_apply(&w.pre, &tx);
        let (our_ter, ours) = our_apply(&w.pre, &tx);
        let verdict = if lib_ter != our_ter { Err(vec![format!("result: ours {our_ter} / libxrpl {lib_ter}")]) } else { compare(&w.pre, &lib, &ours) };
        match verdict {
            Ok(class) => println!("DIFF {class} {name} fix350={fix} {lib_ter}"),
            Err(lines) => {
                println!("DIFF DIFFER {name} fix350={fix} ours {our_ter} / libxrpl {lib_ter}");
                for l in &lines {
                    println!("    {l}");
                }
                if !log.is_empty() {
                    println!("    libxrpl log: {}", log.chars().take(600).collect::<String>());
                }
                failed.push(*name);
            }
        }
    }
    assert!(failed.is_empty(), "differ: {failed:?}");
}

// ---- p350/payengine: P6, P7 and the mainnet-today fixes beside them ---------
//
// The same method for rippled 3.5.0's fixCleanup3_5_0 arms P6 (7307ec804: a
// multi-strand flow ranks its strands again when the ranked tip is unusable)
// and P7 (4f1af6369, 0641a6607: a failed crossing keeps offers that look
// unfunded only because of its earlier passes), and the three ungated fixes
// found beside them (finishFlow's removable offers on success, a deep-frozen
// owner found unfunded; OfferCreate's tecUNFUNDED_OFFER is a unit test only:
// its trigger needs the Sponsor fields). Run as `--test overflow_differential
// payengine`; the same OVERFLOW_DIFF_FIX350 / OVERFLOW_DIFF_LIBXRPL switches.

const MAKER5: [u8; 20] = [0x17; 20];
const LSF_REQUIRE_AUTH: u64 = 0x0004_0000;
const LSF_DEFAULT_RIPPLE: u64 = 0x0080_0000;
const LSF_HIGH_AUTH: u64 = 0x0008_0000;
const LSF_LOW_FREEZE: u64 = 0x0040_0000;
const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;
const TF_IOC: u64 = 0x0002_0000;
const TF_FOK: u64 = 0x0004_0000;

fn cur20(code: &str) -> [u8; 20] {
    let mut c = [0u8; 20];
    c[12..15].copy_from_slice(code.as_bytes());
    c
}

fn line_key(holder: &[u8; 20], issuer: &[u8; 20], code: &str) -> Key {
    keylet::ripple_state_key(holder, issuer, &cur20(code)).0
}

/// Set a holder's balance on an existing line (holders sort below issuers).
fn set_held(w: &mut World, holder: &[u8; 20], issuer: &[u8; 20], code: &str, held: &str) {
    w.edit(line_key(holder, issuer, code), |v| v["Balance"]["value"] = json!(held));
}

fn or_flags(w: &mut World, key: Key, flags: u64) {
    w.edit(key, |v| {
        let f = v["Flags"].as_u64().unwrap_or(0);
        v["Flags"] = json!(f | flags);
    });
}

fn bridged_paths() -> Value {
    json!([[{"currency": "EUR", "issuer": addr(&EGW)}], [{"currency": "XRP"}, {"currency": "EUR", "issuer": addr(&EGW)}]])
}

/// P6: USD→EUR's tip (maker1, 10 for 10) is unusable — maker1 holds no EUR, or
/// (`require_auth`) may not receive USD; maker2 asks 20 for 10 behind it; the
/// XRP bridge asks 1.5 (maker3, maker4). Before fixCleanup3_5_0 the direct
/// strand, ranked by the raw tip, fills at 2; under it the pass is retried and
/// the bridge fills.
fn stale_tip_world(fix: bool, require_auth: bool, amm: bool) -> World {
    let mut w = World::new(fix);
    let issuer_flags = if amm { Some(LSF_DEFAULT_RIPPLE) } else { None };
    for id in [GW, EGW] {
        w.account(&id, None);
        if let Some(f) = issuer_flags {
            or_flags(&mut w, keylet::account_root_key(&id).0, f);
        }
    }
    for id in [ALICE, BOB, MAKER1, MAKER2, MAKER3, MAKER4] {
        w.account(&id, None);
    }
    w.line(&ALICE, &GW, "USD", "100", "1000", 0);
    w.line(&ALICE, &EGW, "EUR", "0", "1000", 0);
    w.line(&BOB, &EGW, "EUR", "0", "1000", 0);
    for m in [MAKER1, MAKER2, MAKER3] {
        w.line(&m, &GW, "USD", "0", "1000", 0);
    }
    for m in [MAKER1, MAKER2, MAKER4] {
        w.line(&m, &EGW, "EUR", "10", "1000", 0);
    }
    if amm {
        // A USD/EUR pool at 1.05 USD per EUR: worse than the ranked tip (1),
        // better than maker2 (2).
        w.account(&MAKER5, None);
        w.line(&MAKER5, &GW, "USD", "1050", "10000", 0);
        w.line(&MAKER5, &EGW, "EUR", "1000", "10000", 0);
        let mut tx = w.tx(&MAKER5, json!({"TransactionType": "AMMCreate", "Amount": usd("1050"), "Amount2": eur("1000"), "TradingFee": 0}));
        tx["Fee"] = json!("200000");
        w.commit(&MAKER5, tx);
    }
    w.offer(&MAKER1, usd("10"), eur("10"));
    w.offer(&MAKER2, usd("20"), eur("10"));
    w.offer(&MAKER3, usd("15"), json!("15000000"));
    w.offer(&MAKER4, json!("15000000"), eur("10"));
    if require_auth {
        or_flags(&mut w, keylet::account_root_key(&GW).0, LSF_REQUIRE_AUTH);
        for h in [ALICE, MAKER2, MAKER3] {
            or_flags(&mut w, line_key(&h, &GW, "USD"), LSF_HIGH_AUTH);
        }
    } else {
        set_held(&mut w, &MAKER1, &EGW, "EUR", "0");
    }
    w
}

fn p6_stale_tip_payment(fix: bool) -> (World, Value) {
    let mut w = stale_tip_world(fix, false, false);
    let tx = payment(&mut w, eur("10"), usd("30"), bridged_paths(), 0);
    (w, tx)
}

fn p6_unauthorized_tip_payment(fix: bool) -> (World, Value) {
    let mut w = stale_tip_world(fix, true, false);
    let tx = payment(&mut w, eur("10"), usd("30"), bridged_paths(), 0);
    (w, tx)
}

/// Control: one strand is never ranked.
fn p6_single_strand(fix: bool) -> (World, Value) {
    let mut w = stale_tip_world(fix, false, false);
    let tx = payment(&mut w, eur("10"), usd("30"), eur_path(), 0);
    (w, tx)
}

fn p6_stale_tip_cross(fix: bool) -> (World, Value) {
    let mut w = stale_tip_world(fix, false, false);
    let tx = offer_create(&mut w, eur("10"), usd("30"), 0);
    (w, tx)
}

/// The stale tip with a pool on the direct book (`tryAMM(rawTipQuality)`).
fn p6_stale_tip_amm(fix: bool) -> (World, Value) {
    let mut w = stale_tip_world(fix, false, true);
    let tx = payment(&mut w, eur("10"), usd("30"), bridged_paths(), TF_PARTIAL);
    (w, tx)
}

/// P7: one EUR/USD book — maker1 10 for 10, maker2 12 for 10, maker1 again 15
/// for 10, maker3 20 for 10; each maker holds 10 EUR. Pass 1 drains maker1;
/// pass 2 finds maker1's second offer unfunded. A tfFillOrKill crossing for 40
/// EUR gets 30 and is killed: before fixCleanup3_5_0 the kill removes maker1's
/// (funded) second offer, under it the offer stays.
fn drained_world(fix: bool, expired_second: bool) -> World {
    let mut w = World::new(fix);
    for id in [GW, EGW, ALICE, BOB, MAKER1, MAKER2, MAKER3] {
        w.account(&id, None);
    }
    w.line(&ALICE, &GW, "USD", "100", "1000", 0);
    w.line(&ALICE, &EGW, "EUR", "0", "1000", 0);
    w.line(&BOB, &EGW, "EUR", "0", "1000", 0);
    for m in [MAKER1, MAKER2, MAKER3] {
        w.line(&m, &GW, "USD", "0", "1000", 0);
        w.line(&m, &EGW, "EUR", "10", "1000", 0);
    }
    w.offer(&MAKER1, usd("10"), eur("10"));
    w.offer(&MAKER2, usd("12"), eur("10"));
    w.offer(&MAKER1, usd("15"), eur("10"));
    w.offer(&MAKER3, usd("20"), eur("10"));
    if expired_second {
        w.edit(keylet::offer_key(&MAKER1, 2).0, |v| v["Expiration"] = json!(PCT - 100));
    }
    w
}

fn p7_fok_cross_drained(fix: bool) -> (World, Value) {
    let mut w = drained_world(fix, false);
    let tx = offer_create(&mut w, eur("40"), usd("100"), TF_FOK);
    (w, tx)
}

fn p7_fok_cross_expired(fix: bool) -> (World, Value) {
    let mut w = drained_world(fix, true);
    let tx = offer_create(&mut w, eur("40"), usd("100"), TF_FOK);
    (w, tx)
}

/// Control: a Payment does not read removableOffers.
fn p7_payment_drained(fix: bool) -> (World, Value) {
    let mut w = drained_world(fix, false);
    let tx = payment(&mut w, eur("40"), usd("100"), eur_path(), 0);
    (w, tx)
}

/// finishFlow (mainnet today): a tfImmediateOrCancel buy whose successful flow
/// removed maker1's unfunded tip and filled maker2's dust, rounding back to
/// the offer's own amounts: killed, and maker1's offer stays.
fn ioc_dust_after_unfunded(fix: bool) -> (World, Value) {
    let mut w = World::new(fix);
    for id in [GW, EGW, ALICE, MAKER1, MAKER2] {
        w.account(&id, None);
    }
    w.line(&ALICE, &GW, "USD", "0", "1000", 0);
    w.line(&ALICE, &EGW, "EUR", "100", "1000", 0);
    w.line(&MAKER1, &GW, "USD", "1", "1000", 0);
    w.line(&MAKER1, &EGW, "EUR", "0", "1000", 0);
    w.line(&MAKER2, &GW, "USD", "10", "1000", 0);
    w.line(&MAKER2, &EGW, "EUR", "0", "1000", 0);
    w.offer(&MAKER1, eur("0.5"), usd("1"));
    w.offer(&MAKER2, eur("1e-20"), usd("1e-20"));
    set_held(&mut w, &MAKER1, &GW, "USD", "0");
    let tx = offer_create(&mut w, usd("1000"), eur("1000"), TF_IOC);
    (w, tx)
}

/// Mainnet today: maker1 froze and deep-froze its own side of the EUR line it
/// sells on; a crossing that finds nothing else removes its offer.
fn deep_frozen_owner(fix: bool) -> (World, Value) {
    let mut w = World::new(fix);
    for id in [GW, EGW, ALICE, MAKER1] {
        w.account(&id, None);
    }
    w.line(&ALICE, &GW, "USD", "100", "1000", 0);
    w.line(&ALICE, &EGW, "EUR", "0", "1000", 0);
    w.line(&MAKER1, &GW, "USD", "0", "1000", 0);
    w.line(&MAKER1, &EGW, "EUR", "10", "1000", 0);
    w.offer(&MAKER1, usd("10"), eur("10"));
    or_flags(&mut w, line_key(&MAKER1, &EGW, "EUR"), LSF_LOW_FREEZE | LSF_LOW_DEEP_FREEZE);
    let tx = offer_create(&mut w, eur("10"), usd("10"), 0);
    (w, tx)
}

#[test]
fn payengine_scenarios_against_libxrpl() {
    std::env::set_var("XRPL_FLOW_ENGINE", "port");
    let version = xrpl_ffi::libxrpl_version();
    println!("DIFF libxrpl {version}");
    if let Ok(want) = std::env::var("OVERFLOW_DIFF_LIBXRPL") {
        assert!(version.contains(&want), "linked against libxrpl {version}, expected {want}");
    }
    let fix = std::env::var("OVERFLOW_DIFF_FIX350").is_ok_and(|v| v == "1");
    let scenarios: &[(&str, Scenario)] = &[
        ("p6_stale_tip_payment", p6_stale_tip_payment),
        ("p6_unauthorized_tip_payment", p6_unauthorized_tip_payment),
        ("p6_single_strand", p6_single_strand),
        ("p6_stale_tip_cross", p6_stale_tip_cross),
        ("p6_stale_tip_amm", p6_stale_tip_amm),
        ("p7_fok_cross_drained", p7_fok_cross_drained),
        ("p7_fok_cross_expired", p7_fok_cross_expired),
        ("p7_payment_drained", p7_payment_drained),
        ("ioc_dust_after_unfunded", ioc_dust_after_unfunded),
        ("deep_frozen_owner", deep_frozen_owner),
        ("q0_amm_cross_1000", q0_amm_cross_1000),
        ("q0_amm_cross_clob_1000", q0_amm_cross_clob_1000),
        ("q0_amm_cross", q0_amm_cross),
        ("q0_amm_cross_clob", q0_amm_cross_clob),
        ("q0_amm_payment", q0_amm_payment),
        ("q0_amm_payment_clob", q0_amm_payment_clob),
    ];
    let mut failed = Vec::new();
    for (name, build) in scenarios {
        let (w, tx) = build(fix);
        let (lib_ter, lib, log) = lib_apply(&w.pre, &tx);
        let (our_ter, ours) = our_apply(&w.pre, &tx);
        let verdict = if lib_ter != our_ter { Err(vec![format!("result: ours {our_ter} / libxrpl {lib_ter}")]) } else { compare(&w.pre, &lib, &ours) };
        // What libxrpl wrote, in short: which offers went and how much each side moved.
        let summary: Vec<String> = lib
            .iter()
            .filter_map(|(k, (kind, b))| {
                let v = if *kind == 2 { decode(&w.pre[k]) } else { decode(b) };
                let t = v["LedgerEntryType"].as_str().unwrap_or("?").to_string();
                (t == "Offer" || t == "RippleState").then(|| format!("{}{}:{}", ["+", "~", "-"][*kind as usize], t, &hex::encode_upper(k)[..8]))
            })
            .collect();
        match verdict {
            Ok(class) => println!("DIFF {class} {name} fix350={fix} {lib_ter} [{}]", summary.join(" ")),
            Err(lines) => {
                println!("DIFF DIFFER {name} fix350={fix} ours {our_ter} / libxrpl {lib_ter} [{}]", summary.join(" "));
                for l in &lines {
                    println!("    {l}");
                }
                if !log.is_empty() {
                    println!("    libxrpl log: {}", log.chars().take(600).collect::<String>());
                }
                failed.push(*name);
            }
        }
    }
    assert!(failed.is_empty(), "differ: {failed:?}");
}

// ---- integrator: Quality(0) AMM pools (mainnet today) ------------------------
//
// An attacker GW issues FOO and BAR and pools them (MAKER5's AMMCreate, 1000 of
// each, applied by libxrpl); the pool's lines are then rewritten to 1e-81 FOO
// and 1e20 BAR. The pool's price, 1e-101 FOO per BAR, is under STAmount's floor:
// getRate answers 0, `Quality{balances}` is Quality(0) (STAmount.cpp:425-446).
// alice crosses with an OfferCreate giving 1 FOO for 1000 BAR (the review's case)
// or 5e19 BAR (the pool's input for that, 1e-81 FOO, is representable), or pays
// bob 5e19 BAR for up to 1 FOO on the default path alone (one strand).
// libxrpl 3.4.1 and 3.5.0 (fix off and on), 2026-12-05: the crossings cross
// nothing. An IOU/IOU crossing has two strands (the XRP bridge), so the pool is
// ranked in multi-path mode, where its first Fibonacci offer, 0.00025 × 1e-81
// FOO, is under the IOU floor: "no valid offer", no tip, the strand is dropped.
// The payment, one strand, single path, takes the pool's Quality(0) maxOffer.
// - q0_amm_cross (no CLOB offer): the pool's maxOffer is at Quality(0);
//   `composedQuality` keeps it Quality(0) across the strand (Quality.cpp:150-168),
//   so the strand's bound is never worse than the crossing's limit and the pool
//   is crossed. Ours composed it away (the step after the pool) and skipped it.
// - q0_amm_cross_clob: maker1's offer sells 1 BAR for 1000 FOO on the same book
//   (placed before the rewrite, when it crosses nothing). The pool's spot,
//   Quality(0), against that CLOB (AMMLiquidity.cpp:150-158): neither
//   `spotPriceQ <= clobQuality` nor `withinRelativeDistance`, so the offer is
//   generated. Ours read the unrepresentable spot's wrapped exponent as worse.

fn q0_world(fix: bool, clob: bool) -> World {
    let mut w = World::new(fix);
    w.account(&GW, None);
    or_flags(&mut w, keylet::account_root_key(&GW).0, LSF_DEFAULT_RIPPLE);
    for id in [ALICE, MAKER1, MAKER5] {
        w.account(&id, None);
    }
    w.line(&ALICE, &GW, "FOO", "1", "1000", 0);
    w.line(&ALICE, &GW, "BAR", "0", "1e30", 0);
    w.line(&MAKER5, &GW, "FOO", "1000", "10000", 0);
    w.line(&MAKER5, &GW, "BAR", "1000", "10000", 0);
    let foo = |v: &str| json!({"currency": "FOO", "issuer": addr(&GW), "value": v});
    let bar = |v: &str| json!({"currency": "BAR", "issuer": addr(&GW), "value": v});
    let mut tx = w.tx(&MAKER5, json!({"TransactionType": "AMMCreate", "Amount": foo("1000"), "Amount2": bar("1000"), "TradingFee": 0}));
    tx["Fee"] = json!("200000");
    w.commit(&MAKER5, tx);
    if clob {
        w.line(&MAKER1, &GW, "FOO", "0", "1e30", 0);
        w.line(&MAKER1, &GW, "BAR", "10", "1000", 0);
        w.offer(&MAKER1, foo("1000"), bar("1"));
    }
    let amm = decode(&w.pre[&keylet::amm_key(&cur20("FOO"), &GW, &cur20("BAR"), &GW).0]);
    let amm_acct = xrpl_node::native_apply::decode_address(amm["Account"].as_str().unwrap()).unwrap();
    for (code, held) in [("FOO", "1e-81"), ("BAR", "1e20")] {
        let v = if amm_acct < GW { held.to_string() } else { format!("-{held}") };
        w.edit(line_key(&amm_acct, &GW, code), |l| l["Balance"]["value"] = json!(v));
    }
    w
}

fn q0_cross(clob: bool, bar: &str, fix: bool) -> (World, Value) {
    let mut w = q0_world(fix, clob);
    let tx = offer_create(&mut w, json!({"currency": "BAR", "issuer": addr(&GW), "value": bar}), json!({"currency": "FOO", "issuer": addr(&GW), "value": "1"}), 0);
    (w, tx)
}

/// The review's case: 1 FOO for 1000 BAR. The pool's input for 1000 BAR is 1e-98 FOO, under the IOU floor.
fn q0_amm_cross_1000(fix: bool) -> (World, Value) {
    q0_cross(false, "1000", fix)
}

fn q0_amm_cross_clob_1000(fix: bool) -> (World, Value) {
    q0_cross(true, "1000", fix)
}

/// 1 FOO for 5e19 BAR: the pool's input, 1e-81 FOO, is representable.
fn q0_amm_cross(fix: bool) -> (World, Value) {
    q0_cross(false, "5e19", fix)
}

fn q0_amm_cross_clob(fix: bool) -> (World, Value) {
    q0_cross(true, "5e19", fix)
}

fn q0_pay(clob: bool, fix: bool) -> (World, Value) {
    let mut w = q0_world(fix, clob);
    w.account(&BOB, None);
    w.line(&BOB, &GW, "BAR", "0", "1e30", 0);
    let tx = w.tx(&ALICE, json!({"TransactionType": "Payment", "Destination": addr(&BOB), "Amount": {"currency": "BAR", "issuer": addr(&GW), "value": "5e19"},
                                 "SendMax": {"currency": "FOO", "issuer": addr(&GW), "value": "1"}, "Flags": TF_PARTIAL}));
    (w, tx)
}

fn q0_amm_payment(fix: bool) -> (World, Value) {
    q0_pay(false, fix)
}

fn q0_amm_payment_clob(fix: bool) -> (World, Value) {
    q0_pay(true, fix)
}

// ---- p350/lpfrozen: fixFrozenLPTokenTransfer (mainnet today) -----------------
//
// An AMM's LPToken is frozen for a holder while either pool asset is
// (`isLPTokenFrozen`, 3.4.1 View.cpp:173-181, unchanged at 3.5.0). rippled reads
// it in `getLineIfUsable` (TokenHelpers.cpp:293-312: every accountHolds /
// accountFunds under ZeroIfFrozen) and in `checkFreeze` (StepChecks.h:50-63: a
// DirectStep into the AMM account). maker5 creates a USD/EUR pool, offers 100
// LPTokens for 100 XRP and writes bob a check for 10; then gw freezes maker5's
// USD line (its side), or egw freezes globally, or maker5 freezes its own side
// (which is not `isFrozen`), or nothing. Each scenario runs with the amendment
// in the Amendments object (mainnet) and removed from it (both legs). Run as
// `--test overflow_differential lpfrozen`; the same OVERFLOW_DIFF_FIX350 /
// OVERFLOW_DIFF_LIBXRPL switches.

const FIX_FROZEN_LPT: &str = "83FD6594FF83C1D105BD2B41D7E242D86ECB4A8220BD9AF4DA35CB0F69E39B2A";
const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;

#[derive(Clone, Copy)]
enum LpFreeze {
    None,
    /// gw freezes maker5's USD line (the issuer's side).
    Issuer,
    /// egw freezes all its EUR (lsfGlobalFreeze).
    Global,
    /// maker5 freezes its own side of its USD line.
    OwnSide,
}

/// The pool's AMM account and LPToken currency.
struct Lp {
    amm: [u8; 20],
    lpt: [u8; 20],
}

impl Lp {
    fn amount(&self, v: &str) -> Value {
        json!({"currency": hex::encode_upper(self.lpt), "issuer": addr(&self.amm), "value": v})
    }
}

fn lp_world(fix350: bool, lp_fix: bool, freeze: LpFreeze) -> (World, Lp) {
    let mut w = World::new(fix350);
    if !lp_fix {
        let key = keylet::amendments_key().0;
        let mut am = decode(&w.pre[&key]);
        let ids = am["Amendments"].as_array_mut().unwrap();
        let before = ids.len();
        ids.retain(|v| !v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(FIX_FROZEN_LPT)));
        assert_eq!(ids.len(), before - 1, "mainnet's Amendments carry fixFrozenLPTokenTransfer");
        w.pre.insert(key, encode(&am));
    }
    for id in [GW, EGW] {
        w.account(&id, None);
        or_flags(&mut w, keylet::account_root_key(&id).0, LSF_DEFAULT_RIPPLE);
    }
    for id in [ALICE, BOB, MAKER5] {
        w.account(&id, None);
    }
    w.line(&MAKER5, &GW, "USD", "2000", "10000", 0);
    w.line(&MAKER5, &EGW, "EUR", "2000", "10000", 0);
    let mut tx = w.tx(&MAKER5, json!({"TransactionType": "AMMCreate", "Amount": usd("1000"), "Amount2": eur("1000"), "TradingFee": 0}));
    tx["Fee"] = json!("200000");
    w.commit(&MAKER5, tx);
    let amm_obj = decode(&w.pre[&keylet::amm_key(&cur20("USD"), &GW, &cur20("EUR"), &EGW).0]);
    let lp = Lp {
        amm: xrpl_node::native_apply::decode_address(amm_obj["Account"].as_str().unwrap()).unwrap(),
        lpt: keylet::amm_lpt_currency(&cur20("USD"), &cur20("EUR")),
    };
    let trust = w.tx(&BOB, json!({"TransactionType": "TrustSet", "LimitAmount": lp.amount("1000000"), "Flags": 0}));
    w.commit(&BOB, trust);
    w.offer(&MAKER5, json!("100000000"), lp.amount("100"));
    let check = w.tx(&MAKER5, json!({"TransactionType": "CheckCreate", "Destination": addr(&BOB), "SendMax": lp.amount("10")}));
    w.commit(&MAKER5, check);
    match freeze {
        LpFreeze::None => {}
        LpFreeze::Issuer => or_flags(&mut w, line_key(&MAKER5, &GW, "USD"), LSF_HIGH_FREEZE),
        LpFreeze::Global => or_flags(&mut w, keylet::account_root_key(&EGW).0, LSF_GLOBAL_FREEZE),
        LpFreeze::OwnSide => or_flags(&mut w, line_key(&MAKER5, &GW, "USD"), LSF_LOW_FREEZE),
    }
    (w, lp)
}

/// alice pays bob 10 LPTokens for up to 10 XRP through maker5's offer (LPTokenTransfer_test testBookStep).
fn lp_offer_payment(fix350: bool, lp_fix: bool, freeze: LpFreeze) -> (World, Value) {
    let (mut w, lp) = lp_world(fix350, lp_fix, freeze);
    let tx = w.tx(&ALICE, json!({"TransactionType": "Payment", "Destination": addr(&BOB), "Amount": lp.amount("10"), "SendMax": "10000000", "Flags": TF_PARTIAL}));
    (w, tx)
}

/// alice offers 10 XRP for 10 LPTokens, crossing maker5's offer (testOfferCrossing).
fn lp_offer_cross(fix350: bool, lp_fix: bool, freeze: LpFreeze) -> (World, Value) {
    let (mut w, lp) = lp_world(fix350, lp_fix, freeze);
    let tx = w.tx(&ALICE, json!({"TransactionType": "OfferCreate", "TakerPays": lp.amount("10"), "TakerGets": "10000000", "Flags": 0}));
    (w, tx)
}

/// maker5 pays bob 10 LPTokens (testDirectStep).
fn lp_direct_payment(fix350: bool, lp_fix: bool, freeze: LpFreeze) -> (World, Value) {
    let (mut w, lp) = lp_world(fix350, lp_fix, freeze);
    let tx = w.tx(&MAKER5, json!({"TransactionType": "Payment", "Destination": addr(&BOB), "Amount": lp.amount("10"), "Flags": 0}));
    (w, tx)
}

/// maker5 offers 10 more LPTokens for 10 XRP (testOfferCreation).
fn lp_sell_offer(fix350: bool, lp_fix: bool, freeze: LpFreeze) -> (World, Value) {
    let (mut w, lp) = lp_world(fix350, lp_fix, freeze);
    let tx = w.tx(&MAKER5, json!({"TransactionType": "OfferCreate", "TakerPays": "10000000", "TakerGets": lp.amount("10"), "Flags": TF_PASSIVE}));
    (w, tx)
}

/// bob cashes maker5's check for 10 LPTokens (testCheck).
fn lp_check_cash(fix350: bool, lp_fix: bool, freeze: LpFreeze) -> (World, Value) {
    let (mut w, lp) = lp_world(fix350, lp_fix, freeze);
    // maker5's sequences: 1 AMMCreate, 2 the offer, 3 the check.
    let id = keylet::check_key(&MAKER5, 3);
    assert!(w.pre.contains_key(&id.0), "maker5's check (sequence 3)");
    let tx = w.tx(&BOB, json!({"TransactionType": "CheckCash", "CheckID": hex::encode_upper(id.0), "Amount": lp.amount("10")}));
    (w, tx)
}

#[test]
fn lpfrozen_scenarios_against_libxrpl() {
    std::env::set_var("XRPL_FLOW_ENGINE", "port");
    let version = xrpl_ffi::libxrpl_version();
    println!("DIFF libxrpl {version}");
    if let Ok(want) = std::env::var("OVERFLOW_DIFF_LIBXRPL") {
        assert!(version.contains(&want), "linked against libxrpl {version}, expected {want}");
    }
    let fix = std::env::var("OVERFLOW_DIFF_FIX350").is_ok_and(|v| v == "1");
    type LpScenario = fn(bool, bool, LpFreeze) -> (World, Value);
    let scenarios: &[(&str, LpScenario, LpFreeze)] = &[
        ("lp_offer_payment", lp_offer_payment, LpFreeze::Issuer),
        ("lp_offer_payment_global", lp_offer_payment, LpFreeze::Global),
        ("lp_offer_payment_control", lp_offer_payment, LpFreeze::None),
        ("lp_offer_cross", lp_offer_cross, LpFreeze::Issuer),
        ("lp_offer_cross_own_side", lp_offer_cross, LpFreeze::OwnSide),
        ("lp_offer_cross_control", lp_offer_cross, LpFreeze::None),
        ("lp_direct_payment", lp_direct_payment, LpFreeze::Issuer),
        ("lp_direct_payment_control", lp_direct_payment, LpFreeze::None),
        ("lp_sell_offer", lp_sell_offer, LpFreeze::Issuer),
        ("lp_sell_offer_control", lp_sell_offer, LpFreeze::None),
        ("lp_check_cash", lp_check_cash, LpFreeze::Issuer),
        ("lp_check_cash_control", lp_check_cash, LpFreeze::None),
    ];
    let mut failed = Vec::new();
    for lp_fix in [true, false] {
        for (name, build, freeze) in scenarios {
            let (w, tx) = build(fix, lp_fix, *freeze);
            let (lib_ter, lib, log) = lib_apply(&w.pre, &tx);
            let (our_ter, ours) = our_apply(&w.pre, &tx);
            let verdict = if lib_ter != our_ter { Err(vec![format!("result: ours {our_ter} / libxrpl {lib_ter}")]) } else { compare(&w.pre, &lib, &ours) };
            // What libxrpl wrote, in short: offers and lines created, modified, deleted.
            let summary: Vec<String> = lib
                .iter()
                .filter_map(|(k, (kind, b))| {
                    let v = if *kind == 2 { decode(&w.pre[k]) } else { decode(b) };
                    let t = v["LedgerEntryType"].as_str().unwrap_or("?").to_string();
                    (t == "Offer" || t == "RippleState" || t == "Check").then(|| format!("{}{}:{}", ["+", "~", "-"][*kind as usize], t, &hex::encode_upper(k)[..8]))
                })
                .collect();
            match verdict {
                Ok(class) => println!("DIFF {class} {name} fix350={fix} lpfix={lp_fix} {lib_ter} [{}]", summary.join(" ")),
                Err(lines) => {
                    println!("DIFF DIFFER {name} fix350={fix} lpfix={lp_fix} ours {our_ter} / libxrpl {lib_ter} [{}]", summary.join(" "));
                    for l in &lines {
                        println!("    {l}");
                    }
                    if !log.is_empty() {
                        println!("    libxrpl log: {}", log.chars().take(600).collect::<String>());
                    }
                    failed.push(format!("{name}/lpfix={lp_fix}"));
                }
            }
        }
    }
    assert!(failed.is_empty(), "differ: {failed:?}");
}

// ---- p350/review3fix: AccountDelete's 1,000-entry cap, CheckCash's strand checks (both mainnet today) ---------
//
// AccountDelete::preclaim walks the owner directory and counts each deletable entry after its type passed: the
// 1,001st is tefTOO_BIG, and an obligation the walk reaches first is tecHAS_OBLIGATIONS (AccountDelete.cpp:325-348
// at 3.4.1, :326-349 at 3.5.0; kMaxDeletableDirEntries = 1000). The directories are libxrpl's own: tickets by
// TicketCreate (250 at a time, the most an account may hold, so the count is cleared between batches and set to the
// total at the end: only the ticket deleter reads it), checks by CheckCreate, offers by OfferCreate. testTooManyOffers
// is AccountDelete_test.cpp's (tag 3.5.0, :471-571). CheckCash cashes an IOU through flow(), so its strand's checks
// are its result (StepChecks.h at 3.4.1): an issuer without lsfDefaultRipple whose side of both lines carries
// NoRipple is terNO_RIPPLE (checkNoRipple :70-92); a casher that froze its own side of its line is terNO_LINE
// (checkFreeze :36-41), where the issuer's freeze of it is CheckCash::preclaim's tecFROZEN. Run as `--test
// overflow_differential review3`; OVERFLOW_DIFF_LIBXRPL as above (OVERFLOW_DIFF_FIX350 changes nothing here).

fn account_seq(w: &World, id: &[u8; 20]) -> u32 {
    decode(&w.pre[&keylet::account_root_key(id).0])["Sequence"].as_u64().unwrap() as u32
}

/// `n` more tickets for alice, by TicketCreate.
fn tickets(w: &mut World, n: u32) {
    let k = keylet::account_root_key(&ALICE).0;
    let mut total = decode(&w.pre[&k])["TicketCount"].as_u64().unwrap_or(0);
    let mut left = n;
    while left > 0 {
        let count = left.min(250);
        w.edit(k, |v| {
            v.as_object_mut().unwrap().remove("TicketCount");
        });
        let tx = w.tx(&ALICE, json!({"TransactionType": "TicketCreate", "TicketCount": count}));
        w.commit(&ALICE, tx);
        let seq = account_seq(w, &ALICE);
        w.seqs.insert(ALICE, seq);
        left -= count;
        total += u64::from(count);
    }
    w.edit(k, |v| v["TicketCount"] = json!(total));
}

/// alice writes bob a check for 1 XRP: an obligation (no nonObligationDeleter for ltCHECK).
fn check_to_bob(w: &mut World) {
    let tx = w.tx(&ALICE, json!({"TransactionType": "CheckCreate", "Destination": addr(&BOB), "SendMax": "1000000"}));
    w.commit(&ALICE, tx);
}

fn ad_world() -> World {
    let mut w = World::new(false);
    for id in [GW, ALICE, BOB] {
        w.account(&id, None);
    }
    w
}

fn account_delete(w: &mut World, to: &[u8; 20]) -> Value {
    let mut tx = w.tx(&ALICE, json!({"TransactionType": "AccountDelete", "Destination": addr(to)}));
    tx["Fee"] = json!("200000"); // one owner reserve (AccountDelete::calculateBaseFee)
    tx
}

fn ad_tickets(n: u32) -> (World, Value) {
    let mut w = ad_world();
    tickets(&mut w, n);
    let tx = account_delete(&mut w, &BOB);
    (w, tx)
}

/// `before` tickets, the check, `after` tickets.
fn ad_check_among(before: u32, after: u32) -> (World, Value) {
    let mut w = ad_world();
    tickets(&mut w, before);
    check_to_bob(&mut w);
    tickets(&mut w, after);
    let tx = account_delete(&mut w, &BOB);
    (w, tx)
}

/// testTooManyOffers: 1,001 offers, gw's AAA, BAA, ... for 1 XRP each; `cancel_one`: the first cancelled.
fn ad_offers(cancel_one: bool) -> (World, Value) {
    let mut w = ad_world();
    let seq0 = account_seq(&w, &ALICE);
    let mut code = *b"AAA";
    for _ in 0..1001 {
        let c = std::str::from_utf8(&code).unwrap().to_string();
        w.offer(&ALICE, json!({"currency": c, "issuer": addr(&GW), "value": "1"}), json!("1000000"));
        code[0] += 1;
        if code[0] > b'Z' {
            code[0] = b'A';
            code[1] += 1;
        }
        if code[1] > b'Z' {
            code[1] = b'A';
            code[2] += 1;
        }
    }
    if cancel_one {
        let tx = w.tx(&ALICE, json!({"TransactionType": "OfferCancel", "OfferSequence": seq0}));
        w.commit(&ALICE, tx);
    }
    let tx = account_delete(&mut w, &GW);
    (w, tx)
}

/// gw issues USD (`gw_flags` on its root); alice holds 100 on a line flagged `alice_line`, bob none on one
/// flagged `bob_line`; alice writes bob a check for 10 USD, and then `after` flags are set on bob's line.
fn cc_world(gw_flags: u64, alice_line: u64, bob_line: u64, after: u64) -> (World, Value) {
    let mut w = World::new(false);
    for id in [GW, ALICE, BOB] {
        w.account(&id, None);
    }
    or_flags(&mut w, keylet::account_root_key(&GW).0, gw_flags);
    w.line(&ALICE, &GW, "USD", "100", "1000", alice_line);
    w.line(&BOB, &GW, "USD", "0", "1000", bob_line);
    let seq = account_seq(&w, &ALICE);
    let check = w.tx(&ALICE, json!({"TransactionType": "CheckCreate", "Destination": addr(&BOB), "SendMax": usd("10")}));
    w.commit(&ALICE, check);
    or_flags(&mut w, line_key(&BOB, &GW, "USD"), after);
    let id = keylet::check_key(&ALICE, seq);
    assert!(w.pre.contains_key(&id.0), "alice's check");
    let tx = w.tx(&BOB, json!({"TransactionType": "CheckCash", "CheckID": hex::encode_upper(id.0), "Amount": usd("10")}));
    (w, tx)
}

#[test]
fn review3_scenarios_against_libxrpl() {
    std::env::set_var("XRPL_FLOW_ENGINE", "port");
    let version = xrpl_ffi::libxrpl_version();
    println!("DIFF libxrpl {version}");
    if let Ok(want) = std::env::var("OVERFLOW_DIFF_LIBXRPL") {
        assert!(version.contains(&want), "linked against libxrpl {version}, expected {want}");
    }
    type Build = Box<dyn Fn() -> (World, Value)>;
    let scenarios: Vec<(&str, &str, Build)> = vec![
        ("ad_tickets_1000", "tesSUCCESS", Box::new(|| ad_tickets(1000))),
        ("ad_tickets_1001", "tefTOO_BIG", Box::new(|| ad_tickets(1001))),
        ("ad_check_among_the_first_1000", "tecHAS_OBLIGATIONS", Box::new(|| ad_check_among(990, 11))),
        ("ad_check_after_1000_tickets", "tecHAS_OBLIGATIONS", Box::new(|| ad_check_among(1000, 0))),
        ("ad_check_after_1024_tickets", "tefTOO_BIG", Box::new(|| ad_check_among(1024, 0))),
        ("ad_too_many_offers", "tefTOO_BIG", Box::new(|| ad_offers(false))),
        ("ad_too_many_offers_one_cancelled", "tesSUCCESS", Box::new(|| ad_offers(true))),
        ("cc_issuer_no_ripple_both_lines", "terNO_RIPPLE", Box::new(|| cc_world(0, NO_RIPPLE_HIGH, NO_RIPPLE_HIGH, 0))),
        ("cc_issuer_no_ripple_one_line", "tesSUCCESS", Box::new(|| cc_world(0, NO_RIPPLE_HIGH, 0, 0))),
        ("cc_casher_froze_own_side", "terNO_LINE", Box::new(|| cc_world(LSF_DEFAULT_RIPPLE, 0, 0, LSF_LOW_FREEZE))),
        ("cc_issuer_froze_casher", "tecFROZEN", Box::new(|| cc_world(LSF_DEFAULT_RIPPLE, 0, 0, LSF_HIGH_FREEZE))),
        ("cc_control", "tesSUCCESS", Box::new(|| cc_world(LSF_DEFAULT_RIPPLE, 0, 0, 0))),
    ];
    let mut failed = Vec::new();
    for (name, want, build) in &scenarios {
        let (w, tx) = build();
        let (lib_ter, lib, log) = lib_apply(&w.pre, &tx);
        let (our_ter, ours) = our_apply(&w.pre, &tx);
        let mut verdict = if lib_ter != our_ter { Err(vec![format!("result: ours {our_ter} / libxrpl {lib_ter}")]) } else { compare(&w.pre, &lib, &ours) };
        if verdict.is_ok() && lib_ter != *want {
            verdict = Err(vec![format!("the scenario missed its arm: both {lib_ter}, expected {want}")]);
        }
        let deleted = lib.values().filter(|(k, _)| *k == 2).count();
        match verdict {
            Ok(class) => println!("DIFF {class} {name} {lib_ter} ({} objects written, {deleted} deleted)", lib.len()),
            Err(lines) => {
                println!("DIFF DIFFER {name} ours {our_ter} / libxrpl {lib_ter} (expected {want})");
                for l in lines.iter().take(20) {
                    println!("    {l}");
                }
                if lines.len() > 20 {
                    println!("    ... {} more", lines.len() - 20);
                }
                if !log.is_empty() {
                    println!("    libxrpl log: {}", log.chars().take(600).collect::<String>());
                }
                failed.push(*name);
            }
        }
    }
    assert!(failed.is_empty(), "differ: {failed:?}");
}

// ---- p350/ammmax: the quality of fixAMMv1_2's maxOffer fallback (mainnet today) ----------------------------
//
// rippled builds every `maxOffer` at the pool's SPOT quality, `Quality{balances}` (AMMLiquidity.cpp:141-142 at
// 3.4.1, :118-119 at 3.5.0), the one fixAMMv1_2 returns when `changeSpotPriceQuality` fails beside a CLOB tip
// (:207-212 at 3.4.1, :184-189 at 3.5.0) included. Single path, the AMM offer's quality is read only as the book
// step's tip (`tip`, `qualityUpperBound`), and a single-path `qualityUpperBound` only by flow()'s offer-crossing
// check of each strand against the crossing's limit (StrandFlow.h:708-713 at 3.4.1, :776-781 at 3.5.0): a strand
// whose bound is worse than the limit is skipped.
//
// The fallback is reached only where changeSpotPriceQuality's quadratic fails: XRP out (getAMMOfferStartWithTakerGets)
// and a CLOB tip so far below the pool's spot (here 1e-17 of it) that b² and 4c are both 4·O² to sixteen digits,
// and their roundings leave d = b² − 4c below zero (AMMHelpers.h:215-217 at 3.4.1, solveQuadraticEqSmallest).
// gw (DefaultRipple) issues USD, egw EUR. maker5 pools 1000 USD and 1000 XRP (TradingFee 0); the pool is then
// rewritten to 1 USD and `pool_drops`. maker1 offers 1 drop for 1e8 USD (the USD→XRP book's tip, placed by
// libxrpl), maker4 1e-10 EUR for 10 XRP (the XRP→EUR book). There is no USD→EUR liquidity.
// - pool 1000000023 drops: d = 4000000184000002e3 − 4000000184000004e3 < 0, the fallback. alice's crossing,
//   0.4 USD for 2e-9 EUR (limit 5e-9 EUR per USD), has the XRP bridge alone once ranked; its bound is the pool's
//   spot × maker4's price, 1e-8 per USD, past the limit, at the fallback's own amounts' quality it is 1e-10.
// - pool 1000000000 drops: c rounds to O², d = 0, the root is the whole pool and the reduced retry (0.9999 of it)
//   is the anchored offer, at its amounts' quality on both sides: the bridge is skipped (contrast).
// - alice's direct crossing (1 drop for up to 1e8 USD) and a bridged payment (1e-10 EUR to bob, the XRP path
//   alone): the fallback offer is taken, the quality read nowhere that moves the result (controls).
// libxrpl 3.4.1 and 3.5.0 (fixCleanup3_5_0 off and on), 2026-12-05: at e812ae8 ammmax_bridged_cross_fallback
// DIFFERed (libxrpl takes maker4's offer through the pool, ours skipped the strand: the fallback was filed at its
// amounts' quality, 1e-10 EUR per USD as a bound); the other three AGREE (the payment NOOP). With the fallback
// filed at the spot (flow/amm.rs), all four AGREE (the payment NOOP) on each.

const TF_NO_RIPPLE_DIRECT: u64 = 0x0001_0000;

fn ammmax_world(fix: bool, pool_drops: &str) -> World {
    let mut w = World::new(fix);
    for id in [GW, EGW] {
        w.account(&id, None);
        or_flags(&mut w, keylet::account_root_key(&id).0, LSF_DEFAULT_RIPPLE);
    }
    for id in [ALICE, BOB, MAKER1, MAKER4, MAKER5] {
        w.account(&id, None);
    }
    w.line(&ALICE, &GW, "USD", "100", "1000", 0);
    w.line(&ALICE, &EGW, "EUR", "0", "1000", 0);
    w.line(&BOB, &EGW, "EUR", "0", "1000", 0);
    w.line(&MAKER1, &GW, "USD", "0", "1e30", 0);
    w.line(&MAKER4, &EGW, "EUR", "1", "1000", 0);
    w.line(&MAKER5, &GW, "USD", "1000", "10000", 0);
    let mut tx = w.tx(&MAKER5, json!({"TransactionType": "AMMCreate", "Amount": usd("1000"), "Amount2": "1000000000", "TradingFee": 0}));
    tx["Fee"] = json!("200000");
    w.commit(&MAKER5, tx);
    w.offer(&MAKER1, usd("1e8"), json!("1"));
    w.offer(&MAKER4, json!("10000000"), eur("1e-10"));
    let amm = decode(&w.pre[&keylet::amm_key(&cur20("USD"), &GW, &[0; 20], &[0; 20]).0]);
    let amm_acct = xrpl_node::native_apply::decode_address(amm["Account"].as_str().unwrap()).unwrap();
    let held = if amm_acct < GW { "1".to_string() } else { "-1".to_string() };
    w.edit(line_key(&amm_acct, &GW, "USD"), |l| l["Balance"]["value"] = json!(held));
    let drops = pool_drops.to_string();
    w.edit(keylet::account_root_key(&amm_acct).0, |a| a["Balance"] = json!(drops));
    w
}

fn ammmax_bridged_cross(fix: bool, pool_drops: &str) -> (World, Value) {
    let mut w = ammmax_world(fix, pool_drops);
    let tx = offer_create(&mut w, eur("2e-9"), usd("0.4"), 0);
    (w, tx)
}

fn ammmax_direct_cross(fix: bool) -> (World, Value) {
    let mut w = ammmax_world(fix, "1000000023");
    let tx = offer_create(&mut w, json!("1"), usd("1e8"), 0);
    (w, tx)
}

fn ammmax_bridged_payment(fix: bool) -> (World, Value) {
    let mut w = ammmax_world(fix, "1000000023");
    let tx = payment(&mut w, eur("1e-10"), usd("1"), json!([[{"currency": "XRP"}]]), TF_NO_RIPPLE_DIRECT);
    (w, tx)
}

#[test]
fn ammmax_scenarios_against_libxrpl() {
    std::env::set_var("XRPL_FLOW_ENGINE", "port");
    let version = xrpl_ffi::libxrpl_version();
    println!("DIFF libxrpl {version}");
    if let Ok(want) = std::env::var("OVERFLOW_DIFF_LIBXRPL") {
        assert!(version.contains(&want), "linked against libxrpl {version}, expected {want}");
    }
    let fix = std::env::var("OVERFLOW_DIFF_FIX350").is_ok_and(|v| v == "1");
    let maker4_offer = keylet::offer_key(&MAKER4, 1).0;
    type Build = Box<dyn Fn(bool) -> (World, Value)>;
    // (name, build, does libxrpl take maker4's offer?)
    let scenarios: Vec<(&str, Build, bool)> = vec![
        ("ammmax_bridged_cross_fallback", Box::new(|f| ammmax_bridged_cross(f, "1000000023")), true),
        ("ammmax_bridged_cross_whole_pool", Box::new(|f| ammmax_bridged_cross(f, "1000000000")), false),
        ("ammmax_direct_cross_fallback", Box::new(ammmax_direct_cross), false),
        ("ammmax_bridged_payment_fallback", Box::new(ammmax_bridged_payment), true),
    ];
    let mut failed = Vec::new();
    for (name, build, takes_maker4) in &scenarios {
        let (w, tx) = build(fix);
        assert!(w.pre.contains_key(&maker4_offer), "maker4's offer");
        let (lib_ter, lib, log) = lib_apply(&w.pre, &tx);
        let (our_ter, ours) = our_apply(&w.pre, &tx);
        let mut verdict = if lib_ter != our_ter { Err(vec![format!("result: ours {our_ter} / libxrpl {lib_ter}")]) } else { compare(&w.pre, &lib, &ours) };
        let took = lib.get(&maker4_offer).is_some_and(|(k, _)| *k == 2);
        if verdict.is_ok() && took != *takes_maker4 {
            verdict = Err(vec![format!("the scenario missed its arm: libxrpl took maker4's offer: {took}, expected {takes_maker4}")]);
        }
        let summary: Vec<String> = lib
            .iter()
            .filter_map(|(k, (kind, b))| {
                let v = if *kind == 2 { decode(&w.pre[k]) } else { decode(b) };
                let t = v["LedgerEntryType"].as_str().unwrap_or("?").to_string();
                matches!(t.as_str(), "Offer" | "RippleState" | "AccountRoot").then(|| format!("{}{}:{}", ["+", "~", "-"][*kind as usize], t, &hex::encode_upper(k)[..8]))
            })
            .collect();
        match verdict {
            Ok(class) => println!("DIFF {class} {name} fix350={fix} {lib_ter} took_maker4={took} [{}]", summary.join(" ")),
            Err(lines) => {
                println!("DIFF DIFFER {name} fix350={fix} ours {our_ter} / libxrpl {lib_ter} took_maker4={took} [{}]", summary.join(" "));
                for l in &lines {
                    println!("    {l}");
                }
                if !log.is_empty() {
                    println!("    libxrpl log: {}", log.chars().take(600).collect::<String>());
                }
                failed.push(*name);
            }
        }
    }
    assert!(failed.is_empty(), "differ: {failed:?}");
}
