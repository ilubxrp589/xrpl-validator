//! fix350/b: fixCleanup3_5_0's money-path arms (R8 R9 R11 R12 P6 P7 P8 and the TransfersNotFrozen invariant arm)
//! against libxrpl 3.5.0, with the amendment off and on, on mainnet's rules of #109107317
//! (`~/xrpl-ops/port350/ready/B-report.md`).
//!
//! The method of `overflow_differential.rs`: a crafted ledger whose offers, AMMs, MPT issuances, escrows and NFTs
//! are written by libxrpl itself (fixCleanup3_5_0 off, as mainnet builds them today), a few objects then edited by
//! hand (a maker drained, an offer expired, a line frozen); then one transaction, unsigned under tapDRY_RUN, on
//! libxrpl and on our engine (`native_apply_one`, `XRPL_FLOW_ENGINE=port`), with fixCleanup3_5_0 removed from and
//! added to the Amendments object, which both legs read their rules from. Per case and rule state one `B` line:
//! `AGREE`, `NOOP[...]` (one side wrote an object back unchanged; rippled drops such a write from the metadata) or
//! `DIFFER` with what differs; then `B ARM ... moved=yes|no`, whether libxrpl's own result or objects changed with
//! the amendment (the arm was reached).
//!
//! - `fix350b_cases`: hand-made cases per arm.
//! - `fix350b_fuzz`: random multi-strand ledgers: up to eight makers on the books USD→EUR, USD→XRP, XRP→EUR,
//!   USD→GBP, GBP→EUR and XRP→GBP, optional USD/EUR and XRP/EUR pools, optional transfer fees; then makers drained,
//!   offers expired, lines deep-frozen or left unauthorized under RequireAuth; then a Payment with explicit Paths or
//!   an OfferCreate. P6 and P7's ground. `B_FUZZ_N` seeds (default 300) from `B_FUZZ_SEED` (default 1).
//! - `B_BUNDLES_OUT=<dir>`: each case, and each fuzz seed that moved or differs, is also written as a
//!   `libxrpl_341_differential` bundle (`b_<name>.json`) whose `predict` is libxrpl's off/on result.
//!
//! Needs `--features ffi` and a libxrpl 3.5.0 shim; `B_LIBXRPL=3.5.0` checks the version linked. Our leg's
//! invariants run in the process's `XRPL_INVARIANTS` mode (watch by default; `enforce` fails the transaction as
//! rippled does).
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
use xrpl_node::native_apply::{build_txfields, canon_for_encode, decode_address, hexify_addresses, native_apply_one};

type Key = [u8; 32];
type Pre = BTreeMap<Key, Vec<u8>>;
/// key → (0 created / 1 modified / 2 deleted, object bytes)
type MutMap = BTreeMap<Key, (u8, Vec<u8>)>;

const TAP_DRY_RUN: u32 = 0x1000;
const SEQ: u32 = 109_107_318;
const PCT: u32 = 850_000_000;
const TOTAL_COINS: u64 = 99_985_000_000_000_000;
const PARENT_HASH: Key = [0x5B; 32];
const ZERO_TXID: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// Mainnet's Amendments object at #109107317 (98 amendments; read from .39's xrpld, 2026-12-19).
const MAINNET_AMENDMENTS: &str = include_str!("vectors/fix350b_mainnet_amendments_109107317.json");

const GW: [u8; 20] = [0xA0; 20];
const EGW: [u8; 20] = [0xA1; 20];
const GW3: [u8; 20] = [0xA2; 20];
const ALICE: [u8; 20] = [0x11; 20];
const BOB: [u8; 20] = [0x12; 20];
const CAROL: [u8; 20] = [0x13; 20];
const DAN: [u8; 20] = [0x14; 20];
const AMMO: [u8; 20] = [0x30; 20];

const LSF_REQUIRE_AUTH: u64 = 0x0004_0000;
const LSF_DEFAULT_RIPPLE: u64 = 0x0080_0000;
const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;
const LSF_LOW_AUTH: u64 = 0x0004_0000;
const LSF_HIGH_AUTH: u64 = 0x0008_0000;
const LSF_LOW_FREEZE: u64 = 0x0040_0000;
const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;
const LSF_HIGH_DEEP_FREEZE: u64 = 0x0400_0000;
const TF_PASSIVE: u64 = 0x0001_0000;
const TF_IOC: u64 = 0x0002_0000;
const TF_FOK: u64 = 0x0004_0000;
const TF_SELL: u64 = 0x0008_0000;
const TF_NO_DIRECT: u64 = 0x0001_0000;
const TF_PARTIAL: u64 = 0x0002_0000;
const TF_LIMIT_QUALITY: u64 = 0x0004_0000;

fn maker(i: u8) -> [u8; 20] {
    [0x20 + i; 20]
}

fn addr(id: &[u8; 20]) -> String {
    xrpl_core::AccountId::from_bytes(*id).to_address()
}

fn encode(jv: &Value) -> Vec<u8> {
    let mut jv = jv.clone();
    canon_for_encode(&mut jv);
    xrpl_core::codec::encode::encode_transaction_json(&jv).unwrap_or_else(|e| panic!("encode {jv}: {e:?}"))
}

fn decode(bytes: &[u8]) -> Value {
    xrpl_core::codec::decode::decode_transaction_binary(bytes).unwrap_or(Value::Null)
}

fn iou(code: &str, issuer: &[u8; 20], v: &str) -> Value {
    json!({"currency": code, "issuer": addr(issuer), "value": v})
}

fn usd(v: &str) -> Value {
    iou("USD", &GW, v)
}

fn eur(v: &str) -> Value {
    iou("EUR", &EGW, v)
}

fn gbp(v: &str) -> Value {
    iou("GBP", &GW3, v)
}

fn drops(n: u64) -> Value {
    json!(n.to_string())
}

/// A decimal string from hundredths.
fn dec(cents: u64) -> String {
    if cents % 100 == 0 {
        format!("{}", cents / 100)
    } else {
        format!("{}.{:02}", cents / 100, cents % 100)
    }
}

fn cur20(code: &str) -> [u8; 20] {
    let mut c = [0u8; 20];
    c[12..15].copy_from_slice(code.as_bytes());
    c
}

fn line_key(holder: &[u8; 20], issuer: &[u8; 20], code: &str) -> Key {
    keylet::ripple_state_key(holder, issuer, &cur20(code)).0
}

