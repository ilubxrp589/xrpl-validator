//! Feature `pq`: the exam. The engine applies 4,087 ledgers of XRPLF's code for AlphaNet (`vectors/alphanet_exam`: nine private networks
//! of 23 December 2026, and one server alone for what code may ask, `CO`, for vaults and loans, `VA`, loans in trouble, `LT`, and the same on
//! vaults of before, `LO`, for trades through every kind of pool and through books, `PO`, `PB`, and the same with tokens, `TK`, `TP`, `TQ`), and leaves every entry as that code left it, byte for byte; where code ran, it used the same fuel. `docs/post-quantum/alphanet-apply-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test alphanet_apply -- --nocapture
#![cfg(feature = "pq")]

use xrpl_node::alphanet_exam::sit;

#[test]
fn as_xrpld_left_them() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/alphanet_exam");
    let mut paths: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    paths.sort();
    let r = sit(&paths, None, 40);
    println!("{} of {} ledgers the same to the byte", r.same, r.ledgers);
    let bad = |(kind, m): (&String, &xrpl_node::alphanet_exam::Mark)| (m.code != m.all || m.entries != m.all).then(|| kind.clone());
    let bad: Vec<String> = r.marks.iter().filter_map(bad).collect();
    assert!(bad.is_empty() && r.same == r.ledgers, "{bad:?}\n{}", r.said.join("\n"));
    // Every ledger and every transaction was there to be sat for.
    assert_eq!((r.ledgers, r.marks.values().map(|m| m.all).sum::<usize>()), (4087, 6938));
}
