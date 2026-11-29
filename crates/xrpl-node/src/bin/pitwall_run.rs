//! pitwall_run — our own runner over Pitwall fixtures (replaces Pitwall's `verify` / `matrix`, which we do not run).
//!
//! For every fixture, for every engine asked for, it runs the adapter exactly as Pitwall's `--exec` would (one
//! process per fixture, the fixture on stdin, the answer on stdout) and judges the answer against the fixture:
//! the result code, the metadata byte for byte (a field-level diff of the two decoded blobs when they differ), and
//! every key of `expected_post_state` (a field-level diff per object). The fixtures are data: parsed, never run.
//!
//!   pitwall_run [--adapter PATH] [--engines native,libxrpl] [--inventory] [--md OUT.md] [--json OUT.json] FIXTURE|DIR...
//!
//! `--adapter` defaults to the `pitwall_eval` next to this binary. `--inventory` also prints each fixture's
//! transaction, pre-state objects and expected AffectedNodes.
//!
//! `--strip NAME,NAME` is the mainnet arm: those amendments are deleted from every fixture's `enabled_amendments`
//! before it goes to the adapter (e.g. `fixCleanup3_5_0,Sponsor,DynamicMPT,ConfidentialTransfer`, what devnet runs
//! and mainnet / rippled 3.4.1 does not). The network's expectations no longer apply then, so each engine's answer
//! is also held against the FIRST engine's (`cross:` lines): libxrpl 3.4.1 as the oracle for our engine on the rules
//! mainnet would run.
//!
//! Exit 0 when every answer matches, 1 otherwise, 2 on a setup error.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use xrpl_node::pitwall::{amendment_name, judge, Fixture, Response, Verdict};

fn main() {
    std::process::exit(run());
}

fn collect(p: &Path, out: &mut Vec<PathBuf>) {
    if p.is_dir() {
        let mut v: Vec<PathBuf> = std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect();
        v.sort();
        for q in v {
            collect(&q, out);
        }
    } else if p.extension().is_some_and(|x| x == "json") {
        out.push(p.to_path_buf());
    }
}

struct Leg {
    engine: String,
    resp: Option<Response>,
    verdict: Option<Verdict>,
    ter: String,
    error: Option<String>,
    stderr: String,
}

fn run_adapter(adapter: &Path, engine: &str, fixture_text: &str, f: &Fixture) -> Leg {
    let mut leg = Leg { engine: engine.to_string(), resp: None, verdict: None, ter: String::new(), error: None, stderr: String::new() };
    let child = Command::new(adapter)
        .args(["--engine", engine])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            leg.error = Some(format!("spawn {}: {e}", adapter.display()));
            return leg;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(fixture_text.as_bytes());
    }
    let out = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            leg.error = Some(format!("wait: {e}"));
            return leg;
        }
    };
    leg.stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        leg.error = Some(format!("adapter exit {}", out.status));
        return leg;
    }
    let resp = serde_json::from_slice::<Value>(&out.stdout)
        .map_err(|e| format!("stdout is not pure JSON: {e}"))
        .and_then(|v| Response::from_json(&v));
    match resp {
        Ok(r) => {
            // The contract: post_state answers exactly the keys expected_post_state lists.
            let asked: Vec<&String> = f.expected_post.keys().collect();
            let given: Vec<&String> = r.post_state.keys().collect();
            if asked != given {
                leg.error = Some(format!("post_state keys {} given, {} asked", given.len(), asked.len()));
            }
            leg.ter = r.ter.clone();
            leg.verdict = Some(judge(f, &r));
            leg.resp = Some(r);
        }
        Err(e) => leg.error = Some(e),
    }
    leg
}

fn cell(leg: &Leg) -> String {
    match (&leg.verdict, &leg.error) {
        (_, Some(e)) if leg.verdict.is_none() => format!("ERROR ({e})"),
        (Some(v), _) => format!(
            "{} {} / meta {} / post {}/{}",
            leg.ter,
            if v.ter_ok { "ok" } else { "DIFF" },
            if v.meta_ok { "ok" } else { "DIFF" },
            v.post.0,
            v.post.1
        ),
        _ => "?".into(),
    }
}

