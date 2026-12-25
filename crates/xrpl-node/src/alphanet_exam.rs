//! Feature `pq`: the engine applies AlphaNet's transactions, ledger by ledger, and every entry it leaves is compared with the
//! one XRPLF's code left, byte for byte. The ledgers are a drill network's, exported by the lab repo's `export_chain.py`.
//! Used by `examples/alphanet_exam.rs` and `tests/alphanet_apply.rs`.
//!
//! Each ledger starts from the true state of the one before, so that one mistake costs one ledger. A difference is put down to
//! the last transaction whose metadata names the entry.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::io::Read;
use std::sync::LazyLock;

use serde_json::{json, Value};
use xrpl_core::codec::definitions::Definitions;
use xrpl_core::types::Hash256;
use xrpl_ledger::ledger::close::{apply_in_passes, ApplyOutcome, TransactionEntry};
use xrpl_ledger::ledger::header::LedgerHeader;
use xrpl_ledger::ledger::invariants::{take_enforced, with_mode, Mode};
use xrpl_ledger::ledger::sandbox::SandboxEntry;
use xrpl_ledger::ledger::state::LedgerState;
use xrpl_ledger::ledger::threading::stamp_batch_threading;
use xrpl_ledger::tx::alphanet::code::take_fuel;
use xrpl_ledger::tx::batch::{take_inner_results, take_inner_touched};
use crate::native_order::{canonical_set, classify};
use crate::native_apply::{build_txfields, canon_for_encode, hexify_addresses, native_apply_one, native_apply_one_staged, update_skip_list};
use crate::numbering;

static DEFS: LazyLock<Definitions> = LazyLock::new(|| numbering::alphanet().clone());

fn key(hex_key: &str) -> Hash256 {
    let mut k = [0; 32];
    k.copy_from_slice(&hex::decode(hex_key).unwrap_or(vec![0; 32]));
    Hash256(k)
}

/// A leaf's bytes as the engine's JSON.
fn decode_leaf(key: &Hash256, blob: &[u8]) -> Option<Vec<u8>> {
    let mut j = DEFS.decode(blob).ok()?;
    hexify_addresses(&mut j);
    j["index"] = json!(hex::encode_upper(key.0));
    serde_json::to_vec(&j).ok()
}

/// The engine's JSON as the ledger's bytes.
fn encode_leaf(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut v: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    canon_for_encode(&mut v);
    if let Some(o) = v.as_object_mut() {
        o.remove("index");
    }
    DEFS.encode(&v).map_err(|e| e.to_string())
}

/// What a type's transactions came to.
#[derive(Default)]
pub struct Mark {
    /// How many there are, how many got the right code, and how many left every entry as it should be.
    pub all: usize,
    pub code: usize,
    pub entries: usize,
    /// Those the engine has no code to apply.
    pub no_code: usize,
}

struct Tx {
    kind: String,
    json: Value,
    want: String,
    touched: HashSet<String>,
    hash: String,
    /// The fuel its code used, as the metadata says.
    fuel: Option<u64>,
    /// The Batch or the contract's call that sent it.
    parent: Option<String>,
    /// Why it, or its record, is not written back as it was read: a node that takes its ledgers from peers refuses such a ledger whole
    /// (`peer_source::assemble`).
    unwritten: Option<String>,
}

/// Why `bytes`, read as `v`, are not written back the same.
fn unwritten(what: &str, bytes: &[u8], v: &Value) -> Option<String> {
    let mut v = v.clone();
    canon_for_encode(&mut v);
    match DEFS.encode(&v) {
        Ok(b) if b == bytes => None,
        Ok(b) => Some(format!("{what} is written back otherwise from byte {}", b.iter().zip(bytes).take_while(|(a, b)| a == b).count())),
        Err(e) => Some(format!("{what} is not written back: {e}")),
    }
}