fn amendment_id(name: &str) -> String {
    hex::encode_upper(sha512_half(name.as_bytes()).0)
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

fn tx_bytes(tx: &Value) -> (Vec<u8>, String) {
    let bytes = encode(tx);
    let id = hex::encode_upper(sha512_half_prefixed(&HASH_PREFIX_TRANSACTION_ID, &bytes).0);
    (bytes, id)
}

fn amendments_of(pre: &Pre) -> Vec<Key> {
    let jv = decode(pre.get(&keylet::amendments_key().0).expect("Amendments"));
    jv["Amendments"].as_array().unwrap().iter().filter_map(Value::as_str).map(|s| <[u8; 32]>::try_from(hex::decode(s).unwrap().as_slice()).unwrap()).collect()
}

/// libxrpl's result, its objects, its last fatal log line.
fn lib_apply(pre: &Pre, tx: &Value) -> (String, MutMap, String) {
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
    let misses = provider.misses.into_inner();
    let log = if misses.is_empty() { out.last_fatal } else { format!("{} [libxrpl read, absent: {}]", out.last_fatal, misses.iter().map(hex::encode_upper).collect::<Vec<_>>().join(" ")) };
    (out.ter_name, muts, log)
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

/// The pre-state with fixCleanup3_5_0 off or on and the named amendments removed (both legs read this object).
fn with_rules(pre: &Pre, fix: bool, drop: &[&str]) -> Pre {
    let mut p = pre.clone();
    if !fix && drop.is_empty() {
        return p;
    }
    let key = keylet::amendments_key().0;
    let mut am = decode(&p[&key]);
    let fid = amendment_id("fixCleanup3_5_0");
    let gone: Vec<String> = drop.iter().map(|d| amendment_id(d)).collect();
    let list = am["Amendments"].as_array_mut().unwrap();
    let before = list.len();
    list.retain(|v| !v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(&fid) || gone.iter().any(|g| s.eq_ignore_ascii_case(g))));
    assert_eq!(before - list.len(), drop.len(), "every dropped amendment is in mainnet's object");
    if fix {
        list.push(Value::String(fid));
    }
    p.insert(key, encode(&am));
    p
}

/// A crafted ledger, written as libxrpl writes it. Rules: mainnet's (fixCleanup3_5_0 off).
struct World {
    pre: Pre,
    seqs: BTreeMap<[u8; 20], u32>,
}

impl World {
    fn new() -> World {
        let mut pre = Pre::new();
        let v: Value = serde_json::from_str(MAINNET_AMENDMENTS).unwrap();
        pre.insert(keylet::amendments_key().0, hex::decode(v["node_binary"].as_str().unwrap()).unwrap());
        pre.insert(
            keylet::fee_settings_key().0,
            encode(&json!({"LedgerEntryType": "FeeSettings", "Flags": 0, "BaseFeeDrops": "10", "ReserveBaseDrops": "1000000", "ReserveIncrementDrops": "200000"})),
        );
        World { pre, seqs: BTreeMap::new() }
    }

    fn account(&mut self, id: &[u8; 20], transfer_rate: Option<u32>, flags: u64) {
        let mut a = json!({
            "LedgerEntryType": "AccountRoot", "Account": addr(id), "Balance": "10000000000", "Flags": flags,
            "OwnerCount": 0, "Sequence": 1, "PreviousTxnID": ZERO_TXID, "PreviousTxnLgrSeq": 1,
        });
        if let Some(r) = transfer_rate {
            a["TransferRate"] = json!(r);
        }
        self.pre.insert(keylet::account_root_key(id).0, encode(&a));
        self.seqs.insert(*id, 1);
    }

    /// `holder`'s line to `issuer`, holding `held` under `limit`; `extra_flags` ORed in.
    fn line(&mut self, holder: &[u8; 20], issuer: &[u8; 20], code: &str, held: &str, limit: &str, extra_flags: u64) {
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
        self.pre.insert(line_key(holder, issuer, code), encode(&v));
        let k = keylet::account_root_key(holder).0;
        let mut a = decode(&self.pre[&k]);
        a["OwnerCount"] = json!(a["OwnerCount"].as_u64().unwrap() + 1);
        self.pre.insert(k, encode(&a));
    }

    /// The issuer-side authorization flag on `holder`'s line to `issuer`.
    fn authorize(&mut self, holder: &[u8; 20], issuer: &[u8; 20], code: &str) {
        let f = if issuer < holder { LSF_LOW_AUTH } else { LSF_HIGH_AUTH };
        self.or_flags(line_key(holder, issuer, code), f);
    }

    fn tx(&mut self, account: &[u8; 20], fields: Value) -> Value {
        let seq = self.seqs[account];
        let mut tx = fields;
        tx["Account"] = json!(addr(account));
        if tx.get("Fee").is_none() {
            tx["Fee"] = json!("10");
        }
        tx["Sequence"] = json!(seq);
        tx["SigningPubKey"] = json!("");
        tx
    }

    /// libxrpl applies `tx`; committed on tesSUCCESS only. Returns the result and libxrpl's writes.
    fn try_commit(&mut self, account: &[u8; 20], tx: Value) -> (String, MutMap) {
        let (ter, muts, _) = lib_apply(&self.pre, &tx);
        if ter == "tesSUCCESS" {
            for (k, (kind, b)) in &muts {
                if *kind == 2 {
                    self.pre.remove(k);
                } else {
                    self.pre.insert(*k, b.clone());
                }
            }
            *self.seqs.get_mut(account).unwrap() += 1;
        }
        (ter, muts)
    }

    fn commit(&mut self, account: &[u8; 20], tx: Value) -> MutMap {
        let (ter, muts) = self.try_commit(account, tx.clone());
        assert_eq!(ter, "tesSUCCESS", "setup transaction of {}: {tx}", addr(account));
        muts
    }

    /// A resting offer placed by libxrpl; its sequence.
    fn offer(&mut self, owner: &[u8; 20], pays: Value, gets: Value) -> u32 {
        let seq = self.seqs[owner];
        let tx = self.tx(owner, json!({"TransactionType": "OfferCreate", "TakerPays": pays, "TakerGets": gets, "Flags": 0}));
        self.commit(owner, tx);
        seq
    }

    fn edit(&mut self, key: Key, f: impl FnOnce(&mut Value)) {
        let mut v = decode(&self.pre[&key]);
        f(&mut v);
        self.pre.insert(key, encode(&v));
    }

    fn or_flags(&mut self, key: Key, flags: u64) {
        self.edit(key, |v| {
            let f = v["Flags"].as_u64().unwrap_or(0);
            v["Flags"] = json!(f | flags);
        });
    }

    /// Set a holder's balance on an existing line (the sign follows the holder's side).
    fn set_held(&mut self, holder: &[u8; 20], issuer: &[u8; 20], code: &str, held: &str) {
        let low = holder < issuer;
        let v = if low || held == "0" { held.to_string() } else { format!("-{held}") };
        self.edit(line_key(holder, issuer, code), |l| l["Balance"]["value"] = json!(v));
    }

    fn expire(&mut self, owner: &[u8; 20], seq: u32) {
        self.edit(keylet::offer_key(owner, seq).0, |v| v["Expiration"] = json!(PCT - 100));
    }

    /// The AMM's account and LPToken currency for a pool of two IOUs (or XRP when `code` is "XRP").
    fn amm(&self, c1: &str, i1: &[u8; 20], c2: &str, i2: &[u8; 20]) -> ([u8; 20], [u8; 20]) {
        let cur = |c: &str| if c == "XRP" { [0u8; 20] } else { cur20(c) };
        let iss = |c: &str, i: &[u8; 20]| if c == "XRP" { [0u8; 20] } else { *i };
        let obj = decode(&self.pre[&keylet::amm_key(&cur(c1), &iss(c1, i1), &cur(c2), &iss(c2, i2)).0]);
        let acct = decode_address(obj["Account"].as_str().unwrap()).unwrap();
        (acct, keylet::amm_lpt_currency(&cur(c1), &cur(c2)))
    }

    fn amm_create(&mut self, owner: &[u8; 20], a: Value, b: Value, fee: u32) {
        let mut tx = self.tx(owner, json!({"TransactionType": "AMMCreate", "Amount": a, "Amount2": b, "TradingFee": fee}));
        tx["Fee"] = json!("200000");
        self.commit(owner, tx);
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

/// What libxrpl wrote, in short: offers, lines, MPTokens, AMMs, NFT offers and escrows created (+), modified (~),
/// deleted (-).
fn summary(pre: &Pre, muts: &MutMap) -> String {
    muts.iter()
        .filter_map(|(k, (kind, b))| {
            let v = if *kind == 2 { pre.get(k).map(|p| decode(p)).unwrap_or(Value::Null) } else { decode(b) };
            let t = v["LedgerEntryType"].as_str().unwrap_or("?").to_string();
            ["Offer", "RippleState", "MPToken", "AMM", "NFTokenOffer", "Escrow", "MPTokenIssuance"]
                .contains(&t.as_str())
                .then(|| format!("{}{}:{}", ["+", "~", "-"][*kind as usize], t, &hex::encode_upper(k)[..8]))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Default)]
struct Tally {
    runs: usize,
    agree: usize,
    noop: usize,
    differ: Vec<String>,
    moved: Vec<String>,
    bundles: usize,
}

fn bundle_dir() -> Option<String> {
    std::env::var("B_BUNDLES_OUT").ok().filter(|d| !d.is_empty())
}

#[allow(clippy::too_many_arguments)]
fn write_bundle(dir: &str, arm: &str, name: &str, pre: &Pre, drop: &[&str], tx: &Value, off: &str, on: &str, on_muts: &MutMap, note: &str) {
    let p = with_rules(pre, false, drop);
    let pre_hex: serde_json::Map<String, Value> = p.iter().map(|(k, v)| (hex::encode_upper(k), Value::String(hex::encode_upper(v)))).collect();
    let expect: serde_json::Map<String, Value> =
        on_muts.iter().map(|(k, (kind, b))| (hex::encode_upper(k), Value::String(if *kind == 2 { String::new() } else { hex::encode_upper(b) }))).collect();
    let b = json!({
        "arm": arm, "note": note, "source": "fix350/b crates/xrpl-node/tests/fix350b_differential.rs (libxrpl 3.5.0 built the pre-state)",
        "seq": SEQ, "parent_hash": hex::encode_upper(PARENT_HASH), "parent_close_time": PCT, "close_time_resolution": 10,
        "total_coins": TOTAL_COINS, "pre": pre_hex, "tx": tx, "result": on, "expect": expect,
        "predict": {"off": off, "on": on},
    });
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(format!("{dir}/b_{name}.json"), serde_json::to_string_pretty(&b).unwrap()).unwrap();
}

/// One case, off and on. `drop`: amendments removed from mainnet's object for both rule states.
fn run_case(t: &mut Tally, arm: &str, name: &str, pre: &Pre, tx: &Value, drop: &[&str], always_bundle: bool, note: &str) {
    let mut res: Vec<(String, MutMap)> = Vec::new();
    let mut differs = false;
    for fix in [false, true] {
        let p = with_rules(pre, fix, drop);
        let (lter, lmuts, log) = lib_apply(&p, tx);
        let ours = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| our_apply(&p, tx)));
        let (verdict, oter) = match ours {
            Ok((oter, omuts)) => {
                let v = if lter != oter { Err(vec![format!("result: ours {oter} / libxrpl {lter}")]) } else { compare(&p, &lmuts, &omuts) };
                (v, oter)
            }
            Err(_) => (Err(vec!["our engine panicked".to_string()]), "PANIC".to_string()),
        };
        t.runs += 1;
        let summ = summary(&p, &lmuts);
        match verdict {
            Ok(class) => {
                if class == "AGREE" {
                    t.agree += 1;
                } else {
                    t.noop += 1;
                }
                println!("B {class} {arm} {name} fix350={} lib={lter} ours={oter} [{summ}]", fix as u8);
            }
            Err(lines) => {
                println!("B DIFFER {arm} {name} fix350={} lib={lter} ours={oter} [{summ}]", fix as u8);
                for l in &lines {
                    println!("    {l}");
                }
                if !log.is_empty() {
                    println!("    libxrpl log: {}", log.chars().take(600).collect::<String>());
                }
                differs = true;
                t.differ.push(format!("{arm}/{name}/fix350={}", fix as u8));
            }
        }
        res.push((lter, lmuts));
    }
    let moved = res[0].0 != res[1].0 || res[0].1 != res[1].1;
    println!("B ARM {arm} {name} libxrpl off={} on={} moved={}", res[0].0, res[1].0, if moved { "yes" } else { "no" });
    if moved {
        t.moved.push(format!("{arm}/{name}"));
    }
    if let Some(dir) = bundle_dir() {
        if always_bundle || moved || differs {
            write_bundle(&dir, arm, name, pre, drop, tx, &res[0].0, &res[1].0, &res[1].1, note);
            t.bundles += 1;
        }
    }
}

fn check_version() {
    std::env::set_var("XRPL_FLOW_ENGINE", "port");
    let version = xrpl_ffi::libxrpl_version();
    println!("B libxrpl {version} invariants={}", std::env::var("XRPL_INVARIANTS").unwrap_or_else(|_| "(unset: watch)".into()));
    if let Ok(want) = std::env::var("B_LIBXRPL") {
        assert!(version.contains(&want), "linked against libxrpl {version}, expected {want}");
    }
}

fn report(t: &Tally, what: &str) {
    println!(
        "B SUMMARY {what}: {} runs, {} AGREE, {} NOOP, {} DIFFER; {} cases moved with fixCleanup3_5_0; {} bundles",
        t.runs,
        t.agree,
        t.noop,
        t.differ.len(),
        t.moved.len(),
        t.bundles
    );
    for d in &t.differ {
        println!("B SUMMARY differ {d}");
    }
}

// ---- R12: Quality::ceilOut on an XRP product past STAmount's range ----------------------------------------------
//
// Offer_test.cpp testRmSmallIncreasedQOffersClampNative (3.5.0): carol offers 9.999999999999995 USD for 1e17 drops
// and holds 9.999999999999994 USD; reducing the offer to her funds multiplies them by the offer's rate,
// ~1.00000000000000040e17 drops, out of range. 3.4.1/off: mulRound throws "Native currency amount out of range",
// tecINTERNAL; on (Quality.cpp:94-131): the reduced in is carol's whole in.

fn r12_world(bob_offer: bool, carol_held: &str) -> World {
    let mut w = World::new();
    w.account(&GW, None, 0);
    for id in [ALICE, BOB, CAROL, DAN] {
        w.account(&id, None, 0);
    }
    w.line(&ALICE, &GW, "USD", "0", "1000", 0);
    w.line(&BOB, &GW, "USD", "10", "1000", 0);
    w.line(&CAROL, &GW, "USD", "9.999999999999995", "1000", 0);
    w.line(&DAN, &GW, "USD", "0", "1000", 0);
    if bob_offer {
        w.offer(&BOB, drops(10_000_000), usd("10"));
    }
    w.offer(&CAROL, drops(100_000_000_000_000_000), usd("9.999999999999995"));
    w.set_held(&CAROL, &GW, "USD", carol_held);
    w
}

fn r12_cases(t: &mut Tally) {
    let pay = |w: &mut World| {
        w.tx(&ALICE, json!({"TransactionType": "Payment", "Destination": addr(&DAN), "Amount": usd("20"), "SendMax": "5000000000",
                            "Paths": [[{"currency": "USD", "issuer": addr(&GW)}]], "Flags": TF_PARTIAL}))
    };
    let cross = |w: &mut World| w.tx(&ALICE, json!({"TransactionType": "OfferCreate", "TakerPays": usd("0.0000001"), "TakerGets": "5000000000", "Flags": 0}));
    for (name, bob, held) in [("r12_pay_bob_ahead", true, "9.999999999999994"), ("r12_pay_carol_only", false, "9.999999999999994"), ("r12_pay_control_full_funds", true, "9.999999999999995")] {
        let mut w = r12_world(bob, held);
        let tx = pay(&mut w);
        run_case(t, "R12", name, &w.pre, &tx, &[], true, "Offer_test testRmSmallIncreasedQOffersClampNative, payment");
    }
    for (name, bob, held) in [("r12_cross_carol_only", false, "9.999999999999994"), ("r12_cross_bob_ahead", true, "9.999999999999994"), ("r12_cross_control_full_funds", false, "9.999999999999995")] {
        let mut w = r12_world(bob, held);
        let tx = cross(&mut w);
        run_case(t, "R12", name, &w.pre, &tx, &[], true, "Offer_test testRmSmallIncreasedQOffersClampNative, crossing");
    }
    // The devnet shape: a 50 XRP SendMax (a faucet account's means).
    let mut w = r12_world(true, "9.999999999999994");
    let tx = w.tx(&ALICE, json!({"TransactionType": "Payment", "Destination": addr(&DAN), "Amount": usd("20"), "SendMax": "50000000",
                                 "Paths": [[{"currency": "USD", "issuer": addr(&GW)}]], "Flags": TF_PARTIAL}));
    run_case(t, "R12", "r12_pay_bob_ahead_sendmax50", &w.pre, &tx, &[], true, "as r12_pay_bob_ahead with SendMax 50 XRP");
    // The same reduction through a tfSell crossing and an IOC crossing.
    for (name, flags) in [("r12_cross_sell", TF_SELL), ("r12_cross_ioc", TF_IOC)] {
        let mut w = r12_world(false, "9.999999999999994");
        let tx = w.tx(&ALICE, json!({"TransactionType": "OfferCreate", "TakerPays": usd("0.0000001"), "TakerGets": "5000000000", "Flags": flags}));
        run_case(t, "R12", name, &w.pre, &tx, &[], true, "R12 crossing variants");
    }
}

// ---- R8, R9 (and R11): MPT transfer fees ------------------------------------------------------------------------
//
// R9 Payment.cpp:722-765: a direct MPT payment between holders with a transfer fee: off, `multiply(dst, rate)`
// (Number, to nearest) against SendMax and `divide(SendMax, rate)` for a partial delivery; on, `tryMulRatio` (up)
// and `mulRatio` (down). R8 TokenHelpers.cpp:1363: the debit, `multiply` off, `addTransferFee` (up) on.
// R11 EscrowHelpers.h:548-555 (fixCleanup3_4_0 off only): the MPT escrow fee's divideRound on Number.

const TF_MPT_CAN_ESCROW: u64 = 0x08;
const TF_MPT_CAN_TRANSFER: u64 = 0x20;

/// GW's issuance (TransferFee `fee`, in 1/100,000), alice and bob authorized and funded. Returns the issuance id.
fn mpt_world(fee: u32, alice: &str, bob: &str, flags: u64) -> (World, String) {
    let mut w = World::new();
    for id in [GW, ALICE, BOB, CAROL] {
        w.account(&id, None, 0);
    }
    let seq = w.seqs[&GW];
    let mut f = json!({"TransactionType": "MPTokenIssuanceCreate", "Flags": TF_MPT_CAN_TRANSFER | flags});
    if fee > 0 {
        f["TransferFee"] = json!(fee);
    }
    let tx = w.tx(&GW, f);
    w.commit(&GW, tx);
    let mut id = seq.to_be_bytes().to_vec();
    id.extend_from_slice(&GW);
    let id = hex::encode_upper(id);
    for h in [ALICE, BOB] {
        let tx = w.tx(&h, json!({"TransactionType": "MPTokenAuthorize", "MPTokenIssuanceID": id}));
        w.commit(&h, tx);
    }
    for (h, v) in [(ALICE, alice), (BOB, bob)] {
        if v != "0" {
            let tx = w.tx(&GW, json!({"TransactionType": "Payment", "Destination": addr(&h), "Amount": {"mpt_issuance_id": id, "value": v}}));
            w.commit(&GW, tx);
        }
    }
    (w, id)
}

fn mpt(id: &str, v: &str) -> Value {
    json!({"mpt_issuance_id": id, "value": v})
}

fn mpt_cases(t: &mut Tally) {
    // (name, fee, alice's balance, amount, SendMax, flags, DeliverMin, note)
    let cases: &[(&str, u32, &str, &str, Option<&str>, u64, Option<&str>, &str)] = &[
        ("mpt_one_unit_fee_1pct", 1000, "1", "1", None, 0, None, "cost 1.01: off multiply rounds to 1; on ceil 2 > SendMax(=Amount)"),
        ("mpt_one_unit_sendmax_2", 1000, "2", "1", Some("2"), 0, None, "on debits 2, off 1"),
        ("mpt_tie_half", 50, "2000", "1000", Some("1001"), 0, None, "cost 1000.5: off to nearest even 1000, on 1001"),
        ("mpt_tie_half_sendmax_exact", 50, "2000", "1000", Some("1000"), 0, None, "on: 1001 > SendMax 1000"),
        ("mpt_partial", 500, "1000", "1000", Some("1000"), TF_PARTIAL, None, "on: deliver floor(1000/1.005)=995, debit ceil(999.975)=1000"),
        ("mpt_partial_deliver_min", 500, "1000", "1000", Some("1000"), TF_PARTIAL, Some("996"), "deliver 995 < DeliverMin 996"),
        ("mpt_partial_tiny_50pct", 50000, "1", "10", Some("1"), TF_PARTIAL, None, "on: floor(1/1.5)=0 -> tecPATH_PARTIAL"),
        ("mpt_partial_two_50pct", 50000, "5", "10", Some("2"), TF_PARTIAL, None, "on: floor(2/1.5)=1 debit ceil(1.5)=2"),
        ("mpt_big_16_digit_loss", 1000, "9200000000000000000", "9000000000000000001", Some("9200000000000000000"), 0, None, "Number's 16 digits lose the 1"),
        ("mpt_cost_past_int64", 5000, "9000000000000000000", "9000000000000000000", Some("9223372036854775807"), 0, None, "cost 9.45e18 past int64: off throws, on exceeds SendMax"),
        ("mpt_cost_past_int64_partial", 5000, "9000000000000000000", "9000000000000000000", Some("9000000000000000000"), TF_PARTIAL, None, "partial: on delivers floor(9e18/1.05)"),
        ("mpt_no_fee_control", 0, "1000", "1000", None, 0, None, "no transfer fee"),
        ("mpt_fee_round_sendmax_absent", 333, "100000", "99999", None, 0, None, "no SendMax: cost > Amount, partial not set"),
        ("mpt_fee_round_down_case", 333, "100000", "1001", Some("1005"), 0, None, "1001*1.00333=1004.33: off 1004, on 1005"),
        ("mpt_fee_max", 50000, "100", "3", Some("5"), 0, None, "3*1.5=4.5: off to nearest even 4, on 5"),
    ];
    for (name, fee, alice, amount, send_max, flags, deliver_min, note) in cases {
        let (mut w, id) = mpt_world(*fee, alice, "0", 0);
        let mut f = json!({"TransactionType": "Payment", "Destination": addr(&BOB), "Amount": mpt(&id, amount), "Flags": flags});
        if let Some(s) = send_max {
            f["SendMax"] = mpt(&id, s);
        }
        if let Some(d) = deliver_min {
            f["DeliverMin"] = mpt(&id, d);
        }
        let tx = w.tx(&ALICE, f);
        run_case(t, "R8R9", name, &w.pre, &tx, &[], true, note);
    }
    // Issuer-adjacent payments never pay the fee.
    let (mut w, id) = mpt_world(1000, "10", "0", 0);
    let tx = w.tx(&ALICE, json!({"TransactionType": "Payment", "Destination": addr(&GW), "Amount": mpt(&id, "7")}));
    run_case(t, "R8R9", "mpt_holder_to_issuer_control", &w.pre, &tx, &[], true, "redeem, no fee");
    let tx = w.tx(&GW, json!({"TransactionType": "Payment", "Destination": addr(&BOB), "Amount": mpt(&id, "7")}));
    run_case(t, "R8R9", "mpt_issuer_to_holder_control", &w.pre, &tx, &[], true, "issue, no fee");

    // R11 and the MPT escrow fee: alice escrows MPT to bob, bob finishes (fee charged on the unlock).
    for (name, fee, amount, drop) in [
        ("escrow_mpt_fee_1pct_one", 1000u32, "1", &[][..]),
        ("escrow_mpt_fee_333_999", 333, "999", &[][..]),
        ("escrow_mpt_fee_50pct_3", 50000, "3", &[][..]),
        ("escrow_mpt_fee_1pct_one_no340", 1000, "1", &["fixCleanup3_4_0"][..]),
        ("escrow_mpt_fee_333_999_no340", 333, "999", &["fixCleanup3_4_0"][..]),
        ("escrow_mpt_fee_50pct_3_no340", 50000, "3", &["fixCleanup3_4_0"][..]),
        ("escrow_mpt_fee_big_no340", 1000, "9000000000000000000", &["fixCleanup3_4_0"][..]),
    ] {
        let (w, tx) = escrow_finish_case(fee, amount);
        let note = if drop.is_empty() { "mainnet rules: fixCleanup3_4_0's mulRatio branch, R11 not reached" } else { "fixCleanup3_4_0 REMOVED (not mainnet): R11's divRound arm" };
        run_case(t, "R11", name, &w.pre, &tx, drop, true, note);
    }
}

/// alice escrows `amount` of an MPT with TransferFee `fee` to bob (written by libxrpl, FinishAfter then moved into
/// the past); bob's EscrowFinish.
fn escrow_finish_case(fee: u32, amount: &str) -> (World, Value) {
    let (mut w, id) = mpt_world(fee, "9200000000000000000", "0", TF_MPT_CAN_ESCROW);
    let seq = w.seqs[&ALICE];
    let tx = w.tx(&ALICE, json!({"TransactionType": "EscrowCreate", "Destination": addr(&BOB), "Amount": mpt(&id, amount),
                                 "FinishAfter": PCT + 100, "CancelAfter": PCT + 100_000}));
    w.commit(&ALICE, tx);
    w.edit(keylet::escrow_key(&ALICE, seq).0, |v| v["FinishAfter"] = json!(PCT - 100));
    let tx = w.tx(&BOB, json!({"TransactionType": "EscrowFinish", "Owner": addr(&ALICE), "OfferSequence": seq}));
    (w, tx)
}

// ---- P6, P7: multi-strand payments and crossings ----------------------------------------------------------------

fn xrp_path() -> Value {
    json!([{"currency": "XRP"}])
}

fn gbp_path() -> Value {
    json!([{"currency": "GBP", "issuer": addr(&GW3)}])
}

/// The three-strand ledger: USD→EUR direct (maker0 10 for 10 at the tip, maker1 20 for 10 behind), the XRP bridge
/// at 1.5 (maker2 sells XRP for USD, maker3 EUR for XRP), the GBP path at 1.3 (maker4 GBP for USD, maker5 EUR for
/// GBP); `tip` makes maker0's tip unusable.
#[derive(Clone, Copy, PartialEq)]
enum Tip {
    Funded,
    Drained,
    Expired,
    DeepFrozen,
    Unauthorized,
    Tiny,
}

fn three_strand_world(tip: Tip, amm: bool) -> World {
    let mut w = World::new();
    for id in [GW, EGW, GW3] {
        w.account(&id, None, LSF_DEFAULT_RIPPLE);
    }
    for id in [ALICE, BOB, AMMO] {
        w.account(&id, None, 0);
    }
    for i in 0..6 {
        w.account(&maker(i), None, 0);
    }
    w.line(&ALICE, &GW, "USD", "1000", "100000", 0);
    w.line(&ALICE, &EGW, "EUR", "0", "100000", 0);
    w.line(&BOB, &EGW, "EUR", "0", "100000", 0);
    for i in 0..6 {
        let m = maker(i);
        w.line(&m, &GW, "USD", "0", "100000", 0);
        w.line(&m, &EGW, "EUR", "100", "100000", 0);
        w.line(&m, &GW3, "GBP", "100", "100000", 0);
    }
    let s0 = w.offer(&maker(0), usd("10"), eur("10"));
    w.offer(&maker(1), usd("20"), eur("10"));
    w.offer(&maker(2), usd("15"), drops(10_000_000));
    w.offer(&maker(3), drops(10_000_000), eur("10"));
    w.offer(&maker(4), usd("13"), gbp("10"));
    w.offer(&maker(5), gbp("10"), eur("10"));
    if amm {
        // After the offers (an AMMCreate does not cross): 1.1 USD per EUR, between the direct tip (1) and maker1 (2).
        w.line(&AMMO, &GW, "USD", "5000", "100000", 0);
        w.line(&AMMO, &EGW, "EUR", "5000", "100000", 0);
        w.amm_create(&AMMO, usd("1100"), eur("1000"), 0);
    }
    match tip {
        Tip::Funded => {}
        Tip::Drained => w.set_held(&maker(0), &EGW, "EUR", "0"),
        Tip::Expired => w.expire(&maker(0), s0),
        Tip::DeepFrozen => w.or_flags(line_key(&maker(0), &EGW, "EUR"), LSF_HIGH_FREEZE | LSF_HIGH_DEEP_FREEZE),
        Tip::Unauthorized => {
            // GW requires authorization; maker0 may not receive USD.
            w.or_flags(keylet::account_root_key(&GW).0, LSF_REQUIRE_AUTH);
            for h in [ALICE, maker(1), maker(2), maker(3), maker(4), maker(5), AMMO] {
                if h != AMMO || amm {
                    w.authorize(&h, &GW, "USD");
                }
            }
            if amm {
                let (acct, _) = w.amm("USD", &GW, "EUR", &EGW);
                w.authorize(&acct, &GW, "USD");
            }
        }
        // 1e-15 EUR left: a dust-funded tip.
        Tip::Tiny => w.set_held(&maker(0), &EGW, "EUR", "0.000000000000001"),
    }
    w
}

fn pay_eur(w: &mut World, amount: &str, send_max: &str, paths: Value, flags: u64) -> Value {
    let mut f = json!({"TransactionType": "Payment", "Destination": addr(&BOB), "Amount": eur(amount), "SendMax": usd(send_max), "Flags": flags});
    if paths.as_array().is_some_and(|a| !a.is_empty()) {
        f["Paths"] = paths;
    }
    w.tx(&ALICE, f)
}

fn p6_cases(t: &mut Tally) {
    let tips = [
        ("funded", Tip::Funded),
        ("drained", Tip::Drained),
        ("expired", Tip::Expired),
        ("deepfrozen", Tip::DeepFrozen),
        ("unauth", Tip::Unauthorized),
        ("tiny", Tip::Tiny),
    ];
    for (tname, tip) in tips {
        for amm in [false, true] {
            let a = if amm { "_amm" } else { "" };
            // Three strands, 10 EUR for up to 30 USD; then 25 EUR partial (several passes); then with a limit.
            let mut w = three_strand_world(tip, amm);
            let tx = pay_eur(&mut w, "10", "30", json!([xrp_path(), gbp_path()]), 0);
            run_case(t, "P6", &format!("p6_3strand_{tname}{a}"), &w.pre, &tx, &[], true, "direct + XRP bridge + GBP path, 10 EUR");
            let mut w = three_strand_world(tip, amm);
            let tx = pay_eur(&mut w, "25", "60", json!([xrp_path(), gbp_path()]), TF_PARTIAL);
            run_case(t, "P6", &format!("p6_3strand_partial_{tname}{a}"), &w.pre, &tx, &[], true, "25 EUR partial, several passes");
            let mut w = three_strand_world(tip, amm);
            let tx = pay_eur(&mut w, "25", "40", json!([xrp_path(), gbp_path()]), TF_PARTIAL | TF_LIMIT_QUALITY);
            run_case(t, "P6", &format!("p6_3strand_limitq_{tname}{a}"), &w.pre, &tx, &[], true, "tfLimitQuality: SendMax/Amount = 1.6");
            let mut w = three_strand_world(tip, amm);
            let tx = pay_eur(&mut w, "10", "30", json!([xrp_path()]), 0);
            run_case(t, "P6", &format!("p6_2strand_{tname}{a}"), &w.pre, &tx, &[], true, "direct + XRP bridge");
            let mut w = three_strand_world(tip, amm);
            let tx = pay_eur(&mut w, "10", "30", json!([xrp_path(), gbp_path()]), TF_NO_DIRECT);
            run_case(t, "P6", &format!("p6_nodirect_{tname}{a}"), &w.pre, &tx, &[], true, "tfNoRippleDirect: bridge + GBP only (control)");
            // OfferCreate: alice buys 10 EUR for up to 30 USD (direct + XRP bridge strands), plain / FOK / sell.
            for (oname, flags) in [("cross", 0u64), ("cross_fok", TF_FOK), ("cross_sell", TF_SELL), ("cross_ioc", TF_IOC)] {
                let mut w = three_strand_world(tip, amm);
                let tx = w.tx(&ALICE, json!({"TransactionType": "OfferCreate", "TakerPays": eur("25"), "TakerGets": usd("60"), "Flags": flags}));
                run_case(t, "P6", &format!("p6_{oname}_{tname}{a}"), &w.pre, &tx, &[], true, "IOU/IOU crossing: direct + XRP bridge");
            }
        }
    }
}

/// P7: maker0 sells its only 10 EUR twice: 10 for 10 USD on the direct book and 10 for 10 XRP on the bridge's
/// second book (or 10 for 11 USD on the same book); maker2 sells XRP for USD at 1; maker1 (20 USD for 10 EUR) and
/// maker3 (25 for 10) behind. A pass on one book drains maker0; its other offer is then found unfunded. The books
/// hold 30 EUR: a tfFillOrKill crossing for more is killed; off, the kill removes maker0's second offer, on, it
/// stays (isRemovalCausedByPriorPasses); an expired one goes either way.
fn p7_world(expired_second: bool, second_book_xrp: bool) -> World {
    let mut w = World::new();
    for id in [GW, EGW] {
        w.account(&id, None, LSF_DEFAULT_RIPPLE);
    }
    for id in [ALICE, BOB] {
        w.account(&id, None, 0);
    }
    for i in 0..4 {
        w.account(&maker(i), None, 0);
    }
    w.line(&ALICE, &GW, "USD", "1000", "100000", 0);
    w.line(&ALICE, &EGW, "EUR", "0", "100000", 0);
    w.line(&BOB, &EGW, "EUR", "0", "100000", 0);
    for i in 0..4 {
        w.line(&maker(i), &GW, "USD", "0", "100000", 0);
        w.line(&maker(i), &EGW, "EUR", "10", "100000", 0);
    }
    w.offer(&maker(0), usd("10"), eur("10"));
    let s = if second_book_xrp { w.offer(&maker(0), drops(10_000_000), eur("10")) } else { w.offer(&maker(0), usd("11"), eur("10")) };
    w.offer(&maker(1), usd("20"), eur("10"));
    w.offer(&maker(2), usd("10"), drops(10_000_000));
    w.offer(&maker(3), usd("25"), eur("10"));
    if expired_second {
        w.expire(&maker(0), s);
    }
    w
}

fn p7_cases(t: &mut Tally) {
    for (wname, exp, xrp) in [("xrpbook", false, true), ("samebook", false, false), ("xrpbook_expired", true, true), ("samebook_expired", true, false)] {
        for (oname, pays, gets, flags) in [
            ("fok", "30", "100", TF_FOK),
            ("fok_sell", "30", "100", TF_FOK | TF_SELL),
            ("fok_fills", "20", "100", TF_FOK),
            ("plain", "30", "100", 0),
            ("ioc", "30", "100", TF_IOC),
            ("fok_limited", "40", "35", TF_FOK),
            // 30 EUR is all the books hold (maker0's 10 once, maker1's, maker3's): 35 is killed after every pass.
            ("fok_35", "35", "100", TF_FOK),
            ("fok_35_sell", "35", "100", TF_FOK | TF_SELL),
            ("ioc_35", "35", "100", TF_IOC),
        ] {
            let mut w = p7_world(exp, xrp);
            let tx = w.tx(&ALICE, json!({"TransactionType": "OfferCreate", "TakerPays": eur(pays), "TakerGets": usd(gets), "Flags": flags}));
            run_case(t, "P7", &format!("p7_{wname}_{oname}"), &w.pre, &tx, &[], true, "maker0 sells its 10 EUR twice");
        }
        // Payments discard a failure's removals whatever the rule: controls.
        for (pname, amount, flags) in [("pay_partial", "30", TF_PARTIAL), ("pay_full_fails", "45", 0)] {
            let mut w = p7_world(exp, xrp);
            let tx = pay_eur(&mut w, amount, "200", json!([xrp_path()]), flags);
            run_case(t, "P7", &format!("p7_{wname}_{pname}"), &w.pre, &tx, &[], true, "payment control");
        }
    }
}

// ---- P8: LPToken holders authorized for both pool assets -- the NFT sites (and DirectStep/OfferCreate/AMMBid) ----

/// gw's USD; egw's EUR under lsfRequireAuth; ammo's USD/EUR pool (ammo authorized). bob holds 10 LPTokens (paid by
/// ammo before the amendment) and, when `bob_auth`, an authorized EUR line; alice holds an NFT (transferable) and,
/// when `alice_auth`, an authorized EUR line; carol an LPToken line.
fn p8_world(bob_auth: bool, alice_auth: bool) -> (World, [u8; 20], String) {
    let mut w = World::new();
    w.account(&GW, None, LSF_DEFAULT_RIPPLE);
    w.account(&EGW, None, LSF_DEFAULT_RIPPLE | LSF_REQUIRE_AUTH);
    for id in [ALICE, BOB, CAROL, AMMO] {
        w.account(&id, None, 0);
    }
    w.line(&AMMO, &GW, "USD", "2000", "100000", 0);
    w.line(&AMMO, &EGW, "EUR", "2000", "100000", 0);
    w.authorize(&AMMO, &EGW, "EUR");
    w.amm_create(&AMMO, usd("1000"), eur("1000"), 0);
    let (amm, lpt) = w.amm("USD", &GW, "EUR", &EGW);
    let lpc = hex::encode_upper(lpt);
    let lp = |v: &str| json!({"currency": lpc, "issuer": addr(&amm), "value": v});
    if bob_auth {
        w.line(&BOB, &EGW, "EUR", "0", "100000", 0);
        w.authorize(&BOB, &EGW, "EUR");
    }
    if alice_auth {
        w.line(&ALICE, &EGW, "EUR", "0", "100000", 0);
        w.authorize(&ALICE, &EGW, "EUR");
    }
    for h in [BOB, CAROL, ALICE] {
        let tx = w.tx(&h, json!({"TransactionType": "TrustSet", "LimitAmount": lp("1000000"), "Flags": 0}));
        w.commit(&h, tx);
    }
    let tx = w.tx(&AMMO, json!({"TransactionType": "Payment", "Destination": addr(&BOB), "Amount": lp("10")}));
    w.commit(&AMMO, tx);
    // alice mints a transferable NFT.
    let tx = w.tx(&ALICE, json!({"TransactionType": "NFTokenMint", "NFTokenTaxon": 0, "Flags": 8}));
    let muts = w.commit(&ALICE, tx);
    let nft = muts
        .values()
        .filter_map(|(_, b)| {
            let v = decode(b);
            (v["LedgerEntryType"] == "NFTokenPage").then(|| v["NFTokens"][0]["NFToken"]["NFTokenID"].as_str().unwrap().to_string())
        })
        .next()
        .expect("alice's NFT");
    (w, amm, nft)
}

fn p8_cases(t: &mut Tally) {
    for (bob_auth, alice_auth) in [(false, false), (true, true), (false, true), (true, false)] {
        let sfx = format!("bob{}_alice{}", if bob_auth { "auth" } else { "unauth" }, if alice_auth { "auth" } else { "unauth" });
        let (w0, amm, nft) = p8_world(bob_auth, alice_auth);
        let (_, lpt) = w0.amm("USD", &GW, "EUR", &EGW);
        let lpc = hex::encode_upper(lpt);
        let lp = |v: &str| json!({"currency": lpc, "issuer": addr(&amm), "value": v});
        // NFTokenCreateOffer: alice sells her NFT for 5 LPTokens (checkTrustlineAuthorized(alice)).
        let mut w = World { pre: w0.pre.clone(), seqs: w0.seqs.clone() };
        let tx = w.tx(&ALICE, json!({"TransactionType": "NFTokenCreateOffer", "NFTokenID": nft, "Amount": lp("5"), "Flags": 1}));
        run_case(t, "P8", &format!("p8_nft_sell_offer_{sfx}"), &w.pre, &tx, &[], true, "NFTokenCreateOffer sell for LPTokens");
        // bob offers 5 LPTokens for alice's NFT (checkTrustlineAuthorized(bob)).
        let mut w = World { pre: w0.pre.clone(), seqs: w0.seqs.clone() };
        let tx = w.tx(&BOB, json!({"TransactionType": "NFTokenCreateOffer", "NFTokenID": nft, "Owner": addr(&ALICE), "Amount": lp("5"), "Flags": 0}));
        run_case(t, "P8", &format!("p8_nft_buy_offer_{sfx}"), &w.pre, &tx, &[], true, "NFTokenCreateOffer buy with LPTokens");
        // bob's buy offer placed before the amendment; alice accepts it.
        let mut w = World { pre: w0.pre.clone(), seqs: w0.seqs.clone() };
        let bseq = w.seqs[&BOB];
        let tx = w.tx(&BOB, json!({"TransactionType": "NFTokenCreateOffer", "NFTokenID": nft, "Owner": addr(&ALICE), "Amount": lp("5"), "Flags": 0}));
        let (ter, _) = w.try_commit(&BOB, tx);
        if ter == "tesSUCCESS" {
            let offer = hex::encode_upper(keylet::nft_offer_key(&BOB, bseq).0);
            let tx = w.tx(&ALICE, json!({"TransactionType": "NFTokenAcceptOffer", "NFTokenBuyOffer": offer}));
            run_case(t, "P8", &format!("p8_nft_accept_buy_{sfx}"), &w.pre, &tx, &[], true, "NFTokenAcceptOffer of an LPToken buy offer");
        } else {
            println!("B SKIP p8_nft_accept_buy_{sfx}: setup offer {ter}");
        }
        // alice's sell offer placed before the amendment; bob accepts it.
        let mut w = World { pre: w0.pre.clone(), seqs: w0.seqs.clone() };
        let aseq = w.seqs[&ALICE];
        let tx = w.tx(&ALICE, json!({"TransactionType": "NFTokenCreateOffer", "NFTokenID": nft, "Amount": lp("5"), "Flags": 1}));
        let (ter, _) = w.try_commit(&ALICE, tx);
        if ter == "tesSUCCESS" {
            let offer = hex::encode_upper(keylet::nft_offer_key(&ALICE, aseq).0);
            let tx = w.tx(&BOB, json!({"TransactionType": "NFTokenAcceptOffer", "NFTokenSellOffer": offer}));
            run_case(t, "P8", &format!("p8_nft_accept_sell_{sfx}"), &w.pre, &tx, &[], true, "NFTokenAcceptOffer of an LPToken sell offer");
        } else {
            println!("B SKIP p8_nft_accept_sell_{sfx}: setup offer {ter}");
        }
        // DirectStep: bob pays carol 3 LPTokens; OfferCreate: bob sells 3 LPTokens for 3 XRP; AMMBid by bob.
        let mut w = World { pre: w0.pre.clone(), seqs: w0.seqs.clone() };
        let tx = w.tx(&BOB, json!({"TransactionType": "Payment", "Destination": addr(&CAROL), "Amount": lp("3")}));
        run_case(t, "P8", &format!("p8_direct_bob_to_carol_{sfx}"), &w.pre, &tx, &[], true, "DirectStep LPToken hop");
        let mut w = World { pre: w0.pre.clone(), seqs: w0.seqs.clone() };
        let tx = w.tx(&BOB, json!({"TransactionType": "OfferCreate", "TakerPays": drops(3_000_000), "TakerGets": lp("3"), "Flags": 0}));
        run_case(t, "P8", &format!("p8_offer_bob_sells_lpt_{sfx}"), &w.pre, &tx, &[], true, "OfferCreate selling LPTokens");
        let mut w = World { pre: w0.pre.clone(), seqs: w0.seqs.clone() };
        let tx = w.tx(&BOB, json!({"TransactionType": "AMMBid", "Asset": {"currency": "USD", "issuer": addr(&GW)}, "Asset2": {"currency": "EUR", "issuer": addr(&EGW)}, "BidMax": lp("1")}));
        run_case(t, "P8", &format!("p8_ammbid_bob_{sfx}"), &w.pre, &tx, &[], true, "AMMBid preclaim");
        // OfferStream: bob's LPToken sell offer (placed before), alice buys LPTokens with XRP.
        let mut w = World { pre: w0.pre.clone(), seqs: w0.seqs.clone() };
        let tx = w.tx(&BOB, json!({"TransactionType": "OfferCreate", "TakerPays": drops(3_000_000), "TakerGets": lp("3"), "Flags": 0}));
        let (ter, _) = w.try_commit(&BOB, tx);
        if ter == "tesSUCCESS" {
            let tx = w.tx(&CAROL, json!({"TransactionType": "OfferCreate", "TakerPays": lp("2"), "TakerGets": drops(2_000_000), "Flags": 0}));
            run_case(t, "P8", &format!("p8_stream_carol_takes_bob_lpt_{sfx}"), &w.pre, &tx, &[], true, "OfferStream: an unauthorized owner's LPToken offer");
            let tx = w.tx(&CAROL, json!({"TransactionType": "Payment", "Destination": addr(&CAROL), "Amount": lp("2"), "SendMax": drops(3_000_000), "Flags": TF_PARTIAL}));
            run_case(t, "P8", &format!("p8_stream_carol_pays_self_lpt_{sfx}"), &w.pre, &tx, &[], true, "OfferStream via a payment");
        }
    }
}

// ---- TransfersNotFrozen (fixCleanup3_5_0's holder-only skip; G3 off) --------------------------------------------
//
// maker0 holds USD of gw AND USD of egw (one currency code, two issuers) and offers egw's for gw's; alice crosses.
// maker0's group (USD, maker0) has a sender line and a receiver line, both as holder. 3.4.1/off judges maker0's own
// flags as if it issued: GlobalFreeze (G3), its own-side freeze on the line it sends from, its own deep freeze.

fn tnf_world(flag: &str) -> World {
    let mut w = World::new();
    for id in [GW, EGW] {
        w.account(&id, None, LSF_DEFAULT_RIPPLE);
    }
    let mflags = if flag == "global" { LSF_GLOBAL_FREEZE } else { 0 };
    w.account(&ALICE, None, 0);
    w.account(&maker(0), None, mflags);
    w.line(&ALICE, &GW, "USD", "100", "100000", 0);
    w.line(&ALICE, &EGW, "USD", "0", "100000", 0);
    w.line(&maker(0), &GW, "USD", "0", "100000", 0);
    w.line(&maker(0), &EGW, "USD", "100", "100000", 0);
    w.offer(&maker(0), usd("10"), iou("USD", &EGW, "10"));
    // maker0 sorts low on both lines; its own side is Low.
    match flag {
        "ownfreeze_send" => w.or_flags(line_key(&maker(0), &EGW, "USD"), LSF_LOW_FREEZE),
        "ownfreeze_recv" => w.or_flags(line_key(&maker(0), &GW, "USD"), LSF_LOW_FREEZE),
        "owndeep_send" => w.or_flags(line_key(&maker(0), &EGW, "USD"), LSF_LOW_FREEZE | LSF_LOW_DEEP_FREEZE),
        "owndeep_recv" => w.or_flags(line_key(&maker(0), &GW, "USD"), LSF_LOW_FREEZE | LSF_LOW_DEEP_FREEZE),
        _ => {}
    }
    w
}

fn tnf_cases(t: &mut Tally) {
    for flag in ["none", "global", "ownfreeze_send", "ownfreeze_recv", "owndeep_send", "owndeep_recv"] {
        let mut w = tnf_world(flag);
        let tx = w.tx(&ALICE, json!({"TransactionType": "OfferCreate", "TakerPays": iou("USD", &EGW, "5"), "TakerGets": usd("5"), "Flags": 0}));
        run_case(t, "TNF", &format!("tnf_cross_{flag}"), &w.pre, &tx, &[], true, "holder-only maker0, one currency two issuers");
        let mut w = tnf_world(flag);
        let tx = w.tx(&ALICE, json!({"TransactionType": "Payment", "Destination": addr(&ALICE), "Amount": iou("USD", &EGW, "5"), "SendMax": usd("6"),
                                     "Paths": [[{"currency": "USD", "issuer": addr(&EGW)}]]}));
        run_case(t, "TNF", &format!("tnf_selfpay_{flag}"), &w.pre, &tx, &[], true, "the same through a payment to self");
    }
}

#[test]
fn fix350b_cases() {
    check_version();
    let mut t = Tally::default();
    let only = std::env::var("B_ONLY").unwrap_or_default();
    let want = |s: &str| only.is_empty() || only.split(',').any(|o| o == s);
    let sections: [(&str, fn(&mut Tally)); 6] = [("R12", r12_cases), ("MPT", mpt_cases), ("P6", p6_cases), ("P7", p7_cases), ("P8", p8_cases), ("TNF", tnf_cases)];
    let mut broken = Vec::new();
    for (name, f) in sections {
        if want(name) && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut t))).is_err() {
            println!("B SETUP-PANIC section {name}");
            broken.push(name);
        }
    }
    report(&t, "cases");
    assert!(broken.is_empty(), "sections whose ledger could not be built: {broken:?}");
}

