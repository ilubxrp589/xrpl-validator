//! Ledger close — apply a set of transactions to produce a new ledger.
//!
//! Takes the current LedgerState and a list of transactions,
//! applies them in canonical order, and returns the new LedgerState.
//!
//! # DEAD CODE WARNING
//!
//! This module is **not called** by the live validator. Production transaction
//! application is delegated to rippled's C++ engine via FFI — see
//! `crates/xrpl-ffi/src/lib.rs` and `crates/xrpl-node/src/ffi_engine.rs`.
//!
//! This code is retained as a reference implementation / learning artifact.
//! Tests in this module prove the code works in isolation; they do NOT prove
//! the validator is correct.
//!
//! If you are adding a new amendment or tx type: add it to the FFI path,
//! not here. See `ffi/ARCHITECTURE.md` for the architectural decision record.

use xrpl_core::types::Hash256;

use super::header::LedgerHeader;
use super::sandbox::{apply_modifications, Sandbox, SandboxEntry};
use super::state::LedgerState;
use std::collections::HashMap;
use super::transactor::{apply_common, TxFields, TxResult};
use crate::tx::dispatch::get_transactor;
use crate::LedgerError;

/// Result of applying a single transaction.
#[derive(Debug)]
pub struct AppliedTx {
    pub tx_hash: Hash256,
    pub result: TxResult,
    pub fee: u64,
}

/// What a claimed failure of doApply leaves of its writes over `snapshot` (the common changes): nothing, but for tecEXPIRED's
/// erasures ([`settle_expired`]), tecKILLED's (an OfferCreate restores by itself what does not stay, and a thousand dead offers go) and, on AlphaNet, the data
/// that an escrow's code wrote before it refused (`modifyWasmDataFields`).
pub fn settle(sandbox: &mut Sandbox, snapshot: HashMap<Hash256, SandboxEntry>, result: TxResult) {
    match result {
        TxResult::Expired => settle_expired(sandbox, snapshot),
        TxResult::Killed => super::post_apply::settle_killed(sandbox, snapshot),
        TxResult::Incomplete => {} // AMMDelete has kept only what goes
        TxResult::Own(crate::tx::alphanet::REJECTED) => {
            let json = |b: &[u8]| serde_json::from_slice::<serde_json::Value>(b).ok();
            let written: Vec<_> = sandbox.modifications().iter().filter_map(|(k, e)| match e {
                SandboxEntry::Modified(b) => json(b).filter(|v| v["LedgerEntryType"] == "Escrow").and_then(|v| Some((*k, v.get("Data")?.clone()))),
                _ => None,
            }).collect();
            sandbox.restore_snapshot(snapshot);
            for (k, data) in written {
                if let Some(mut escrow) = sandbox.read(&k).as_deref().and_then(json) {
                    escrow["Data"] = data;
                    sandbox.write(k, serde_json::to_vec(&escrow).unwrap_or_default());
                }
            }
        }
        _ => sandbox.restore_snapshot(snapshot),
    }
}