fn transactions(ledger: &Value) -> Vec<Tx> {
    let mut out: Vec<(u64, Tx)> = ledger["txs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let blob = hex::decode(t["blob"].as_str()?).ok()?;
            // What cannot be read would be a transaction that nobody sat for: never silently.
            let read = |bytes: &[u8]| DEFS.decode(bytes).unwrap_or_else(|e| panic!("ledger {}: {e}: {}", ledger["seq"], hex::encode_upper(bytes)));
            let mut json = read(&blob);
            let record = hex::decode(t["meta"].as_str()?).ok()?;
            let meta = read(&record);
            let unwritten = unwritten("it", &blob, &json).or_else(|| unwritten("its record", &record, &meta));
            let nodes = meta["AffectedNodes"].as_array().cloned().unwrap_or_default();
            let touched = nodes.iter().filter_map(|n| Some(n.as_object()?.values().next()?["LedgerIndex"].as_str()?.to_uppercase())).collect();
            // The hash of its bytes, unless the ledger holds it under another id (`tx::batch::FILED_AS`).
            let hash = t["hash"].as_str().map_or_else(|| hex::encode_upper(crate::mempool::validate::transaction_hash(&blob).0), str::to_string);
            json["hash"] = Value::String(hash.clone());
            let tx = Tx {
                kind: json["TransactionType"].as_str()?.into(),
                want: meta["TransactionResult"].as_str()?.into(),
                json,
                touched,
                hash,
                fuel: meta["GasUsed"].as_u64(),
                parent: meta["ParentBatchID"].as_str().map(str::to_string),
                unwritten,
            };
            Some((meta["TransactionIndex"].as_u64()?, tx))
        })
        .collect();
    out.sort_by_key(|t| t.0);
    out.into_iter().map(|t| t.1).collect()
}

/// The fields in which two entries differ, for a reader.
fn differences(ours: Option<&[u8]>, theirs: Option<&[u8]>) -> String {
    let read = |b: Option<&[u8]>| b.and_then(|b| DEFS.decode(b).ok());
    match (read(ours), read(theirs)) {
        (Some(Value::Object(o)), Some(Value::Object(t))) => {
            let names: BTreeSet<&String> = o.keys().chain(t.keys()).collect();
            let diff = names.into_iter().filter(|n| o.get(*n) != t.get(*n));
            let show = |v: Option<&Value>| v.map_or("-".into(), |v| v.to_string().chars().take(90).collect::<String>());
            // Long bytes: every place where they differ, by its number.
            let bytes = |v: Option<&Value>| v.and_then(|v| hex::decode(v.as_str()?).ok()).filter(|b| b.len() > 40);
            let told = |n: &String| match (bytes(o.get(n)), bytes(t.get(n))) {
                (Some(a), Some(b)) if a.len() == b.len() => {
                    let at: Vec<String> = (0..a.len()).filter(|i| a[*i] != b[*i]).map(|i| format!("{i}:{:02X}/{:02X}", a[i], b[i])).collect();
                    format!("{n}: at (ours/theirs) {}", at.join(" "))
                }
                _ => format!("{n}: ours {} theirs {}", show(o.get(n)), show(t.get(n))),
            };
            diff.map(told).collect::<Vec<_>>().join("; ")
        }
        (None, Some(t)) => format!("missing here: {}", t["LedgerEntryType"]),
        (Some(o), None) => format!("not there: {}", o["LedgerEntryType"]),
        _ => "unreadable".into(),
    }
}

/// The exam's result: each type's marks, the ledgers and how many are the same to the byte, and the first differences.
pub struct Report {
    pub marks: BTreeMap<String, Mark>,
    pub ledgers: usize,
    pub same: usize,
    pub said: Vec<String>,
    /// How often each type came with these flags to this result: what the ledgers try, and what they do not.
    pub seen: BTreeMap<String, usize>,
    /// Of [`sit_from_sets`]: the ledgers that have transactions, and those whose order and results the engine found from the set alone.
    pub sets: usize,
    pub ordered: usize,
}

