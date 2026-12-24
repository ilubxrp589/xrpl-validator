//! Feature `pq`: the engine sits the exam (`xrpl_node::alphanet_exam`) and shows its marks.
//!
//!   alphanet_exam <chain.json.gz …> [--type T] [--show N] [--seen]
//!
//! Exit 0: every ledger is the same to the byte.

use xrpl_node::alphanet_exam::{sit, Mark};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let after = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let paths: Vec<_> = args.iter().filter(|a| a.ends_with(".gz")).map(Into::into).collect();
    let r = sit(&paths, after("--type"), after("--show").and_then(|n| n.parse().ok()).unwrap_or(40));
    r.said.iter().for_each(|s| println!("{s}"));
    println!("\n{:<28}{:>6}{:>10}{:>12}{:>10}", "type", "all", "code ok", "entries ok", "no code");
    let mut total = Mark::default();
    for (kind, m) in &r.marks {
        println!("{kind:<28}{:>6}{:>10}{:>12}{:>10}{}", m.all, m.code, m.entries, m.no_code, if m.entries == m.all { "" } else { "  <" });
        total = Mark { all: total.all + m.all, code: total.code + m.code, entries: total.entries + m.entries, no_code: total.no_code + m.no_code };
    }
    println!("{:<28}{:>6}{:>10}{:>12}{:>10}", "ALL", total.all, total.code, total.entries, total.no_code);
    println!("{} of {} ledgers the same to the byte", r.same, r.ledgers);
    if args.iter().any(|a| a == "--seen") {
        r.seen.iter().for_each(|(what, n)| println!("seen {what} {n}"));
    }
    std::process::exit(i32::from(r.same != r.ledgers));
}
