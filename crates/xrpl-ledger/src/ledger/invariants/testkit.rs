//! Test support for the invariant checks: a ledger to read, and one check run over hand-made changes.

use std::collections::HashMap;

use serde_json::{json, Value};
use xrpl_core::types::Hash256;

use super::{feature_id, Change, Ctx, Invariant, View};
use crate::ledger::header::LedgerHeader;
use crate::ledger::keylet;
use crate::ledger::state::LedgerState;
use crate::ledger::transactor::TxFields;

/// The close time the test ledger's parent closed at.
pub const NOW: u32 = 800_000_000;

/// An empty ledger (sequence 100) with these amendments enabled, by rippled name ("fixAMMv1_1", "MPTokensV1").
pub fn state_with(amendments: &[&str]) -> LedgerState {
    let mut state = LedgerState::new_unverified(LedgerHeader {
        sequence: 100,
        total_coins: 100_000_000_000_000_000,
        parent_hash: Hash256([0x77; 32]),
        transaction_hash: Hash256([0; 32]),
        account_hash: Hash256([0; 32]),
        parent_close_time: NOW,
        close_time: NOW,
        close_time_resolution: 10,
        close_flags: 0,
    });
    let ids: Vec<String> = amendments.iter().map(|n| feature_id(n)).collect();
    put(&mut state, keylet::amendments_key(), &json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": ids}));
    state
}

/// Write an object into the test ledger.
pub fn put(state: &mut LedgerState, key: Hash256, v: &Value) {
    state.state_map.insert(key, serde_json::to_vec(v).expect("json")).expect("insert");
}

/// A transaction from its JSON (accounts as 40-char hex or r-addresses).
pub fn tx(v: Value) -> TxFields {
    TxFields::from_json(&v).expect("tx json")
}

/// One touched object: (key, before, after, is_delete). For a delete, `after` is the object at its deletion.
pub type Touch = (Hash256, Option<Value>, Option<Value>, bool);

/// Run check `I` alone over `touches`, on `state`, as transaction `t` with `result` and `fee_drops`.
pub fn run<I: Invariant>(state: &LedgerState, touches: &[Touch], t: &TxFields, result: &str, fee_drops: u64) -> Result<(), String> {
    let mut overlay: HashMap<Hash256, Option<Value>> = HashMap::new();
    for (k, _, after, del) in touches {
        overlay.insert(*k, if *del { None } else { after.clone() });
    }
    let view = View::new(state, &overlay);
    let cx = Ctx { tx: t, result, fee_drops, ledger_seq: 101, parent_close_time: Some(NOW), view: &view };
    let mut check = I::default();
    for (k, before, after, del) in touches {
        check.visit(&Change { key: k, is_delete: *del, before: before.as_ref(), after: after.as_ref() });
    }
    check.finalize(&cx)
}