// ---- the multi-strand fuzzer -------------------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
    }
    fn next(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    /// True with probability `pct` percent.
    fn pct(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
    fn pick<T: Copy>(&mut self, v: &[T]) -> T {
        v[self.below(v.len() as u64) as usize]
    }
}

/// A book: what the taker pays (in), what the maker sells (out).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Side {
    Usd,
    Eur,
    Gbp,
    Xrp,
}

fn amount_of(side: Side, cents: u64) -> Value {
    match side {
        Side::Usd => usd(&dec(cents)),
        Side::Eur => eur(&dec(cents)),
        Side::Gbp => gbp(&dec(cents)),
        Side::Xrp => drops(cents * 10_000),
    }
}

const BOOKS: [(Side, Side); 6] = [(Side::Usd, Side::Eur), (Side::Usd, Side::Xrp), (Side::Xrp, Side::Eur), (Side::Usd, Side::Gbp), (Side::Gbp, Side::Eur), (Side::Xrp, Side::Gbp)];

/// One random ledger and transaction. Returns the world, the transaction and a one-line description.
fn fuzz_world(seed: u64) -> (World, Value, String) {
    let mut r = Rng::new(seed);
    let mut w = World::new();
    let rate = |r: &mut Rng| match r.below(100) {
        0..=59 => None,
        60..=84 => Some(1_002_000_000u32),
        _ => Some(1_250_000_000),
    };
    let (rg, re, r3) = (rate(&mut r), rate(&mut r), rate(&mut r));
    w.account(&GW, rg, LSF_DEFAULT_RIPPLE);
    w.account(&EGW, re, LSF_DEFAULT_RIPPLE);
    w.account(&GW3, r3, LSF_DEFAULT_RIPPLE);
    for id in [ALICE, BOB, AMMO] {
        w.account(&id, None, 0);
    }
    let nm = 3 + r.below(6) as u8;
    for i in 0..nm {
        w.account(&maker(i), None, 0);
        w.line(&maker(i), &GW, "USD", "0", "1000000", 0);
        w.line(&maker(i), &EGW, "EUR", "500", "1000000", 0);
        w.line(&maker(i), &GW3, "GBP", "500", "1000000", 0);
    }
    w.line(&ALICE, &GW, "USD", "1000", "1000000", 0);
    w.line(&ALICE, &EGW, "EUR", "0", "1000000", 0);
    w.line(&BOB, &EGW, "EUR", "0", "1000000", 0);
    let mut desc = format!("rates {:?}/{:?}/{:?} makers {nm}", rg, re, r3);
    let usd_eur_amm = r.pct(30);
    let xrp_eur_amm = r.pct(20);
    // Offers: quality in percent of the "in" per "out" unit.
    let mut offers: Vec<([u8; 20], u32)> = Vec::new();
    let quals = [90u64, 100, 100, 105, 110, 120, 150, 200];
    let mut placed = 0;
    for i in 0..nm {
        let n = 1 + r.below(5);
        for _ in 0..n {
            let (bin, bout) = r.pick(&BOOKS);
            let q = r.pick(&quals);
            let g = 200 * (1 + r.below(15)); // out in hundredths: 2 to 30 units
            let p = g * q / 100;
            let seq = w.seqs[&maker(i)];
            let tx = w.tx(&maker(i), json!({"TransactionType": "OfferCreate", "TakerPays": amount_of(bin, p), "TakerGets": amount_of(bout, g), "Flags": 0}));
            let (ter, _) = w.try_commit(&maker(i), tx);
            if ter == "tesSUCCESS" {
                offers.push((maker(i), seq));
                placed += 1;
            }
        }
    }
    desc += &format!(" offers {placed}");
    // Pools after the offers (an AMMCreate does not cross), so offers better than a pool stay on the books.
    if usd_eur_amm || xrp_eur_amm {
        w.line(&AMMO, &GW, "USD", "5000", "1000000", 0);
        w.line(&AMMO, &EGW, "EUR", "5000", "1000000", 0);
    }
    if usd_eur_amm {
        let q = r.pick(&[95u64, 100, 105, 110, 125]);
        let fee = r.pick(&[0u32, 100, 500]);
        w.amm_create(&AMMO, usd(&dec(q * 1000)), eur("1000"), fee);
        desc += &format!(" ammUE q{q} f{fee}");
    }
    if xrp_eur_amm {
        let q = r.pick(&[95u64, 100, 110, 130]);
        let fee = r.pick(&[0u32, 300]);
        w.amm_create(&AMMO, drops(q * 10_000_000), eur("1000"), fee);
        desc += &format!(" ammXE q{q} f{fee}");
    }
    // Perturbations.
    let mut pert = Vec::new();
    for i in 0..nm {
        let m = maker(i);
        for (code, iss) in [("EUR", EGW), ("GBP", GW3)] {
            match r.below(100) {
                0..=19 => {
                    w.set_held(&m, &iss, code, "0");
                    pert.push(format!("m{i}{code}=0"));
                }
                20..=34 => {
                    let v = dec(1 + r.below(3000));
                    w.set_held(&m, &iss, code, &v);
                    pert.push(format!("m{i}{code}={v}"));
                }
                _ => {}
            }
        }
        if r.pct(12) {
            let k = keylet::account_root_key(&m).0;
            w.edit(k, |a| {
                let oc = a["OwnerCount"].as_u64().unwrap();
                a["Balance"] = json!((1_000_000 + 200_000 * oc).to_string());
            });
            pert.push(format!("m{i}XRP=0"));
        }
        if r.pct(4) {
            w.or_flags(line_key(&m, &EGW, "EUR"), LSF_HIGH_FREEZE | LSF_HIGH_DEEP_FREEZE);
            pert.push(format!("m{i}EURdeep"));
        }
    }
    for (o, s) in offers.clone() {
        if r.pct(10) {
            w.expire(&o, s);
            pert.push(format!("exp{}:{s}", o[0] - 0x20));
        }
    }
    if r.pct(10) {
        w.or_flags(keylet::account_root_key(&EGW).0, LSF_REQUIRE_AUTH);
        for h in [ALICE, BOB] {
            w.authorize(&h, &EGW, "EUR");
        }
        if usd_eur_amm || xrp_eur_amm {
            w.authorize(&AMMO, &EGW, "EUR");
        }
        for (c1, i1) in [("USD", GW), ("XRP", GW)] {
            if (c1 == "USD" && usd_eur_amm) || (c1 == "XRP" && xrp_eur_amm) {
                let (acct, _) = w.amm(c1, &i1, "EUR", &EGW);
                w.authorize(&acct, &EGW, "EUR");
            }
        }
        let mut unauth = Vec::new();
        for i in 0..nm {
            if r.pct(70) {
                w.authorize(&maker(i), &EGW, "EUR");
            } else {
                unauth.push(i);
            }
        }
        pert.push(format!("EGWauth unauth{unauth:?}"));
    }
    desc += &format!(" pert [{}]", pert.join(" "));
    // The transaction.
    let tx = if r.pct(65) {
        let g = 3 + r.below(58);
        let m = r.pick(&[120u64, 150, 200, 300]);
        let mut paths = Vec::new();
        match r.below(5) {
            0 => paths.push(xrp_path()),
            1 => paths.push(gbp_path()),
            2 => {
                paths.push(xrp_path());
                paths.push(gbp_path());
            }
            3 => {
                paths.push(gbp_path());
                paths.push(xrp_path());
                paths.push(json!([{"currency": "XRP"}, {"currency": "GBP", "issuer": addr(&GW3)}]));
            }
            _ => {}
        }
        let mut flags = 0;
        if r.pct(40) {
            flags |= TF_PARTIAL;
        }
        if r.pct(20) {
            flags |= TF_LIMIT_QUALITY;
        }
        if !paths.is_empty() && r.pct(10) {
            flags |= TF_NO_DIRECT;
        }
        desc += &format!(" | Payment {g} EUR sendmax x{m}% paths {} flags {flags:#x}", paths.len());
        pay_eur(&mut w, &dec(g * 100), &dec(g * m), Value::Array(paths), flags)
    } else {
        let g = 3 + r.below(58);
        let q = r.pick(&[100u64, 120, 150, 200, 300]);
        let mut flags = match r.below(100) {
            0..=24 => TF_FOK,
            25..=44 => TF_IOC,
            _ => 0,
        };
        if r.pct(20) {
            flags |= TF_SELL;
        }
        if r.pct(10) {
            flags |= TF_PASSIVE;
        }
        desc += &format!(" | OfferCreate {g} EUR for x{q}% USD flags {flags:#x}");
        w.tx(&ALICE, json!({"TransactionType": "OfferCreate", "TakerPays": eur(&dec(g * 100)), "TakerGets": usd(&dec(g * q)), "Flags": flags}))
    };
    (w, tx, desc)
}

