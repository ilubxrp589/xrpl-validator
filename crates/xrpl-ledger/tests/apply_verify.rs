//! XRP balances after real ledgers: ten saved Testnet ledgers (`saved/mod.rs`), each applied to the accounts its transactions
//! name. Every account that only XRP Payments and AccountSets touched ends with the balance the ledger's metadata gives.
//!
//! Until 2026-12-23 this read one Testnet ledger live (gone since a reset), and compared no balance: it looked for the
//! accounts by reading their base58 address as hex, and passed over every one it could not read.
//!
//!   cargo test -p xrpl-ledger --test apply_verify -- --nocapture

use std::collections::BTreeMap;

use serde_json::Value;
use xrpl_ledger::ledger::apply::apply_transaction_set;
use xrpl_ledger::ledger::keylet;

mod saved;
use saved::{account_id, Saved, FIRST, LAST};

/// A Payment of XRP and nothing else, or an AccountSet: the minimal state holds all it needs.
fn needs_accounts_only(tx: &Value) -> bool {
    match tx["TransactionType"].as_str() {
        Some("AccountSet") => true,
        Some("Payment") => {
            let amount = tx.get("Amount").or_else(|| tx.get("DeliverMax"));
            amount.is_some_and(Value::is_string) && tx.get("SendMax").is_none() && tx.get("Paths").is_none()
        }
        _ => false,
    }
}

#[test]
fn xrp_balances_after_real_ledgers() {
    let saved = Saved::load();
    let (mut compared, mut created) = (0, 0);
    for seq in FIRST + 1..=LAST {
        // Each account root the ledger wrote: its last balance, and whether only such transactions wrote it.
        let mut after: BTreeMap<String, (String, bool)> = BTreeMap::new();
        for tx in saved.transactions(seq) {
            for node in tx["metaData"]["AffectedNodes"].as_array().expect("AffectedNodes") {
                let (kind, node) = node.as_object().and_then(|o| o.iter().next()).expect("a node");
                let fields = if kind == "CreatedNode" { &node["NewFields"] } else { &node["FinalFields"] };
                let (Some("AccountRoot"), Some(who), Some(balance)) =
                    (node["LedgerEntryType"].as_str(), fields["Account"].as_str(), fields["Balance"].as_str())
                else {
                    continue;
                };
                created += usize::from(kind == "CreatedNode");
                let e = after.entry(who.to_string()).or_insert((String::new(), true));
                e.0 = balance.to_string();
                e.1 &= needs_accounts_only(tx);
            }
        }
        let (state, _) =
            apply_transaction_set(&saved.state_before(seq), saved.for_the_engine(seq), saved.close_time(seq), 10).unwrap();
        assert_eq!(state.header.sequence, seq);
        for (who, (balance, _)) in after.iter().filter(|(_, (_, plain))| *plain) {
            let entry = state.state_map.lookup(&keylet::account_root_key(&account_id(who)));
            let entry = entry.unwrap_or_else(|| panic!("ledger {seq}: {who} is in our state"));
            let ours: Value = serde_json::from_slice(entry).expect("JSON");
            assert_eq!(ours["Balance"].as_str(), Some(balance.as_str()), "ledger {seq}: {who}");
            compared += 1;
        }
    }
    println!("{compared} balances compared, {created} accounts created");
    assert!(compared >= 30, "only {compared} balances were compared");
}
