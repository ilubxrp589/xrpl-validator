//! Feature `pq`: the engine sits the exam (`xrpl_node::alphanet_exam`) and shows its marks.
//!
//!   alphanet_exam <chain.json.gz …> [--type T] [--show N] [--seen]
//!   alphanet_exam <chain.json.gz …> --from-sets [--show N]      also: does the engine find each ledger's order itself?
//!   alphanet_exam <chain.json.gz> --ledger N      only that ledger's transactions, with their results, to read
//!
//! Exit 0: every ledger is the same to the byte.

use xrpl_node::alphanet_exam::{read_ledger, sit, sit_from_sets, Mark};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let after = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let paths: Vec<std::path::PathBuf> = args.iter().filter(|a| a.ends_with(".gz")).map(Into::into).collect();
    // Lab builds only: `<recover hex>,<migrate hex>`, the program IDs of a server whose provers we built ourselves.
    #[cfg(feature = "lab-image-ids")]
    if let Some((recover, migrate)) = after("--lab-image-ids").as_deref().and_then(|v| v.split_once(',')) {
        let id = |h: &str| hex::decode(h).ok().and_then(|b| <[u8; 32]>::try_from(b).ok());
        xrpl_node::mempool::set_lab_image_ids(id(recover), id(migrate));
    }
    if let Some(n) = after("--ledger").and_then(|n| n.parse().ok()) {
        paths.iter().flat_map(|p| read_ledger(p, n)).for_each(|t| println!("{t}"));
        return;
    }
    let show = after("--show").and_then(|n| n.parse().ok()).unwrap_or(40);
    let from_sets = args.iter().any(|a| a == "--from-sets");
    let r = if from_sets { sit_from_sets(&paths, show) } else { sit(&paths, after("--type"), show) };
    r.said.iter().for_each(|s| println!("{s}"));
    println!("\n{:<28}{:>6}{:>10}{:>12}{:>10}", "type", "all", "code ok", "entries ok", "no code");
    let mut total = Mark::default();
    for (kind, m) in &r.marks {
        println!("{kind:<28}{:>6}{:>10}{:>12}{:>10}{}", m.all, m.code, m.entries, m.no_code, if m.entries == m.all { "" } else { "  <" });
        total = Mark { all: total.all + m.all, code: total.code + m.code, entries: total.entries + m.entries, no_code: total.no_code + m.no_code };
    }
    println!("{:<28}{:>6}{:>10}{:>12}{:>10}", "ALL", total.all, total.code, total.entries, total.no_code);
    println!("{} of {} ledgers the same to the byte", r.same, r.ledgers);
    if from_sets {
        println!("{} of {} ledgers with transactions: their order and results found from the set alone", r.ordered, r.sets);
    }
    if args.iter().any(|a| a == "--seen") {
        r.seen.iter().for_each(|(what, n)| println!("seen {what} {n}"));
    }
    std::process::exit(i32::from(r.same != r.ledgers));
}