fn chain(path: &std::path::Path) -> Value {
    let mut text = String::new();
    let file = std::fs::File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    flate2::read::GzDecoder::new(file).read_to_string(&mut text).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// One ledger's transactions as a line each: its place, its result, and what it says.
pub fn read_ledger(path: &std::path::Path, seq: u64) -> Vec<String> {
    let chain = chain(path);
    let ledger = chain["ledgers"].as_array().into_iter().flatten().find(|l| l["seq"] == seq);
    let told = |t: &Tx| format!("{} {} {} {}", &t.hash[..12], t.want, t.parent.as_deref().map_or("", |p| &p[..12]), t.json);
    ledger.map_or(Vec::new(), |l| transactions(l).iter().map(told).collect())
}

/// Apply every ledger of these files; tell up to `show` differences, of one type if `only` names it.
pub fn sit(paths: &[std::path::PathBuf], only: Option<String>, show: usize) -> Report {
    // As a node on AlphaNet reads and writes, everywhere in the engine.
    DEFS.scope(|| sit_with(paths, only, show, false))
}

/// [`sit`], and before each ledger the harder question: only its set of transactions is given, and the engine finds their order, in up to three
/// passes, as a validator has to ([`in_our_order`]).
pub fn sit_from_sets(paths: &[std::path::PathBuf], show: usize) -> Report {
    DEFS.scope(|| sit_with(paths, None, show, true))
}

/// The order in which our engine applies this ledger's set, with each result; the state is left as it was. Not in it: what a Batch or a
/// contract sent, which comes with its sender. `set`: the hash of the agreed set, which salts the order, where the recording has it. The
/// ledger's own transactions make the same hash, unless one of the set came to nothing and is in no ledger.
fn in_our_order(state: &mut LedgerState, txs: &[Tx], set: Option<[u8; 32]>) -> Vec<(String, String)> {
    let own: Vec<&Value> = txs.iter().filter(|t| t.parent.is_none()).map(|t| &t.json).collect();
    let by_hash: BTreeMap<&str, &Value> = own.iter().filter_map(|t| Some((t["hash"].as_str()?, *t))).collect();
    let mut undo: BTreeMap<[u8; 32], Option<Vec<u8>>> = BTreeMap::new();
    let mut codes = BTreeMap::new();
    let passes = apply_in_passes(canonical_set(&own, &HashSet::new(), set), |entry, certain_retry| {
        let hash = hex::encode_upper(entry.hash.0);
        let Some(fields) = by_hash.get(hash.as_str()).and_then(|t| build_txfields(t)) else { return ApplyOutcome::Fail };
        let (code, mods, reached) = with_mode(Mode::Enforce, || native_apply_one_staged(state, &fields));
        let outcome = classify(&code, certain_retry, reached);
        if outcome == ApplyOutcome::Success {
            for (k, e) in mods {
                undo.entry(k.0).or_insert_with(|| state.state_map.lookup(&k).map(|b| b.to_vec()));
                put(state, k, e);
            }
            codes.insert(hash, code);
        }
        outcome
    });
    for (k, was) in undo {
        put(state, Hash256(k), was.map_or(SandboxEntry::Deleted, SandboxEntry::Modified));
    }
    let hash = |(_, e): (usize, TransactionEntry)| hex::encode_upper(e.hash.0);
    passes.applied.into_iter().map(hash).map(|h| (h.clone(), codes.remove(&h).unwrap_or_default())).collect()
}

fn put(state: &mut LedgerState, k: Hash256, e: SandboxEntry) {
    let _ = match e {
        SandboxEntry::Created(b) | SandboxEntry::Modified(b) => state.state_map.insert(k, b).map(|_| ()),
        SandboxEntry::Deleted => state.state_map.delete(&k).map(|_| ()),
    };
}

fn sit_with(paths: &[std::path::PathBuf], only: Option<String>, mut show: usize, from_sets: bool) -> Report {
    let (mut sets, mut ordered) = (0, 0);
    let mut said = Vec::new();
    let mut marks: BTreeMap<String, Mark> = BTreeMap::new();
    let (mut ledgers, mut same) = (0, 0);
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for path in paths {
        let chain = chain(path);
        // A proof of recovery names the network.
        crate::mempool::context::set_network_id(chain["network_id"].as_u64().unwrap_or(0) as u32);
        let zero = Hash256([0; 32]);
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: 0, total_coins: 0, parent_hash: zero, transaction_hash: zero, account_hash: zero, parent_close_time: 0, close_time: 0,
            close_time_resolution: 10, close_flags: 0,
        });
        state.leaf_decoder = Some(decode_leaf);
        state.complete = true; // a pool that is not in it is no pool
        for e in chain["state"].as_array().unwrap() {
            let _ = state.state_map.insert(key(e[0].as_str().unwrap()), hex::decode(e[1].as_str().unwrap()).unwrap());
        }
        let net = path.file_name().and_then(|n| n.to_str()).unwrap_or("?").replace(".json.gz", "");
        for l in chain["ledgers"].as_array().unwrap().iter().skip(1) {
            let number = |f: &str| l[f].as_u64().or_else(|| l[f].as_str()?.parse().ok()).unwrap_or(0);
            let seq = number("seq") as u32;
            // `EXAM_TRACE=<ledger>`: how the payment engine gets there, for one of them.
            if let Ok(only) = std::env::var("EXAM_TRACE") {
                if only == seq.to_string() { std::env::set_var("XRPL_FLOW_TRACE", "1") } else { std::env::remove_var("XRPL_FLOW_TRACE") }
            }
            state.header.sequence = seq - 1;
            state.header.total_coins = number("total_coins");
            state.header.parent_hash = key(l["parent_hash"].as_str().unwrap());
            state.header.parent_close_time = number("parent_close_time") as u32;
            state.header.close_time = number("parent_close_time") as u32;
            state.header.close_time_resolution = number("close_time_resolution") as u8;
            state.freeze_rules();
            let mut dirty: HashSet<Hash256> = HashSet::new();
            let mut undo: BTreeMap<[u8; 32], Option<Vec<u8>>> = BTreeMap::new();
            let txs = transactions(l);
            if from_sets && !txs.is_empty() {
                sets += 1;
                let theirs = txs.iter().filter(|t| t.parent.is_none()).map(|t| (t.hash.clone(), t.want.clone()));
                let (ours, theirs): (Vec<_>, Vec<_>) = (in_our_order(&mut state, &txs, l["set"].as_str().map(|h| key(h).0)), theirs.collect());
                ordered += usize::from(ours == theirs);
                if ours != theirs && show > 0 {
                    let line = |all: &[(String, String)]| all.iter().map(|(h, c)| format!("{} {c}", &h[..8])).collect::<Vec<_>>().join(", ");
                    said.push(format!("{net} #{seq}: from the set alone: ours [{}], theirs [{}]", line(&ours), line(&theirs)));
                    show -= 1;
                }
            }
            let mut blamed: HashSet<usize> = HashSet::new();
            let mut inner: VecDeque<String> = VecDeque::new();
            for (i, tx) in txs.iter().enumerate() {
                let m = marks.entry(tx.kind.clone()).or_default();
                m.all += 1;
                let flags = tx.json["Flags"].as_u64().unwrap_or(0) & 0x3FFF_FFFF;
                *seen.entry(format!("{} {flags:#x} {}", tx.kind, tx.want)).or_default() += 1;
                // Applied with the one that sent it, which told what it came to.
                if tx.parent.is_some() {
                    match inner.pop_front() {
                        Some(code) if code == tx.want => m.code += 1,
                        code => {
                            blamed.insert(i);
                            said.push(format!("{net} #{seq} {} {}: sent, ours {code:?}, theirs {}", tx.kind, &tx.hash[..12], tx.want));
                        }
                    }
                    continue;
                }
                let Some(fields) = build_txfields(&tx.json) else { continue };
                // With the checks a ledger ends with (`checkInvariants`), as xrpld runs them.
                let _ = take_fuel();
                let (code, mut mods) = with_mode(if std::env::var("EXAM_UNCHECKED").is_ok() { Mode::Watch } else { Mode::Enforce }, || native_apply_one(&state, &fields));
                let code = match (take_fuel(), tx.fuel) {
                    (ours, theirs) if ours == theirs => code,
                    (ours, theirs) => format!("{code} for {ours:?} fuel, not {theirs:?}"),
                };
                let broken: Vec<String> = take_enforced().iter().flat_map(|e| &e.failures).map(|f| format!("{f:?}")).collect();
                // `EXAM_BROKEN`: also why a result is refused that both refuse.
                if tx.want == "tecINVARIANT_FAILED" && code == tx.want && std::env::var("EXAM_BROKEN").is_ok() {
                    said.push(format!("{net} #{seq} {} {}: refused by both: {}", tx.kind, &tx.hash[..12], broken.join("; ")));
                }
                // Those of its transactions that came to nothing are in no ledger.
                let applied = |(code, _): &(String, _)| code.starts_with("tes") || code.starts_with("tec");
                let (codes, mut touched): (Vec<_>, Vec<_>) = take_inner_results().into_iter().zip(take_inner_touched().into_iter().chain(std::iter::repeat_with(Vec::new))).filter(applied).unzip();
                inner = codes.into();
                let ids: Vec<String> = txs.iter().filter(|t| t.parent.as_ref() == Some(&tx.hash)).map(|t| t.hash.clone()).collect();
                touched.resize(ids.len(), Vec::new());
                stamp_batch_threading(&mut mods, &|k| state.read_json(k), &tx.hash, seq, &ids, &touched);
                if code == "tecUNSUPPORTED" {
                    m.no_code += 1;
                    blamed.insert(i);
                } else if code == tx.want {
                    m.code += 1;
                } else {
                    blamed.insert(i);
                    if show > 0 && only.as_ref().is_none_or(|t| *t == tx.kind) {
                        said.push(format!("{net} #{seq} {} {}: ours {code}, theirs {} {}", tx.kind, &tx.hash[..12], tx.want, broken.join("; ")));
                        show -= 1;
                    }
                }
                for (k, e) in mods {
                    undo.entry(k.0).or_insert_with(|| state.state_map.lookup(&k).map(|b| b.to_vec()));
                    put(&mut state, k, e);
                    dirty.insert(k);
                }
            }
            for k in [xrpl_ledger::ledger::keylet::skip_list_key(), crate::native_apply::skip_every_key(seq - 1)] {
                undo.entry(k.0).or_insert_with(|| state.state_map.lookup(&k).map(|b| b.to_vec()));
            }
            update_skip_list(&mut state, &mut dirty, seq, l["parent_hash"].as_str().unwrap());
            // Every entry that changed here or there.
            let changed = l["changed"].as_object().unwrap();
            let mut keys: BTreeSet<[u8; 32]> = changed.keys().map(|k| key(k).0).chain(dirty.iter().map(|k| k.0)).collect();
            // From a public server only what the metadata name is known (`by_meta`); that nothing else changed, the state's hash tells.
            let by_meta = l["by_meta"].as_bool().unwrap_or(false);
            let lists = [xrpl_ledger::ledger::keylet::skip_list_key(), crate::native_apply::skip_every_key(seq - 1)];
            if by_meta {
                lists.iter().for_each(|k| drop(keys.remove(&k.0)));
            }
            let mut wrong = false;
            for tx in &txs {
                let Some(why) = &tx.unwritten else { continue };
                wrong = true;
                if show > 0 {
                    said.push(format!("{net} #{seq} {} {}: {why}", tx.kind, &tx.hash[..12]));
                    show -= 1;
                }
            }
            for k in keys {
                let name = hex::encode_upper(k);
                let theirs = match changed.get(&name) {
                    Some(Value::Null) => None,
                    Some(v) => v.as_str().and_then(|v| hex::decode(v).ok()),
                    None => undo.get(&k).cloned().unwrap_or_else(|| state.state_map.lookup(&Hash256(k)).map(|b| b.to_vec())),
                };
                let ours = state.state_map.lookup(&Hash256(k)).map(|b| b.to_vec());
                let ours = match ours.as_deref() {
                    Some(b) if b.first() == Some(&b'{') => encode_leaf(b).map(Some),
                    other => Ok(other.map(<[u8]>::to_vec)),
                };
                if ours.as_ref().ok() != Some(&theirs) {
                    wrong = true;
                    let who = txs.iter().rposition(|t| t.touched.contains(&name)).or(txs.len().checked_sub(1));
                    let kind = who.map_or("(no transaction)", |i| &txs[i].kind);
                    let ported = who.is_none_or(|i| !blamed.contains(&i));
                    if show > 0 && ported && only.as_ref().is_none_or(|t| *t == kind) {
                        let why = match &ours {
                            Err(e) => format!("not written: {e}"),
                            Ok(o) => differences(o.as_deref(), theirs.as_deref()),
                        };
                        let by = who.map_or("", |i| &txs[i].hash[..12]);
                        said.push(format!("{net} #{seq} {kind} {by} {}: {why}", &name[..12]));
                        show -= 1;
                    }
                    if let Some(i) = who {
                        blamed.insert(i);
                    }
                }
                // The truth, for the next ledger.
                let _ = match theirs {
                    Some(b) => state.state_map.insert(Hash256(k), b).map(|_| ()),
                    None => state.state_map.delete(&Hash256(k)).map(|_| ()),
                };
            }
            if by_meta {
                for k in lists {
                    let ours = state.state_map.lookup(&k).filter(|b| b.first() == Some(&b'{')).and_then(|b| encode_leaf(b).ok());
                    if let Some(b) = ours {
                        let _ = state.state_map.insert(k, b);
                    }
                }
                if state.state_map.root_hash() != key(l["account_hash"].as_str().unwrap()) {
                    said.push(format!("{net} #{seq}: the state's hash is another"));
                    wrong = true;
                }
            }
            for (i, tx) in txs.iter().enumerate() {
                if !blamed.contains(&i) {
                    marks.entry(tx.kind.clone()).or_default().entries += 1;
                }
            }
            state.thaw_rules();
            ledgers += 1;
            same += usize::from(!wrong);
        }
    }
    Report { marks, ledgers, same, said, seen, sets, ordered }
}