#[test]
fn fix350b_fuzz() {
    check_version();
    let n: u64 = std::env::var("B_FUZZ_N").ok().and_then(|v| v.parse().ok()).unwrap_or(300);
    let s0: u64 = std::env::var("B_FUZZ_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let mut t = Tally::default();
    let mut skipped = 0;
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for seed in s0..s0 + n {
        let built = std::panic::catch_unwind(|| fuzz_world(seed));
        let Ok((w, tx, desc)) = built else {
            println!("B SKIP fuzz_{seed}: the ledger could not be built");
            skipped += 1;
            continue;
        };
        println!("B FUZZ seed {seed}: {desc}");
        let before = t.moved.len();
        run_case(&mut t, "FUZZ", &format!("fuzz_{seed}"), &w.pre, &tx, &[], false, &desc);
        let k = format!("{}{}", tx["TransactionType"].as_str().unwrap(), if t.moved.len() > before { " moved" } else { "" });
        *kinds.entry(k).or_default() += 1;
    }
    println!("B FUZZ kinds {kinds:?} skipped {skipped}");
    report(&t, "fuzz");
}

/// The differences this file found, pinned (each was DIFFER at 895869d): libxrpl and our engine must agree, with
/// fixCleanup3_5_0 off and on.
/// - fuzz seeds 270 and 287: a multi-strand payment whose strands deliver a rounding hair more than asked;
///   rippled's flow answers tefEXCEPTION (StrandFlow.h:927-935), we answered telFAILED_PROCESSING. Mainnet today.
/// - R11 legacy divRound: an MPT escrow of 9e18 at 1% with fixCleanup3_4_0 and fixCleanup3_5_0 off; muldivRound
///   throws past 64 bits, tefEXCEPTION; we delivered. Not on mainnet (fixCleanup3_4_0 is enabled).
#[test]
fn fix350b_regressions() {
    check_version();
    let mut t = Tally::default();
    for seed in [270u64, 287] {
        let (w, tx, desc) = fuzz_world(seed);
        run_case(&mut t, "FLOW", &format!("fuzz_{seed}"), &w.pre, &tx, &[], false, &desc);
    }
    let (w, tx) = escrow_finish_case(1000, "9000000000000000000");
    run_case(&mut t, "R11", "escrow_mpt_fee_big_no340", &w.pre, &tx, &["fixCleanup3_4_0"], false, "R11 legacy overflow");
    report(&t, "regressions");
    assert!(t.differ.is_empty(), "differences: {:?}", t.differ);
}
