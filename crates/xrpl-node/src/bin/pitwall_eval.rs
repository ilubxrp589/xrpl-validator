//! pitwall_eval — Pitwall's `exec-response-v1` adapter for our engine.
//!
//! Reads one `fixture-v1` JSON on stdin, applies its transaction and writes `{"ter","meta_blob","post_state"}` on
//! stdout (pure JSON; every diagnostic goes to stderr). Exit 0 with an answer, 2 on an internal error (bad
//! fixture, an engine the build lacks).
//!
//!   pitwall_eval                    our NATIVE engine (xrpl-ledger transactors), as the native shadow applies
//!   pitwall_eval --engine libxrpl   the same fixture through libxrpl 3.4.1 (needs `--features ffi`; its binary
//!                                   metadata needs `--features ffi-meta` and the archive
//!                                   scripts/pitwall_shim_txmeta.sh makes)
//!   --quiet                         no stderr diagnostics
//!
//! Semantics: crates/xrpl-node/src/pitwall.rs.

use std::io::Read;

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let engine = args.iter().position(|a| a == "--engine").and_then(|i| args.get(i + 1)).map_or("native", String::as_str);
    let quiet = args.iter().any(|a| a == "--quiet");
    let mut input = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut input) {
        eprintln!("pitwall_eval: stdin: {e}");
        return 2;
    }
    let fixture: serde_json::Value = match serde_json::from_str(&input) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("pitwall_eval: fixture is not JSON: {e}");
            return 2;
        }
    };
    let f = match xrpl_node::pitwall::Fixture::parse(&fixture) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("pitwall_eval: {e}");
            return 2;
        }
    };
    let out = match engine {
        "native" => xrpl_node::pitwall::eval_native(&f),
        #[cfg(feature = "ffi")]
        "libxrpl" => xrpl_node::pitwall::eval_libxrpl(&f),
        #[cfg(not(feature = "ffi"))]
        "libxrpl" => Err("built without --features ffi: no libxrpl engine".to_string()),
        other => Err(format!("unknown engine {other} (native | libxrpl)")),
    };
    match out {
        Ok((resp, diag)) => {
            if !quiet {
                eprintln!("pitwall_eval[{engine}] {} tx {} -> {}", f.label, f.tx_hash(), resp.ter);
                for n in &diag.notes {
                    eprintln!("  note: {n}");
                }
                if !diag.misses.is_empty() {
                    eprintln!("  read and absent from pre_state: {}", diag.misses.join(" "));
                }
                if !diag.log.is_empty() {
                    eprintln!("  libxrpl log: {}", diag.log.chars().take(4000).collect::<String>());
                }
            }
            println!("{}", resp.to_json());
            0
        }
        Err(e) => {
            eprintln!("pitwall_eval[{engine}] {}: {e}", f.label);
            2
        }
    }
}