fn decode(b: &[u8]) -> Value {
    xrpl_core::codec::decode::decode_transaction_binary(b).unwrap_or(Value::Null)
}

fn inventory(f: &Fixture) {
    let tx = decode(&f.tx_blob);
    println!("  tx {} {}", f.tx_hash(), tx);
    for (k, b) in &f.pre_state {
        let j = decode(b);
        println!("  pre {} {}", hex::encode_upper(k), j["LedgerEntryType"].as_str().unwrap_or("?"));
    }
    let meta = decode(&f.expected_meta);
    for n in meta["AffectedNodes"].as_array().into_iter().flatten() {
        if let Some((kind, body)) = n.as_object().and_then(|o| o.iter().next()) {
            let li = body["LedgerIndex"].as_str().unwrap_or("");
            let in_pre = hex::decode(li).ok().and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok()).is_some_and(|k| f.pre_state.contains_key(&k));
            let in_post = f.expected_post.keys().any(|k| k.eq_ignore_ascii_case(li));
            println!(
                "  meta {kind} {} {li} pre={} post={}",
                body["LedgerEntryType"].as_str().unwrap_or("?"),
                if in_pre { "y" } else { "n" },
                if in_post { "y" } else { "n" }
            );
        }
    }
    let top: Vec<String> = meta.as_object().map(|o| o.keys().filter(|k| *k != "AffectedNodes").map(|k| format!("{k}={}", o[k])).collect()).unwrap_or_default();
    println!("  meta fields {}", top.join(" "));
    let names: Vec<String> = f.enabled_amendments.iter().map(|a| amendment_name(a).map_or_else(|| a[..12].to_string(), str::to_string)).collect();
    println!("  amendments ({}): {}", names.len(), names.join(","));
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let mut adapter: Option<PathBuf> = None;
    let mut engines: Vec<String> = vec!["native".into()];
    let mut md: Option<String> = None;
    let mut json_out: Option<String> = None;
    let mut inv = false;
    let mut strip: Vec<String> = Vec::new();
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--adapter" => {
                i += 1;
                adapter = args.get(i).map(PathBuf::from);
            }
            "--engines" => {
                i += 1;
                engines = args.get(i).map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
            }
            "--md" => {
                i += 1;
                md = args.get(i).cloned();
            }
            "--json" => {
                i += 1;
                json_out = args.get(i).cloned();
            }
            "--inventory" => inv = true,
            "--strip" => {
                i += 1;
                strip = args.get(i).map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
            }
            p => collect(Path::new(p), &mut inputs),
        }
        i += 1;
    }
    let adapter = adapter.unwrap_or_else(|| std::env::current_exe().unwrap().with_file_name("pitwall_eval"));
    if inputs.is_empty() {
        eprintln!("usage: pitwall_run [--adapter PATH] [--engines native,libxrpl] [--inventory] [--md OUT] [--json OUT] FIXTURE|DIR...");
        return 2;
    }
    let mut rows: Vec<(String, String, Vec<Leg>)> = Vec::new();
    let mut cross: Vec<(String, bool)> = Vec::new();
    let mut all_ok = true;
    for path in &inputs {
        let mut text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("{}: {e}", path.display());
                return 2;
            }
        };
        if !strip.is_empty() {
            let ids: Vec<String> = strip.iter().map(|n| xrpl_node::pitwall::amendment_id(n)).collect();
            let mut v: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("{}: {e}", path.display());
                    return 2;
                }
            };
            if let Some(a) = v["enabled_amendments"].as_array_mut() {
                a.retain(|x| !x.as_str().is_some_and(|s| ids.iter().any(|i| i.eq_ignore_ascii_case(s))));
            }
            text = v.to_string();
        }
        let f = match serde_json::from_str::<Value>(&text).map_err(|e| e.to_string()).and_then(|v| Fixture::parse(&v)) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("{}: {e}", path.display());
                return 2;
            }
        };
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        println!("=== {name}  ({}, ledger {}, tx_index {}, expected {})", f.label, f.ledger_seq, f.tx_index, f.expected_ter);
        if inv {
            inventory(&f);
        }
        let mut legs = Vec::new();
        for e in &engines {
            let leg = run_adapter(&adapter, e, &text, &f);
            println!("  [{e}] {}", cell(&leg));
            if let Some(err) = &leg.error {
                println!("    error: {err}");
            }
            if let Some(v) = &leg.verdict {
                for d in &v.details {
                    println!("    {d}");
                }
                all_ok &= v.all_ok() && leg.error.is_none();
            } else {
                all_ok = false;
            }
            for l in leg.stderr.lines().skip(1) {
                println!("    stderr: {l}");
            }
            legs.push(leg);
        }
        if !strip.is_empty() {
            if let Some(first) = legs.first().and_then(|l| l.resp.clone()) {
                for l in legs.iter().skip(1) {
                    let Some(r) = &l.resp else { continue };
                    // The first engine's answer as the expectation.
                    let mut as_expected = f.clone();
                    as_expected.expected_ter = first.ter.clone();
                    as_expected.expected_meta = first.meta_blob.clone();
                    as_expected.expected_post = first.post_state.clone();
                    let v = judge(&as_expected, r);
                    println!("  cross [{}] vs [{}]: {}", l.engine, legs[0].engine, if v.all_ok() { "SAME".to_string() } else { format!("DIFFER ({} details)", v.details.len()) });
                    for d in &v.details {
                        println!("    cross: {d}");
                    }
                    cross.push((name.clone(), v.all_ok()));
                }
            }
        }
        rows.push((name, f.expected_ter.clone(), legs));
    }
    let mut table = String::new();
    table.push_str(&format!("| fixture | expected TER | {} |\n", engines.join(" | ")));
    table.push_str(&format!("|---|---|{}\n", "---|".repeat(engines.len())));
    for (name, ter, legs) in &rows {
        let cells: Vec<String> = legs.iter().map(cell).collect();
        table.push_str(&format!("| {name} | {ter} | {} |\n", cells.join(" | ")));
    }
    println!("\n{table}");
    let tally = |e: &str| {
        let ls: Vec<&Leg> = rows.iter().flat_map(|r| r.2.iter()).filter(|l| l.engine == e).collect();
        let n = ls.len();
        let c = |p: &dyn Fn(&Verdict) -> bool| ls.iter().filter(|l| l.verdict.as_ref().is_some_and(p)).count();
        format!(
            "{e}: TER {}/{n}, meta {}/{n}, post {}/{n}, all three {}/{n}",
            c(&|v| v.ter_ok),
            c(&|v| v.meta_ok),
            c(&|v| v.post_ok()),
            c(&|v| v.all_ok())
        )
    };
    for e in &engines {
        println!("{}", tally(e));
    }
    if !strip.is_empty() {
        println!("stripped: {}", strip.join(","));
        println!("cross: {}/{} answers the same as [{}]", cross.iter().filter(|c| c.1).count(), cross.len(), engines[0]);
        for (n, ok) in &cross {
            if !ok {
                println!("  cross DIFFER: {n}");
            }
        }
    }
    if let Some(p) = md {
        let _ = std::fs::write(p, &table);
    }
    if let Some(p) = json_out {
        let rows_json: Vec<Value> = rows
            .iter()
            .map(|(name, ter, legs)| {
                json!({"fixture": name, "expected_ter": ter, "legs": legs.iter().map(|l| json!({
                    "engine": l.engine, "ter": l.ter, "error": l.error,
                    "ter_ok": l.verdict.as_ref().map(|v| v.ter_ok), "meta_ok": l.verdict.as_ref().map(|v| v.meta_ok),
                    "post": l.verdict.as_ref().map(|v| [v.post.0, v.post.1]),
                    "details": l.verdict.as_ref().map(|v| v.details.clone()).unwrap_or_default(),
                    "stderr": l.stderr,
                })).collect::<Vec<_>>()})
            })
            .collect();
        let _ = std::fs::write(p, serde_json::to_string_pretty(&rows_json).unwrap());
    }
    i32::from(!all_ok)
}
