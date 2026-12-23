//! Eleven XRPL Testnet ledgers, 730384 to 730394, saved on 2026-12-23 (`tests/data/testnet/`, which says how): each one's
//! total and transactions with their metadata, and the accounts those name as the ledger before held them.
//!
//! The tests that use them read Testnet live until then. One asked for a ledger that Testnet's reset removed; the other
//! replayed whatever ten ledgers were the newest, so its answer changed with the hour: these ten hold two CheckCreates, which
//! it failed on because it wrote only a Payment's Destination the way the engine reads it.

use serde_json::Value;
use xrpl_core::types::Hash256;
use xrpl_ledger::ledger::header::LedgerHeader;
use xrpl_ledger::ledger::keylet;
use xrpl_ledger::ledger::state::LedgerState;
use xrpl_ledger::ledger::transactor::TxFields;

pub const FIRST: u32 = 730_384;
pub const LAST: u32 = 730_394;

pub struct Saved(Value);

impl Saved {
    pub fn load() -> Self {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/testnet/testnet_730384_730394.json");
        Saved(serde_json::from_str(&std::fs::read_to_string(path).expect("the saved ledgers")).expect("JSON"))
    }

    pub fn ledger(&self, seq: u32) -> &Value {
        &self.0["ledgers"][seq.to_string()]
    }

    pub fn total_coins(&self, seq: u32) -> u64 {
        self.ledger(seq)["total_coins"].as_str().expect("total_coins").parse().expect("drops")
    }

    pub fn close_time(&self, seq: u32) -> u32 {
        self.ledger(seq)["close_time"].as_u64().expect("close_time") as u32
    }

    /// The ledger's transactions in the order it applied them (`metaData.TransactionIndex`; the RPC gives hash order).
    pub fn transactions(&self, seq: u32) -> Vec<&Value> {
        let mut txs: Vec<&Value> = self.ledger(seq)["transactions"].as_array().expect("transactions").iter().collect();
        txs.sort_by_key(|t| t["metaData"]["TransactionIndex"].as_u64().expect("its index"));
        txs
    }

    /// The transactions as the engine takes them, by its own reader (`TxFields::from_json`).
    pub fn for_the_engine(&self, seq: u32) -> Vec<(Hash256, TxFields)> {
        self.transactions(seq)
            .into_iter()
            .map(|t| {
                let hash = Hash256::from_hex(t["hash"].as_str().expect("its ID")).expect("hex");
                (hash, TxFields::from_json(t).expect("a transaction the engine reads"))
            })
            .collect()
    }

    /// Ledger `seq` − 1 with the accounts that `seq`'s transactions name, and nothing else.
    pub fn state_before(&self, seq: u32) -> LedgerState {
        let before = seq - 1;
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: before,
            total_coins: self.total_coins(before),
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: self.close_time(before),
            close_time: self.close_time(before),
            close_time_resolution: 10,
            close_flags: 0,
        });
        for (name, held) in self.0["accounts"].as_object().expect("accounts") {
            let (address, at) = name.split_once('@').expect("address@ledger");
            if at != before.to_string() || held.is_null() {
                continue;
            }
            let id = account_id(address);
            let mut root = held.clone();
            root["LedgerEntryType"] = "AccountRoot".into();
            root["Account"] = hex::encode(id).into();
            let _ = state.state_map.insert(keylet::account_root_key(&id), serde_json::to_vec(&root).expect("JSON"));
        }
        state
    }
}

/// An address's account ID, by the engine's own reader.
pub fn account_id(address: &str) -> [u8; 20] {
    let tx = serde_json::json!({"Account": address, "TransactionType": "AccountSet"});
    TxFields::from_json(&tx).expect("an address").account
}
