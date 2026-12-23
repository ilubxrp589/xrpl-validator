//! The XRP a ledger destroys: ten saved Testnet ledgers in a row (`saved/mod.rs`), each applied to the accounts its transactions
//! name, end with the total the ledger has. A transaction the engine calls malformed pays no fee, so it shows here.
//!
//! The state holds account roots only, so a transaction that needs more (an offer, a trust line) may get another result code;
//! it pays its fee all the same. The codes are printed, not compared.
//!
//!   cargo test -p xrpl-ledger --test validate_consecutive -- --nocapture

use xrpl_ledger::ledger::apply::apply_transaction_set;

mod saved;
use saved::{Saved, FIRST, LAST};

#[test]
fn ten_ledgers_in_a_row_destroy_the_same_xrp() {
    let saved = Saved::load();
    let (mut bad, mut n) = (Vec::new(), 0);
    for seq in FIRST + 1..=LAST {
        let txs = saved.for_the_engine(seq);
        n += txs.len();
        let kinds: Vec<String> = txs.iter().map(|(_, t)| t.tx_type.clone()).collect();
        let (state, results) = apply_transaction_set(&saved.state_before(seq), txs, saved.close_time(seq), 10).unwrap();
        let row: Vec<String> = kinds.iter().zip(&results).map(|(k, r)| format!("{k} {}", r.result.code_str())).collect();
        println!("ledger {seq}: {}", row.join(", "));
        let (ours, theirs) = (state.header.total_coins, saved.total_coins(seq));
        if ours != theirs {
            bad.push(format!("ledger {seq}: {ours} drops, Testnet {theirs}: {}", row.join(", ")));
        }
    }
    assert_eq!(n, 34, "every transaction of the ten ledgers");
    assert!(bad.is_empty(), "{} of 10 differ:\n{}", bad.len(), bad.join("\n"));
}