/// A tecEXPIRED keeps its erasures. rippled's tec reset discards doApply's
/// writes and then RE-APPLIES the deletions it harvested from the discarded
/// view — for tecEXPIRED the ltNFTOKEN_OFFER and ltCREDENTIAL objects
/// (Transactor.cpp `processPersistentChanges`, rippled 3.3.0: `typesForResult`
/// → removeExpiredNFTokenOffers / removeExpiredCredentials). Finding 245
/// (NFTokenAcceptOffer deletes each expired named offer, then tecEXPIRED) and
/// CredentialAccept's expired delete both rest on it.
///
/// The same settlement from the other side: roll `do_apply` back to
/// `snapshot` EXCEPT the part of its delta that an erasure of those two types
/// produces — the deleted object itself, the directory pages it was unlinked
/// from (modified, or deleted when emptied) and an AccountRoot whose
/// OwnerCount is the ONLY field that moved. Anything else a transactor wrote
/// before returning Expired is discarded, exactly as rippled's reset discards
/// it — so a transactor must not write ahead of that verdict (PayChannelCreate
/// judged CancelAfter after its debit until finding 245 moved it).
pub fn settle_expired(sandbox: &mut Sandbox, mut snapshot: HashMap<Hash256, SandboxEntry>) {
    let entry_type = |bytes: &[u8]| -> Option<String> {
        serde_json::from_slice::<serde_json::Value>(bytes)
            .ok()
            .and_then(|v| v.get("LedgerEntryType").and_then(|t| t.as_str()).map(str::to_string))
    };
    let mods = sandbox.modifications().clone();
    // AlphaNet's Options: an offer that expires is settled again after the reset (`removeExpiredOptionOffers`), all of it.
    let settled = |(key, entry): (&Hash256, &SandboxEntry)| {
        matches!(entry, SandboxEntry::Deleted) && sandbox.read_base(key).as_deref().and_then(entry_type).as_deref() == Some("OptionOffer")
    };
    if mods.iter().any(settled) {
        return;
    }
    for (key, entry) in mods {
        // Only do_apply's own delta is judged; what apply_common wrote stands.
        let unchanged = match (&entry, snapshot.get(&key)) {
            (SandboxEntry::Deleted, Some(SandboxEntry::Deleted)) => true,
            (SandboxEntry::Created(a), Some(SandboxEntry::Created(b)))
            | (SandboxEntry::Modified(a), Some(SandboxEntry::Modified(b))) => a == b,
            _ => false,
        };
        if unchanged {
            continue;
        }
        // The image do_apply started from: the snapshot's, else the base ledger's.
        let before: Option<Vec<u8>> = match snapshot.get(&key) {
            Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => Some(b.clone()),
            Some(SandboxEntry::Deleted) => None,
            // Decoded (`read_base`): under state_replay's binary leaves a raw lookup parsed as no type at all.
            None => sandbox.read_base(&key),
        };
        let before_type = before.as_deref().and_then(entry_type);
        let keep = match (&entry, before_type.as_deref()) {
            (SandboxEntry::Deleted, Some("NFTokenOffer" | "Credential" | "DirectoryNode")) => true,
            // Also one that an earlier transaction of the same Batch created (finding 484).
            (SandboxEntry::Modified(_) | SandboxEntry::Created(_), Some("DirectoryNode")) => true,
            (SandboxEntry::Modified(after), Some("AccountRoot")) => {
                if let Some(root) = owner_count_moved(before.as_deref().unwrap_or(&[]), after) {
                    snapshot.insert(key, SandboxEntry::Modified(root));
                }
                false
            }
            _ => false,
        };
        if keep {
            snapshot.insert(key, entry);
        }
    }
    sandbox.restore_snapshot(snapshot);
}

/// The AccountRoot as it was, with the owner counts it has now (its own, and those of who pays for what: AlphaNet, `Sponsor`), when nothing else of
/// it moved but the id that a transaction stamps ahead of its doApply (AccountTxnID; finding 452): that goes with the rest.
fn owner_count_moved(before: &[u8], after: &[u8]) -> Option<Vec<u8>> {
    let mut was: serde_json::Value = serde_json::from_slice(before).ok()?;
    let mut now: serde_json::Value = serde_json::from_slice(after).ok()?;
    let (was, now) = (was.as_object_mut()?, now.as_object_mut()?);
    let id = was.get("AccountTxnID").cloned();
    let counts = ["OwnerCount", "SponsoredOwnerCount", "SponsoringOwnerCount"].map(|c| (c, was.remove(c), now.remove(c)));
    if counts.iter().all(|(_, was, now)| was == now) {
        return None;
    }
    if let (Some(id), Some(stamped)) = (id, now.get_mut("AccountTxnID")) {
        *stamped = id;
    }
    if was != now {
        return None;
    }
    for (count, _, now) in counts {
        if let Some(now) = now {
            was.insert(count.into(), now);
        }
    }
    serde_json::to_vec(was).ok()
}

/// Apply a transaction set to produce a new ledger state.
///
/// Steps:
/// 1. Sort transactions in canonical order (handled by caller or here)
/// 2. For each transaction: preflight → preclaim → apply_common → do_apply
/// 3. If success: commit sandbox changes
/// 4. If failure (tec): still deduct fee, discard other changes
/// 5. If failure (tem/tef): discard entirely
/// 6. Sum all fees → subtract from total_coins
/// 7. Build new LedgerHeader
pub fn apply_transaction_set(
    current: &LedgerState,
    transactions: Vec<(Hash256, TxFields)>,
    close_time: u32,
    close_time_resolution: u8,
) -> Result<(LedgerState, Vec<AppliedTx>), LedgerError> {
    // Clone the state so we can mutate it
    let mut new_state = current.clone();
    let mut results = Vec::with_capacity(transactions.len());
    let mut total_fees: u64 = 0;

    for (tx_hash, tx) in &transactions {
        // Number's mantissa scale for this transaction, from the ledger's
        // amendments (rippled's CurrentTransactionRulesGuard).
        let _number_scale = super::amendments::number_scale_guard(&Sandbox::new(&new_state));
        // Dispatch to the correct transactor
        let transactor = match get_transactor(&tx.tx_type) {
            Some(t) => t,
            None => {
                // Unsupported tx type — deduct fee but skip apply
                let (fee_result, charged) = {
                    let mut sandbox = Sandbox::new(&new_state);
                    let charged = super::transactor::fee_charged(tx, &sandbox);
                    let r = apply_common(tx, &mut sandbox);
                    if r.is_success() {
                        let mods = sandbox.into_modifications();
                        apply_modifications(&mut new_state, mods)?;
                        total_fees += charged;
                    } else {
                        sandbox.discard();
                    }
                    (r, charged)
                };
                results.push(AppliedTx {
                    tx_hash: *tx_hash,
                    result: if fee_result.is_success() {
                        TxResult::Unsupported
                    } else {
                        fee_result
                    },
                    fee: if fee_result.is_success() { charged } else { 0 },
                });
                continue;
            }
        };

        // Phase 1: Preflight (no state; the ledger's rules only)
        // fixCleanup3_5_0's common preflight1 checks join the type's own here (ledger::preflight).
        let preflight = super::preflight::run_preflight(&*transactor, tx, &Sandbox::new(&new_state));
        if !preflight.is_success() {
            if preflight.is_claimed() {
                // Claimed preflight failure (e.g. Unsupported IOU) — deduct fee
                let mut sandbox = Sandbox::new(&new_state);
                let charged = super::transactor::fee_charged(tx, &sandbox);
                let common = apply_common(tx, &mut sandbox);
                if common.is_success() {
                    let mods = sandbox.into_modifications();
                    apply_modifications(&mut new_state, mods)?;
                    total_fees += charged;
                    results.push(AppliedTx {
                        tx_hash: *tx_hash,
                        result: preflight,
                        fee: charged,
                    });
                } else {
                    sandbox.discard();
                    results.push(AppliedTx {
                        tx_hash: *tx_hash,
                        result: common,
                        fee: 0,
                    });
                }
            } else {
                results.push(AppliedTx {
                    tx_hash: *tx_hash,
                    result: preflight,
                    fee: 0,
                });
            }
            continue;
        }

        // Phase 2+3+4: Preclaim + Common + Apply in sandbox
        let (result, fee_charged) = {
            let mut sandbox = Sandbox::new(&new_state);

            // Preclaim (read-only check). rippled's checkFee runs ahead of the transactor's
            // own (invokePreclaim, applySteps.cpp:204): a payer short of the Fee is
            // tecINSUFF_FEE or terINSUF_FEE_B whatever the transactor would say.
            let fee_check = super::transactor::check_fee(tx, &sandbox);
            let preclaim =
                if fee_check.is_success() { transactor.preclaim(tx, &sandbox) } else { fee_check };
            if !preclaim.is_success() && !preclaim.is_claimed() {
                // tem/tef — not claimed, discard entirely
                sandbox.discard();
                (preclaim, 0u64)
            } else if !preclaim.is_success() {
                // tec — claimed, deduct fee only (capped at what the payer holds: tecINSUFF_FEE)
                let charged = super::transactor::fee_charged(tx, &sandbox);
                let common = apply_common(tx, &mut sandbox);
                if common.is_success() {
                    let mods = sandbox.into_modifications();
                    apply_modifications(&mut new_state, mods)?;
                    (preclaim, charged)
                } else {
                    sandbox.discard();
                    (common, 0)
                }
            } else {
                // Preclaim passed — apply common then do_apply
                let common = apply_common(tx, &mut sandbox);
                if !common.is_success() {
                    sandbox.discard();
                    (common, 0)
                } else {
                    // Snapshot after apply_common so we can rollback do_apply
                    // changes on tec results (only fee + sequence should persist).
                    let common_snapshot = sandbox.snapshot();
                    // Finding 253: the stamp answers the field's presence
                    // BEFORE do_apply (rippled stamps ahead of doApply).
                    let txn_id_armed = super::transactor::account_txn_id_armed(tx, &sandbox);
                    let early = super::transactor::stamps_before_apply(tx);
                    if early {
                        super::transactor::stamp_account_txn_id(tx, &mut sandbox, txn_id_armed);
                    }

                    let apply_result = super::post_apply::do_apply(&*transactor, tx, &mut sandbox, &HashMap::new());
                    if apply_result.is_success() {
                        // Success-only (Transactor.cpp:660; a tec rolls the
                        // stamp back with the rest of doApply's writes).
                        if !early {
                            super::transactor::stamp_account_txn_id(tx, &mut sandbox, txn_id_armed);
                        }
                        let mods = sandbox.into_modifications();
                        apply_modifications(&mut new_state, mods)?;
                        (TxResult::Success, tx.fee)
                    } else if apply_result.is_claimed() {
                        // tec from do_apply — rollback to just apply_common
                        // modifications (fee deduction + sequence increment).
                        // do_apply's partial state changes are discarded.
                        //
                        // tecKILLED is the exception: OfferCreate rolls its own
                        // fills back and then deliberately re-applies the
                        // stale-offer cleanup, which rippled keeps by running
                        // removableOffers against the cancel sandbox as well
                        // (OfferCreate.cpp:460). Restoring here would drop it.
                        //
                        // tecEXPIRED keeps its erasures (finding 245): rippled's
                        // reset re-applies the NFTokenOffer / Credential
                        // deletions it harvested from the discarded view —
                        // `settle_expired` rolls back everything else.
                        settle(&mut sandbox, common_snapshot, apply_result);
                        let mods = sandbox.into_modifications();
                        apply_modifications(&mut new_state, mods)?;
                        (apply_result, tx.fee)
                    } else {
                        sandbox.discard();
                        (apply_result, 0)
                    }
                }
            }
        };

        total_fees += fee_charged;
        results.push(AppliedTx {
            tx_hash: *tx_hash,
            result,
            fee: fee_charged,
        });
    }

    // Destroy fees: total_coins -= sum(all_fees)
    let new_total_coins = new_state
        .header
        .total_coins
        .checked_sub(total_fees)
        .ok_or(LedgerError::Invariant(
            "total_coins underflow: fees exceed total coin supply".into(),
        ))?;

    // Build new header
    let new_header = LedgerHeader {
        sequence: current.header.sequence + 1,
        total_coins: new_total_coins,
        parent_hash: current.ledger_hash(),
        account_hash: new_state.state_map.root_hash(),
        transaction_hash: new_state.tx_map.root_hash(),
        parent_close_time: current.header.close_time,
        close_time,
        close_time_resolution,
        close_flags: 0,
    };

    new_state.header = new_header;

    Ok((new_state, results))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::keylet;

    fn make_state() -> LedgerState {
        let header = LedgerHeader {
            sequence: 100,
            total_coins: 100_000_000_000_000_000, // 100B XRP
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 700_000_000,
            close_time_resolution: 10,
            close_flags: 0,
        };
        LedgerState::new_unverified(header)
    }

    fn add_account(state: &mut LedgerState, id: &[u8; 20], balance: u64, seq: u32) {
        let acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(id),
            "Balance": balance.to_string(),
            "Sequence": seq,
            "OwnerCount": 0,
        });
        let key = keylet::account_root_key(id);
        state.state_map.insert(key, serde_json::to_vec(&acct).unwrap()).unwrap();
    }

    fn payment_tx(sender: [u8; 20], dest: [u8; 20], amount: u64, fee: u64, seq: u32) -> TxFields {
        TxFields {
            account: sender,
            tx_type: "Payment".to_string(),
            fee,
            sequence: seq,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "Amount": amount.to_string(),
            }),
            inner_batch: false,
        }
    }

    #[test]
    fn apply_single_payment() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let mut state = make_state();
        add_account(&mut state, &alice, 50_000_000, 1);
        add_account(&mut state, &bob, 10_000_000, 1);

        let tx_hash = Hash256([0xAA; 32]);
        let tx = payment_tx(alice, bob, 5_000_000, 12, 1);

        let (new_state, results) = apply_transaction_set(
            &state, vec![(tx_hash, tx)], 700_000_010, 10,
        ).unwrap();

        // Check result
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].result, TxResult::Success);
        assert_eq!(results[0].fee, 12);

        // Check new header
        assert_eq!(new_state.header.sequence, 101);
        assert_eq!(new_state.header.total_coins, 100_000_000_000_000_000 - 12);
        assert_eq!(new_state.header.parent_close_time, 700_000_000);
        assert_eq!(new_state.header.close_time, 700_000_010);

        // Check balances
        let alice_key = keylet::account_root_key(&alice);
        let alice_data = new_state.state_map.lookup(&alice_key).unwrap();
        let alice_obj: serde_json::Value = serde_json::from_slice(alice_data).unwrap();
        // 50M - 12(fee) - 5M(amount) = 44,999,988
        assert_eq!(alice_obj["Balance"].as_str().unwrap(), "44999988");

        let bob_key = keylet::account_root_key(&bob);
        let bob_data = new_state.state_map.lookup(&bob_key).unwrap();
        let bob_obj: serde_json::Value = serde_json::from_slice(bob_data).unwrap();
        // 10M + 5M = 15M
        assert_eq!(bob_obj["Balance"].as_str().unwrap(), "15000000");

        // Root hashes should differ from the original
        assert_ne!(new_state.state_map.root_hash(), state.state_map.root_hash());
    }

    #[test]
    fn apply_multiple_payments() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let carol = [0x03u8; 20];
        let mut state = make_state();
        add_account(&mut state, &alice, 100_000_000, 1);
        add_account(&mut state, &bob, 50_000_000, 1);
        add_account(&mut state, &carol, 20_000_000, 1);

        let txs = vec![
            (Hash256([0x01; 32]), payment_tx(alice, bob, 10_000_000, 12, 1)),
            (Hash256([0x02; 32]), payment_tx(bob, carol, 5_000_000, 10, 1)),
        ];

        let (new_state, results) = apply_transaction_set(
            &state, txs, 700_000_010, 10,
        ).unwrap();

        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.result == TxResult::Success));

        // Total fees = 12 + 10 = 22
        assert_eq!(new_state.header.total_coins, 100_000_000_000_000_000 - 22);

        // Alice: 100M - 12 - 10M = 89,999,988
        let ak = keylet::account_root_key(&alice);
        let av: serde_json::Value = serde_json::from_slice(
            new_state.state_map.lookup(&ak).unwrap()
        ).unwrap();
        assert_eq!(av["Balance"].as_str().unwrap(), "89999988");

        // Bob: 50M + 10M - 10 - 5M = 54,999,990
        let bk = keylet::account_root_key(&bob);
        let bv: serde_json::Value = serde_json::from_slice(
            new_state.state_map.lookup(&bk).unwrap()
        ).unwrap();
        assert_eq!(bv["Balance"].as_str().unwrap(), "54999990");

        // Carol: 20M + 5M = 25M
        let ck = keylet::account_root_key(&carol);
        let cv: serde_json::Value = serde_json::from_slice(
            new_state.state_map.lookup(&ck).unwrap()
        ).unwrap();
        assert_eq!(cv["Balance"].as_str().unwrap(), "25000000");
    }

    #[test]
    fn unsupported_tx_type_deducts_fee() {
        let alice = [0x01u8; 20];
        let mut state = make_state();
        add_account(&mut state, &alice, 50_000_000, 1);

        let tx = TxFields {
            account: alice,
            tx_type: "BatchSubmit".to_string(), // not implemented yet
            fee: 15,
            sequence: 1,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::json!({}),
            inner_batch: false,
        };

        let (new_state, results) = apply_transaction_set(
            &state, vec![(Hash256([0xFF; 32]), tx)], 700_000_010, 10,
        ).unwrap();

        assert_eq!(results[0].result, TxResult::Unsupported);
        assert_eq!(results[0].fee, 15);
        // Fee should still be deducted
        assert_eq!(new_state.header.total_coins, 100_000_000_000_000_000 - 15);
    }

    #[test]
    fn new_ledger_has_correct_sequence() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let mut state = make_state();
        add_account(&mut state, &alice, 50_000_000, 1);
        add_account(&mut state, &bob, 50_000_000, 1);

        let (new_state, _) = apply_transaction_set(
            &state,
            vec![(Hash256([0x01; 32]), payment_tx(alice, bob, 1_000_000, 12, 1))],
            700_000_010, 10,
        ).unwrap();

        assert_eq!(new_state.header.sequence, 101);
        assert_eq!(new_state.header.parent_hash, state.ledger_hash());
    }

    /// tecEXPIRED keeps the erasure of an expired Credential / NFTokenOffer and the owner's OwnerCount move,
    /// judged on the object's type in its "before" image. A key the snapshot does not hold is read from the
    /// base DECODED: on state_replay's binary leaves (0x00 ‖ JSON here) the raw lookup parsed as no type, and
    /// the erasure was rolled back with the rest of do_apply's writes.
    #[test]
    fn settle_expired_reads_binary_base_leaves_decoded() {
        fn decode(_: &Hash256, d: &[u8]) -> Option<Vec<u8>> {
            d.get(1..).map(<[u8]>::to_vec)
        }
        let alice = [0x01u8; 20];
        let mut json_state = make_state();
        add_account(&mut json_state, &alice, 50_000_000, 1);
        let cred = Hash256([0xCC; 32]);
        let c = serde_json::json!({"LedgerEntryType": "Credential", "Subject": hex::encode(alice), "Flags": 0});
        json_state.state_map.insert(cred, serde_json::to_vec(&c).unwrap()).unwrap();
        let mut bin_state = make_state();
        for k in json_state.state_map.keys_with_prefix(&[]) {
            let mut leaf = vec![0u8];
            leaf.extend(json_state.state_map.lookup(&k).unwrap());
            bin_state.state_map.insert(k, leaf).unwrap();
        }
        bin_state.leaf_decoder = Some(decode);
        let root = keylet::account_root_key(&alice);
        for (name, state) in [("json", &json_state), ("binary", &bin_state)] {
            let mut sb = Sandbox::new(state);
            let snap = sb.snapshot();
            sb.delete(cred);
            let mut a: serde_json::Value = serde_json::from_slice(&sb.read(&root).unwrap()).unwrap();
            a["OwnerCount"] = serde_json::json!(1);
            sb.write(root, serde_json::to_vec(&a).unwrap());
            settle_expired(&mut sb, snap);
            assert!(!sb.exists(&cred), "{name}: the expired credential's erasure stands");
            let a: serde_json::Value = serde_json::from_slice(&sb.read(&root).unwrap()).unwrap();
            assert_eq!(a["OwnerCount"], serde_json::json!(1), "{name}: an OwnerCount-only move stands");
        }
    }
}
