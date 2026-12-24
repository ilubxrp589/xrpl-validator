//! Check transaction types: CheckCreate, CheckCash, CheckCancel.
//!
//! Checks are deferred payments — the sender creates a Check object that the
//! destination can cash later. The sender's funds are not locked; they must
//! have sufficient balance when the Check is cashed.
//!
//! CheckCreate: Create a Check object at check_key(account, sequence).
//! CheckCash:   Cash a Check — transfer funds from sender to destination, delete Check.
//! CheckCancel: Cancel a Check — delete the object with no fund transfer.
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

use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};

/// Extract a 20-byte account ID from a hex string field.
fn parse_account_id(val: &serde_json::Value) -> Option<[u8; 20]> {
    let hex_str = val.as_str()?;
    let bytes = hex::decode(hex_str).ok()?;
    if bytes.len() != 20 {
        return None;
    }
    let mut arr = [0u8; 20];
    arr.copy_from_slice(&bytes);
    Some(arr)
}

/// rippled reads a CheckID through CheckEntryR/W (CheckEntry.h:16), a keylet typed
/// ltCHECK: any other entry at the key is "Check does not exist", tecNO_ENTRY.
fn is_check(entry: &serde_json::Value) -> bool {
    entry.get("LedgerEntryType").and_then(|t| t.as_str()) == Some("Check")
}

/// Extract an XRP amount in drops from a string or number value.
fn parse_drops(val: &serde_json::Value) -> Option<u64> {
    match val {
        serde_json::Value::String(s) => s.parse::<u64>().ok(),
        serde_json::Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// CheckCreate
// ---------------------------------------------------------------------------

/// CheckCreate transactor — create a new Check object.
pub struct CheckCreateTransactor;

impl Transactor for CheckCreateTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "CheckCreate" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("Destination").is_none() {
            return TxResult::Malformed;
        }
        if tx.fields.get("SendMax").is_none() {
            return TxResult::Malformed;
        }
        // CheckCreate::preflight (CheckCreate.cpp:40-74), in its order: a check
        // to oneself is temREDUNDANT; SendMax must be a legal positive amount —
        // `isLegalNet` caps XRP at 1e17 drops — else temBAD_AMOUNT; the reserved
        // "XRP" code on an issued amount is temBAD_CURRENCY; Expiration 0 is
        // temBAD_EXPIRATION.
        if tx.fields.get("Destination").and_then(parse_account_id) == Some(tx.account) {
            return TxResult::Redundant;
        }
        match &tx.fields["SendMax"] {
            serde_json::Value::String(s) => {
                const MAX_NATIVE_DROPS: u128 = 100_000_000_000_000_000;
                match s.parse::<u128>() {
                    Ok(d) if d > 0 && d <= MAX_NATIVE_DROPS => {}
                    _ => return TxResult::BadAmount,
                }
            }
            serde_json::Value::Object(o) => {
                let value = o.get("value").and_then(|v| v.as_str()).unwrap_or("0");
                let positive = !value.starts_with('-')
                    && keylet::amount_mant_exp(&serde_json::json!({ "value": value })).is_some_and(|(m, _)| m > 0);
                if !positive {
                    return TxResult::BadAmount;
                }
                let cur = o.get("currency").and_then(|c| c.as_str()).unwrap_or("");
                if cur == "XRP" || cur.eq_ignore_ascii_case("0000000000000000000000005852500000000000") {
                    return TxResult::BadCurrency;
                }
            }
            _ => {}
        }
        if tx.fields.get("Expiration").and_then(|e| e.as_u64()) == Some(0) {
            return TxResult::BadExpiration;
        }
        TxResult::Success
    }

    /// A check for a token, only where tokens trade.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if crate::tx::alphanet::token_checks::names_one(tx) && !crate::flow::tokens::enabled(rules) {
            return TxResult::Disabled;
        }
        self.preflight(tx)
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        let Some(dest) = tx.fields.get("Destination").and_then(|d| parse_account_id(d)) else {
            return TxResult::Malformed;
        };
        // Destination must be a valid account
        let Some(dst) = sandbox
            .read(&keylet::account_root_key(&dest))
            .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
        else {
            return TxResult::NoDst;
        };
        // The rest of rippled's CheckCreate::preclaim, in its order: a
        // destination may refuse checks outright, may be a pseudo-account, or
        // may insist on a tag.
        let dflags = dst["Flags"].as_u64().unwrap_or(0);
        if dflags & 0x0800_0000 != 0 {
            return TxResult::NoPermission; // lsfDisallowIncomingCheck
        }
        // Pseudo-accounts cannot cash checks — same designator fields as the
        // Payment rule (`3a718aa`): sfAMMID / sfVaultID / sfLoanBrokerID.
        if crate::tx::misc::is_pseudo_root(&dst) {
            return TxResult::NoPermission;
        }
        // #105846674 F6CC9A594B17: a VRTY airdrop check to rnabZzjg, whose
        // flags 0x120000 carry lsfRequireDestTag, with no DestinationTag on the
        // transaction. Mainnet claims the fee in one mutation; we created the
        // Check and both directory entries in seven.
        if dflags & 0x0002_0000 != 0 && tx.fields.get("DestinationTag").is_none() {
            return TxResult::DstTagNeeded; // lsfRequireDestTag
        }
        // The non-native SendMax freeze block (CheckCreate.cpp:108-150,
        // ungated): the currency may not be globally frozen; the SOURCE's
        // line may not be frozen by the issuer (the issuer's side bit —
        // lsfHighFreeze when the issuer is the high account); the
        // DESTINATION's line may not be frozen by the destination itself
        // (the destination's side bit). A party that has no line passes.
        // #106708057 CEDC31F6: an XAU check from rsonARFc… where mainnet
        // returns tecFROZEN; we created the Check and its directory entries.
        // (finding 92)
        if let Some(most) = tx.fields.get("SendMax").filter(|m| m.get("mpt_issuance_id").is_some()) {
            let r = crate::tx::alphanet::token_checks::may_be_written(sandbox, &tx.account, &dest, most);
            if r != TxResult::Success {
                return r;
            }
        }
        if let Some(leg) = tx.fields.get("SendMax").and_then(crate::tx::offer::leg_of) {
            if !leg.xrp {
                const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;
                const LSF_LOW_FREEZE: u64 = 0x0040_0000;
                const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
                let flags_at = |key: &xrpl_core::types::Hash256| -> Option<u64> {
                    crate::tx::offer::json_at(sandbox, key).and_then(|j| j["Flags"].as_u64())
                };
                if flags_at(&keylet::account_root_key(&leg.issuer)).is_some_and(|f| f & LSF_GLOBAL_FREEZE != 0) {
                    return TxResult::Frozen;
                }
                if leg.issuer != tx.account {
                    let issuer_bit = if leg.issuer > tx.account { LSF_HIGH_FREEZE } else { LSF_LOW_FREEZE };
                    if flags_at(&keylet::ripple_state_key(&tx.account, &leg.issuer, &leg.cur))
                        .is_some_and(|f| f & issuer_bit != 0)
                    {
                        return TxResult::Frozen;
                    }
                }
                if leg.issuer != dest {
                    let dst_bit = if dest > leg.issuer { LSF_HIGH_FREEZE } else { LSF_LOW_FREEZE };
                    if flags_at(&keylet::ripple_state_key(&leg.issuer, &dest, &leg.cur))
                        .is_some_and(|f| f & dst_bit != 0)
                    {
                        return TxResult::Frozen;
                    }
                }
            }
        }
        // Finding 152: `hasExpired(ctx.view, ctx.tx[~sfExpiration])` — a check
        // created already expired is tecEXPIRED (CheckCreate.cpp:179-183); the
        // same parentCloseTime >= Expiration rule CheckCash applies.
        if let Some(exp) = tx.fields.get("Expiration").and_then(|v| v.as_u64()) {
            if exp != 0 && sandbox.base().header.close_time as u64 >= exp {
                return TxResult::Expired;
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let dest = match tx.fields.get("Destination").and_then(|d| parse_account_id(d)) {
            Some(d) => d,
            None => return TxResult::Malformed,
        };

        let send_max = match tx.fields.get("SendMax") {
            Some(v) => v.clone(),
            None => return TxResult::Malformed,
        };

        let seq = if tx.uses_ticket() {
            tx.ticket_seq.unwrap_or(0)
        } else {
            tx.sequence
        };
        let check_key = keylet::check_key(&tx.account, seq);

        // The writer must hold the reserve for one more object — judged on
        // the balance BEFORE the fee (`mPriorBalance < accountReserve(
        // OwnerCount + 1)`, CreateCheck.cpp), and apply_common has already
        // taken the fee here, so add it back. #106692368 FAA401917278: a
        // 12-object account at 5.63 XRP creates its 23rd check of the day —
        // mainnet claims the fee alone with tecINSUFFICIENT_RESERVE; we
        // wrote the check and both dir pages.
        {
            let ak = keylet::account_root_key(&tx.account);
            let (bal, oc) = match sandbox
                .read(&ak)
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            {
                Some(a) => (
                    a["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
                    a["OwnerCount"].as_u64().unwrap_or(0),
                ),
                None => return TxResult::NoAccount,
            };
            let reserve = crate::ledger::fees::account_reserve(sandbox, oc + 1);
            if bal.saturating_add(tx.account_fee()) < reserve {
                return TxResult::InsufficientReserve;
            }
        }

        // Create the Check ledger object — canonical shape: Flags always,
        // both dir hints, optional passthroughs. Only the WRITER pays the
        // reserve (byte census: the old both-sides bump left r6zw at
        // OwnerCount 45 where mainnet has 44 — the dest-root touch in the
        // meta is a threadOwners refresh, not a count change).
        let mut check_obj = serde_json::json!({
            "LedgerEntryType": "Check",
            "Flags": 0,
            "Account": hex::encode(tx.account),
            "Destination": hex::encode(dest),
            "SendMax": send_max,
            "Sequence": seq,
        });
        for f in ["Expiration", "DestinationTag", "SourceTag", "InvoiceID"] {
            if let Some(v) = tx.fields.get(f) {
                check_obj[f] = v.clone();
            }
        }
        let owner_node =
            crate::ledger::directory::owner_dir_insert(sandbox, &tx.account, &check_key);
        let dest_node = crate::ledger::directory::owner_dir_insert(sandbox, &dest, &check_key);
        check_obj["OwnerNode"] = serde_json::Value::String(format!("{owner_node:x}"));
        check_obj["DestinationNode"] = serde_json::Value::String(format!("{dest_node:x}"));
        sandbox.write(check_key, serde_json::to_vec(&check_obj).unwrap());
        crate::tx::offer::owner_count_add(sandbox, &tx.account, 1);

        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// CheckCash
// ---------------------------------------------------------------------------

/// A check that is cashed: gone, from both directories and from its writer's count.
fn take_away(sandbox: &mut Sandbox, creator: &[u8; 20], dest: &[u8; 20], key: &xrpl_core::types::Hash256, check: &serde_json::Value) {
    let owner_hint = check.get("OwnerNode").map(|v| crate::tx::offer::dirnum(v));
    let dest_hint = check.get("DestinationNode").map(|v| crate::tx::offer::dirnum(v));
    sandbox.delete(*key);
    crate::ledger::directory::owner_dir_remove(sandbox, creator, key, owner_hint, true);
    crate::ledger::directory::owner_dir_remove(sandbox, dest, key, dest_hint, true);
    // Only the check WRITER ever paid the reserve.
    crate::tx::offer::owner_count_add(sandbox, creator, -1);
}

/// CheckCash transactor — cash a Check, transferring funds from the Check
/// creator to the destination.
pub struct CheckCashTransactor;

impl Transactor for CheckCashTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "CheckCash" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        // Must specify CheckID to identify the check
        if tx.fields.get("CheckID").is_none() {
            return TxResult::Malformed;
        }
        // EXACTLY ONE of Amount / DeliverMin (CheckCash.cpp:57
        // `bool(optAmount) == bool(optDeliverMin) => temMALFORMED`): Amount is
        // a fixed cash-out, DeliverMin a floor for a partial cash-out.
        // Requiring Amount alone rejected every DeliverMin check
        // (#105798519 8FBBA125 cashes with DeliverMin only — mainnet
        // tesSUCCESS, 8 mutations, we said temMALFORMED).
        if tx.fields.get("Amount").is_some() == tx.fields.get("DeliverMin").is_some() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    /// A check for a token, only where tokens trade.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if crate::tx::alphanet::token_checks::names_one(tx) && !crate::flow::tokens::enabled(rules) {
            return TxResult::Disabled;
        }
        self.preflight(tx)
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        // rippled's CheckCash::preclaim up to the expiry, in its order (CheckCash.cpp:88-137): the
        // check, its destination, both accounts, the destination's tag, then hasExpired. Where the
        // expiry is found decides the pass: a preclaim tecEXPIRED waits for the last pass under
        // tapRETRY like any tec, a do_apply one is claimed at once. Ours was in do_apply, so mainnet
        // #108167573 7D9C347F165F and #108167575 D8719C579BDD (rP8N1iBN cashing check 1A235388 after
        // its Expiration) were claimed in pass 0, the network's in the retry pass: same results,
        // another order, both ledgers unsigned. A check to self (tecINTERNAL) is left out:
        // CheckCreate refuses one. A CheckID or Check that won't parse is do_apply's to refuse.
        let Some(check_key) = tx
            .fields
            .get("CheckID")
            .and_then(|v| v.as_str())
            .and_then(|s| hex::decode(s).ok())
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .map(xrpl_core::types::Hash256)
        else {
            return TxResult::Success;
        };
        let Some(data) = sandbox.read(&check_key) else {
            return TxResult::NoEntry;
        };
        let Ok(check) = serde_json::from_slice::<serde_json::Value>(&data) else {
            return TxResult::Success;
        };
        if !is_check(&check) {
            return TxResult::NoEntry;
        }
        let (Some(src), Some(dest)) =
            (check.get("Account").and_then(parse_account_id), check.get("Destination").and_then(parse_account_id))
        else {
            return TxResult::Success;
        };
        if dest != tx.account {
            return TxResult::NoPermission;
        }
        let dst = sandbox
            .read(&keylet::account_root_key(&dest))
            .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok());
        let Some(dst) = dst.filter(|_| sandbox.exists(&keylet::account_root_key(&src))) else {
            return TxResult::NoEntry;
        };
        if dst["Flags"].as_u64().unwrap_or(0) & 0x0002_0000 != 0 && check.get("DestinationTag").is_none() {
            return TxResult::DstTagNeeded; // lsfRequireDestTag
        }
        if let Some(exp) = check.get("Expiration").and_then(|v| v.as_u64()) {
            if exp != 0 && sandbox.base().header.close_time as u64 >= exp {
                return TxResult::Expired;
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        // Decode CheckID (hex of the 32-byte keylet)
        let check_id_hex = match tx.fields.get("CheckID").and_then(|v| v.as_str()) {
            Some(s) => s,
            None => return TxResult::Malformed,
        };
        let check_id_bytes = match hex::decode(check_id_hex) {
            Ok(b) if b.len() == 32 => b,
            _ => return TxResult::Malformed,
        };
        let mut check_key_arr = [0u8; 32];
        check_key_arr.copy_from_slice(&check_id_bytes);
        let check_key = xrpl_core::types::Hash256(check_key_arr);

        // Read the Check object
        let check_data = match sandbox.read(&check_key) {
            Some(d) => d,
            None => return TxResult::NoEntry,
        };
        let check: serde_json::Value = match serde_json::from_slice(&check_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };
        if !is_check(&check) {
            return TxResult::NoEntry;
        }

        // Verify the casher is the destination of the check
        let dest = match check.get("Destination").and_then(|d| parse_account_id(d)) {
            Some(d) => d,
            None => return TxResult::Malformed,
        };
        if dest != tx.account {
            return TxResult::NoPermission;
        }
        // Finding 152: `hasExpired(view, sleCheck->at(~sfExpiration))` —
        // parentCloseTime >= Expiration is tecEXPIRED (CheckCash.cpp:132-136),
        // judged after the destination and before any funds move.
        // #106744882 0BFD2FD7C45E (rJPSUEG8 cashing 8B269A63 for 25 FLL, and
        // again at #106744885): the check had expired; mainnet returns
        // tecEXPIRED and touches nothing but the fee, we cashed it — nine
        // mutations mainnet never made. Preclaim refuses it first (where the
        // pass is decided); this stays for callers that run do_apply alone.
        if let Some(exp) = check.get("Expiration").and_then(|v| v.as_u64()) {
            if exp != 0 && sandbox.base().header.close_time as u64 >= exp {
                return TxResult::Expired;
            }
        }

        // Get the check creator
        let creator = match check.get("Account").and_then(|a| parse_account_id(a)) {
            Some(c) => c,
            None => return TxResult::Malformed,
        };

        // Cash via the shared transfer engine (XRP or IOU). The check's
        // SendMax fixes the currency; the tx Amount is the requested delivery.
        // Writer shortfall fails the rippled way: tecPATH_PARTIAL, fee-only.
        use crate::tx::offer as ox;
        let sm_json = check.get("SendMax").cloned().unwrap_or_default();
        if sm_json.get("mpt_issuance_id").is_some() {
            let r = crate::tx::alphanet::token_checks::cash(tx, sandbox, &creator, &check);
            if r == TxResult::Success {
                take_away(sandbox, &creator, &dest, &check_key, &check);
            }
            return r;
        }
        let deliver_min = tx.fields.get("DeliverMin").cloned();
        let value_json = tx
            .fields
            .get("Amount")
            .or(deliver_min.as_ref())
            .cloned()
            .unwrap_or_else(|| sm_json.clone());
        let (Some(leg), Some(value)) = (ox::leg_of(&sm_json), crate::ledger::keylet::amount_mant_exp(&value_json)) else {
            return TxResult::Malformed;
        };
        let cap = crate::ledger::keylet::amount_mant_exp(&sm_json).unwrap_or(value);
        // CheckCash::preclaim: `sendMax < value => tecPATH_PARTIAL`.
        if ox::me_cmp(value, cap).is_gt() {
            return TxResult::PathPartial;
        }
        // Finding 241 (live ter-miss on deploy108, 56/56 CheckCash reading
        // tecUNFUNDED_PAYMENT vs mainnet's tecPATH_PARTIAL): preclaim also
        // requires the WRITER to hold at least `value` before the engine ever
        // runs (CheckCash.cpp:169-192):
        //     availableFunds = accountFunds(check.Account, value,
        //                                   ZeroIfFrozen, ZeroIfUnauthorized)
        //     if (value.native() && !check[sfSponsor])
        //         availableFunds += fees().increment
        //     if (value > availableFunds) return tecPATH_PARTIAL;
        // The reserve increment comes back because cashing releases the
        // check's own reserve. F234 rewrote the apply path faithfully — its
        // `srcLiquid < xrpDeliver => tecUNFUNDED_PAYMENT` is CheckCash.cpp:353
        // — but dropped this gate, so every writer shortfall fell through to
        // the apply code and answered with the wrong tec. Both are real; this
        // one fires first.
        {
            let mut available = ox::available(sandbox, &creator, &leg);
            if leg.xrp && check.get("Sponsor").is_none() {
                available = (available.0.saturating_add(crate::ledger::fees::reserve_inc(sandbox) as u128), available.1);
            }
            if ox::me_cmp(value, available).is_gt() {
                return TxResult::PathPartial;
            }
        }
        // Finding 348 (devnet #5488076 2D0C412F, cashing a USD check onto a
        // casher line the issuer froze): CheckCash.cpp:224-252, after the
        // funds test — for a non-native SendMax whose issuer is not the
        // casher: the issuer must exist (tecNO_ISSUER); under its
        // lsfRequireAuth the casher's line must exist and carry the
        // issuer-side auth bit (tecNO_AUTH, not tecNO_LINE); and
        // `isFrozen(casher, currency, issuer)` — the issuer's global freeze
        // or its freeze bit on the casher's line — is tecFROZEN. We ran the
        // flow and answered tecPATH_PARTIAL.
        if !leg.xrp && leg.issuer != tx.account {
            const LSF_REQUIRE_AUTH: u64 = 0x0004_0000;
            const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;
            const LSF_LOW_AUTH: u64 = 0x0004_0000;
            const LSF_HIGH_AUTH: u64 = 0x0008_0000;
            const LSF_LOW_FREEZE: u64 = 0x0040_0000;
            const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
            let Some(iss) = ox::json_at(sandbox, &crate::ledger::keylet::account_root_key(&leg.issuer)) else {
                return TxResult::NoIssuer;
            };
            let iflags = iss["Flags"].as_u64().unwrap_or(0);
            let line = ox::json_at(sandbox, &crate::ledger::keylet::ripple_state_key(&tx.account, &leg.issuer, &leg.cur));
            let lflags = line.as_ref().map(|l| l["Flags"].as_u64().unwrap_or(0));
            if iflags & LSF_REQUIRE_AUTH != 0 {
                let Some(lf) = lflags else { return TxResult::NoAuth };
                let bit = if tx.account > leg.issuer { LSF_LOW_AUTH } else { LSF_HIGH_AUTH };
                if lf & bit == 0 {
                    return TxResult::NoAuth;
                }
            }
            if iflags & LSF_GLOBAL_FREEZE != 0 {
                return TxResult::Frozen;
            }
            let fbit = if leg.issuer > tx.account { LSF_HIGH_FREEZE } else { LSF_LOW_FREEZE };
            if lflags.is_some_and(|lf| lf & fbit != 0) {
                return TxResult::Frozen;
            }
        }
        {
        }
        // Finding 234 (#106849342 0B8830B868D4): a check is cashed by rippled's
        // PAYMENT ENGINE, not by a transfer of the requested amount
        // (CheckCash.cpp:331-577). XRP: `xrpDeliver = DeliverMin ?
        // max(DeliverMin, min(sendMax, srcLiquid)) : Amount`, refused with
        // tecUNFUNDED_PAYMENT when the writer's liquid XRP (its own reserve
        // for the check already released) falls short. IOU: `flow(src ->
        // casher, deliver = DeliverMin ? max-IOU : Amount, partial =
        // DeliverMin present, sendMax = the check's SendMax)` with the
        // casher's trust-line limit lifted to the maximum for the flow's
        // duration (:495-502, restored :533-540), the line created first
        // when missing (:436-484, limit 0, NoRipple per DefaultRipple), and
        // tecPATH_PARTIAL only afterwards when the flow delivered under
        // DeliverMin (:565-571). So a DeliverMin cash-out takes EVERYTHING
        // SendMax buys through the issuer, transfer fee included: rhxXuUBjYo
        // cashes rHKatUKdi's 1 EVR check (ra9g3LAJ, TransferRate 1.002) with
        // DeliverMin 0.998 — mainnet debits the writer 1 EVR and credits the
        // casher 0.9980039920159681; we moved 0.998 fee-free, both lines a
        // byte off.
        if creator != tx.account {
            if leg.xrp {
                // CheckCash.cpp:347: srcLiquid = xrpLiquid(writer, sponsored ? 0 : -1)
                // — the balance less the reserve at ONE FEWER owned object (the
                // check about to go), floored at zero. The preclaim gate above
                // floors at the full reserve and adds the increment back
                // (accountFunds + increment); the two agree only while the writer
                // holds at least its full reserve. Below it, the gate passes and
                // this is what refuses (tecUNFUNDED_PAYMENT) or caps a DeliverMin.
                let liquid = {
                    let w = ox::json_at(sandbox, &keylet::account_root_key(&creator)).unwrap_or_default();
                    let bal: u128 = w["Balance"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
                    let oc = w["OwnerCount"].as_u64().unwrap_or(0);
                    let adj = if check.get("Sponsor").is_some() { 0 } else { 1 };
                    let reserve = crate::ledger::fees::account_reserve(sandbox, oc.saturating_sub(adj)) as u128;
                    (bal.saturating_sub(reserve), 0)
                };
                let deliver = if deliver_min.is_some() {
                    let m = if ox::me_cmp(cap, liquid).is_lt() { cap } else { liquid };
                    if ox::me_cmp(value, m).is_gt() { value } else { m }
                } else {
                    value
                };
                if ox::me_cmp(liquid, deliver).is_lt() {
                    return TxResult::UnfundedPayment;
                }
                ox::move_leg(sandbox, &creator, &tx.account, &leg, deliver);
                // "Set the DeliveredAmount metadata" — XRP, only with DeliverMin (CheckCash.cpp:361-366).
                if deliver_min.is_some() {
                    let (m, e) = deliver;
                    let drops = if e >= 0 { m.saturating_mul(10u128.saturating_pow(e as u32)) } else { m / 10u128.pow((-e) as u32) };
                    crate::tx::deliver(serde_json::Value::String(drops.to_string()));
                }
            } else {
                let casher = tx.account;
                let truster = if leg.issuer == casher { creator } else { casher };
                let line_key = crate::ledger::keylet::ripple_state_key(&truster, &leg.issuer, &leg.cur);
                if leg.issuer != casher && !sandbox.exists(&line_key) {
                    let acct_key = crate::ledger::keylet::account_root_key(&casher);
                    if let Some(a) = sandbox
                        .read(&acct_key)
                        .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                    {
                        let oc = a["OwnerCount"].as_u64().unwrap_or(0);
                        let bal = a["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                        // CheckCash.cpp:403-421 `checkReserve(preFeeBalance_, ownerCountDelta 1)`.
                        let pre_fee = bal.saturating_add(tx.account_fee());
                        if pre_fee < crate::ledger::fees::account_reserve(sandbox, oc + 1) {
                            return TxResult::NoLineInsufReserve;
                        }
                    }
                    // trustCreate: zero balance, limit 0, NoRipple per the casher's DefaultRipple.
                    ox::line_adjust(sandbox, &casher, &leg, (0, 0), true);
                }
                // The casher's limit is lifted to the maximum while the flow runs.
                let limit_field = if casher < leg.issuer { "LowLimit" } else { "HighLimit" };
                let saved_limit = if leg.issuer != casher {
                    ox::json_at(sandbox, &line_key).map(|mut l| {
                        let old = l[limit_field]["value"].clone();
                        l[limit_field]["value"] = serde_json::Value::String("9999999999999999e80".to_string());
                        ox::put_json(sandbox, line_key, &l);
                        old
                    })
                } else {
                    None
                };
                let partial = deliver_min.is_some();
                let flow_amt = if partial {
                    serde_json::json!({
                        "currency": value_json["currency"].clone(),
                        "issuer": value_json["issuer"].clone(),
                        "value": "4999999999999999e80",
                    })
                } else {
                    value_json.clone()
                };
                let synth = TxFields {
                    account: creator,
                    tx_type: "Payment".to_string(),
                    fee: 0,
                    sequence: 0,
                    ticket_seq: None,
                    last_ledger_seq: None,
                    fields: serde_json::json!({
                        "Amount": flow_amt.clone(),
                        "SendMax": sm_json.clone(),
                        "Flags": if partial { 0x0002_0000u64 } else { 0 },
                    }),
                    inner_batch: false,
                };
                let mut delivered = None;
                // rippled cashes an IOU check with `flow()` (CheckCash.cpp:567-586) and returns its result as it
                // stands, so a strand `flow()` cannot build is the result: toStrands over the default path, writer →
                // issuer, then issuer → casher (one step when a party IS the issuer), with CheckCash's inputs (owner
                // pays the transfer fee, SendMax the check's). The direct route below models the flow itself, not
                // its strand checks, so the strand is built here first, as `flow()` builds it. That keeps rippled's
                // order: toStrand checks each step as it adds it (DirectStepI::check, DirectStep.cpp:825-924 at
                // 3.5.0), hop 1 entirely before hop 2, and within a hop the freeze (two-step strands only), NoRipple
                // and loop checks, then fixCleanup3_5_0's LPToken authorization (P8, DirectStep.cpp:906-922;
                // 9660c6069: an LPToken check reaches nobody unauthorized for both pool assets,
                // LPTokenTransfer_test.cpp testRequireAuthPayment: tecNO_AUTH), then the line, auth and capacity
                // checks. Mainnet today (3.4.1 StepChecks.h checkFreeze): a casher whose own account has GlobalFreeze
                // is terNO_LINE, not applied (the route answered tecPATH_DRY, fee claimed). Read-only: building a
                // strand writes nothing. Whatever the code, the transaction's own changes (the line, the lifted
                // limit) go.
                {
                    use crate::flow::{amm, pay_steps, payment_sandbox::PaymentSandbox, steps};
                    let issue = steps::Asset::iou(leg.cur, leg.issuer);
                    let amm_ctx: amm::SharedAmmContext = std::rc::Rc::new(std::cell::RefCell::new(amm::AmmContext::new(creator, false)));
                    let inputs = pay_steps::StrandInputs {
                        src: creator,
                        dst: casher,
                        deliver: issue,
                        limit_quality: None,
                        send_max_issue: Some(issue),
                        owner_pays_transfer_fee: true,
                        offer_crossing: steps::OfferCrossing::No,
                        amm_ctx: &amm_ctx,
                        domain: None,
                    };
                    let ps = PaymentSandbox::new(&mut *sandbox);
                    if let Err(ter) = pay_steps::to_strands(&ps, &inputs, &[], true) {
                        return ter;
                    }
                }
                let r = crate::tx::payment::PaymentTransactor
                    .apply_iou_direct_out(&synth, sandbox, &flow_amt, &casher, partial, &mut delivered);
                if let Some(old) = saved_limit {
                    if let Some(mut l) = ox::json_at(sandbox, &line_key) {
                        l[limit_field]["value"] = old;
                        ox::put_json(sandbox, line_key, &l);
                    }
                }
                if !matches!(r, TxResult::Success) {
                    return r;
                }
                // Finding 410: DeliverMin is judged on what the flow delivered (`result.actualAmountOut`,
                // CheckCash.cpp), not on the casher's balance difference. #107344641 48AADD252342: 1,034,740
                // onto a line holding 112,178.5615725964 rounds the new balance to 1,146,918.561572596, so the
                // difference was 1,034,739.9999999996, under DeliverMin 1,034,740; mainnet cashed it, we claimed
                // tecPATH_PARTIAL.
                if let Some(dm) = deliver_min.as_ref().and_then(crate::ledger::keylet::amount_mant_exp) {
                    if ox::me_cmp(delivered.unwrap_or((0, 0)), dm).is_lt() {
                        return TxResult::PathPartial;
                    }
                }
                // "Set the delivered amount metadata in all cases" (CheckCash.cpp:593-595).
                if let Some(d) = delivered {
                    crate::tx::deliver(serde_json::json!({
                        "currency": value_json["currency"].clone(),
                        "issuer": value_json["issuer"].clone(),
                        "value": ox::me_to_value_string(d),
                    }));
                }
            }
        }

        // Delete the Check and unlink it from BOTH owner directories
        // (writer via OwnerNode, casher/destination via DestinationNode).
        take_away(sandbox, &creator, &dest, &check_key, &check);

        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// CheckCancel
// ---------------------------------------------------------------------------

/// CheckCancel transactor — cancel a Check with no fund transfer.
pub struct CheckCancelTransactor;

impl Transactor for CheckCancelTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "CheckCancel" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("CheckID").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        // CheckCancel::preclaim (CheckCancel.cpp:33-57): the check through CheckEntryR —
        // missing, or another entry type, is tecNO_ENTRY — then, on a live check, only its
        // writer or destination: tecNO_PERMISSION. Both are preclaim tecs there (they wait
        // for the last pass under tapRETRY); do_apply repeats them for callers that run it
        // alone. A CheckID that won't parse is do_apply's to refuse.
        let Some(check_key) = tx
            .fields
            .get("CheckID")
            .and_then(|v| v.as_str())
            .and_then(|s| hex::decode(s).ok())
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .map(xrpl_core::types::Hash256)
        else {
            return TxResult::Success;
        };
        let Some(check) = sandbox
            .read(&check_key)
            .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            .filter(is_check)
        else {
            return TxResult::NoEntry;
        };
        let expired = check
            .get("Expiration")
            .and_then(|v| v.as_u64())
            .is_some_and(|e| sandbox.base().header.close_time as u64 >= e);
        let party = |f: &str| check.get(f).and_then(parse_account_id) == Some(tx.account);
        if !expired && !party("Account") && !party("Destination") {
            return TxResult::NoPermission;
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        // Decode CheckID
        let check_id_hex = match tx.fields.get("CheckID").and_then(|v| v.as_str()) {
            Some(s) => s,
            None => return TxResult::Malformed,
        };
        let check_id_bytes = match hex::decode(check_id_hex) {
            Ok(b) if b.len() == 32 => b,
            _ => return TxResult::Malformed,
        };
        let mut check_key_arr = [0u8; 32];
        check_key_arr.copy_from_slice(&check_id_bytes);
        let check_key = xrpl_core::types::Hash256(check_key_arr);

        // Read the Check object
        let check_data = match sandbox.read(&check_key) {
            Some(d) => d,
            None => return TxResult::NoEntry,
        };
        let check: serde_json::Value = match serde_json::from_slice(&check_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };
        if !is_check(&check) {
            return TxResult::NoEntry;
        }

        // Only the creator or destination may cancel a LIVE check; an EXPIRED
        // one, anyone (CancelCheck.cpp:56-66):
        //     if (!optExpiry || (ctx.view.parentCloseTime() < timepoint{duration{*optExpiry}}))
        //         if (acctId != (*sleCheck)[sfAccount] && acctId != (*sleCheck)[sfDestination])
        //             return tecNO_PERMISSION;
        // Finding 246: #106900377 A252917DB8E8 (then #106900393, #106900408) —
        // rpcjmdWFCQ, neither writer nor destination, cancels rDoxEVqFy3's
        // check 3FF6163A to rJdFnb1nif, Expiration 842398366 against a parent
        // close of 842398501. Mainnet deletes the check, both directory links
        // and the writer's reserve unit; we claimed the fee with
        // tecNO_PERMISSION. The receipt file's most-logged result-code class
        // (16,134 entries since #106628973): one sweeper account cancelling
        // other people's dead checks.
        let creator = check.get("Account").and_then(|a| parse_account_id(a));
        let dest = check.get("Destination").and_then(|d| parse_account_id(d));

        let is_creator = creator.map_or(false, |c| c == tx.account);
        let is_dest = dest.map_or(false, |d| d == tx.account);
        let expired = check
            .get("Expiration")
            .and_then(|v| v.as_u64())
            .is_some_and(|e| sandbox.base().header.close_time as u64 >= e);

        if !expired && !is_creator && !is_dest {
            return TxResult::NoPermission;
        }

        // Decrement OwnerCount on the creator
        if let Some(creator_id) = creator {
            let creator_key = keylet::account_root_key(&creator_id);
            if let Some(data) = sandbox.read(&creator_key) {
                if let Ok(mut acct) = serde_json::from_slice::<serde_json::Value>(&data) {
                    let count = acct["OwnerCount"].as_u64().unwrap_or(0);
                    if count > 0 {
                        acct["OwnerCount"] =
                            serde_json::Value::Number((count - 1).into());
                    }
                    sandbox.write(creator_key, serde_json::to_vec(&acct).unwrap());
                }
            }
        }

        // A Check is linked into TWO owner directories — the writer's (via
        // OwnerNode) and the destination's (via DestinationNode) — so
        // cancelling must unlink both, each through its stored page hint.
        // Only the destination link is conditional: rippled skips it when the
        // check is written to self, which it "shouldn't be"
        // (CheckCancel.cpp:71-93). The reserve is the writer's alone, so only
        // the writer's OwnerCount moves (adjustOwnerCount(sleSrc, -1), line 97)
        // — the destination's AccountRoot appears in the metadata only when it
        // is also the account paying the fee.
        use crate::tx::offer as ox;
        let owner_hint = check.get("OwnerNode").map(|v| ox::dirnum(v));
        let dest_hint = check.get("DestinationNode").map(|v| ox::dirnum(v));
        if let (Some(creator_id), Some(dest_id)) = (creator, dest) {
            if creator_id != dest_id {
                crate::ledger::directory::owner_dir_remove(
                    sandbox, &dest_id, &check_key, dest_hint, true,
                );
            }
        }
        if let Some(creator_id) = creator {
            crate::ledger::directory::owner_dir_remove(
                sandbox, &creator_id, &check_key, owner_hint, true,
            );
        }

        // Delete the Check
        sandbox.delete(check_key);

        TxResult::Success
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::sandbox::Sandbox;
    use crate::ledger::state::LedgerState;
    use xrpl_core::types::Hash256;

    fn make_state_with_accounts(
        accounts: &[(&[u8; 20], u64)],
    ) -> LedgerState {
        let header = LedgerHeader {
            sequence: 100,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 10,
            close_time_resolution: 10,
            close_flags: 0,
        };
        let mut state = LedgerState::new_unverified(header);
        for (id, balance) in accounts {
            let acct = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": hex::encode(id),
                "Balance": balance.to_string(),
                "Sequence": 1,
                "OwnerCount": 0,
            });
            let key = keylet::account_root_key(id);
            state
                .state_map
                .insert(key, serde_json::to_vec(&acct).unwrap())
                .unwrap();
        }
        state
    }

    fn read_field_u64(sandbox: &Sandbox, account: &[u8; 20], field: &str) -> u64 {
        let key = keylet::account_root_key(account);
        let data = sandbox.read(&key).expect("account not found");
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        v[field]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| v[field].as_u64())
            .unwrap_or(0)
    }

    /// rippled's CheckCreate::preclaim refuses a check whose destination has
    /// set `lsfRequireDestTag` (0x00020000) when the transaction carries no
    /// DestinationTag. #105846674 F6CC9A594B17: a VRTY airdrop check to
    /// rnabZzjg (flags 0x120000, no tag on the tx) — mainnet claims the fee in
    /// one mutation, we created the Check and both dir entries in seven.
    #[test]
    fn a_check_needs_a_tag_when_the_destination_requires_one() {
        let acct = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let mut state = make_state_with_accounts(&[(&acct, 500_000_000), (&dest, 500_000_000)]);

        let mut fields = serde_json::json!({
            "Destination": hex::encode(dest),
            "SendMax": "1000000",
        });
        let mut tx = TxFields {
            account: acct,
            tx_type: "CheckCreate".into(),
            fee: 12,
            sequence: 5,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: fields.clone(),
            inner_batch: false,
        };
        assert_eq!(
            CheckCreateTransactor.preclaim(&tx, &Sandbox::new(&state)),
            TxResult::Success,
            "an untagged check to an ordinary destination stands",
        );

        // The destination now requires a tag — nothing else changes.
        let dkey = keylet::account_root_key(&dest);
        let mut d: serde_json::Value =
            serde_json::from_slice(&Sandbox::new(&state).read(&dkey).unwrap()).unwrap();
        d["Flags"] = serde_json::json!(0x0002_0000u64);
        state.state_map.insert(dkey, serde_json::to_vec(&d).unwrap()).unwrap();

        assert_eq!(
            CheckCreateTransactor.preclaim(&tx, &Sandbox::new(&state)),
            TxResult::DstTagNeeded,
            "but not without a DestinationTag",
        );

        // Supplying the tag makes it good again.
        fields["DestinationTag"] = serde_json::json!(12345u64);
        tx.fields = fields;
        assert_eq!(
            CheckCreateTransactor.preclaim(&tx, &Sandbox::new(&state)),
            TxResult::Success,
            "a tagged check satisfies the requirement",
        );
    }

    /// CheckCreate::preflight (CheckCreate.cpp:40-74): a check to oneself, a
    /// SendMax that is not a legal positive amount (XRP above 1e17 drops,
    /// zero, negative), the reserved "XRP" code on an issued SendMax and an
    /// Expiration of 0 are all refused before any state is read. The fuzzer
    /// found the first (#108530700 E39C3D86BC35, SendMax 1e17 nudged up).
    #[test]
    fn check_create_preflight_shape_rules() {
        let acct = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let tx = |fields: serde_json::Value| TxFields {
            account: acct,
            tx_type: "CheckCreate".into(),
            fee: 12,
            sequence: 5,
            ticket_seq: None,
            last_ledger_seq: None,
            fields,
            inner_batch: false,
        };
        let with = |send_max: serde_json::Value, extra: serde_json::Value| {
            let mut f = serde_json::json!({ "Destination": hex::encode(dest), "SendMax": send_max });
            for (k, v) in extra.as_object().unwrap() {
                f[k] = v.clone();
            }
            CheckCreateTransactor.preflight(&tx(f))
        };
        let usd = |value: &str| serde_json::json!({"currency": "USD", "issuer": hex::encode([0x03u8; 20]), "value": value});
        assert_eq!(with(serde_json::json!("100000000000000000"), serde_json::json!({})), TxResult::Success, "1e17 drops is legal");
        assert_eq!(with(serde_json::json!("100000000000000001"), serde_json::json!({})), TxResult::BadAmount);
        assert_eq!(with(serde_json::json!("100010000000000000"), serde_json::json!({})), TxResult::BadAmount);
        assert_eq!(with(serde_json::json!("0"), serde_json::json!({})), TxResult::BadAmount);
        assert_eq!(with(usd("5"), serde_json::json!({})), TxResult::Success);
        assert_eq!(with(usd("0"), serde_json::json!({})), TxResult::BadAmount);
        assert_eq!(with(usd("-5"), serde_json::json!({})), TxResult::BadAmount);
        let mut xrp_code = usd("5");
        xrp_code["currency"] = serde_json::json!("XRP");
        assert_eq!(with(xrp_code, serde_json::json!({})), TxResult::BadCurrency);
        assert_eq!(with(serde_json::json!("1000000"), serde_json::json!({"Expiration": 0})), TxResult::BadExpiration);
        assert_eq!(with(serde_json::json!("1000000"), serde_json::json!({"Expiration": 1})), TxResult::Success);
        let to_self = serde_json::json!({ "Destination": hex::encode(acct), "SendMax": "1000000" });
        assert_eq!(CheckCreateTransactor.preflight(&tx(to_self)), TxResult::Redundant);
    }

    #[test]
    fn check_create_and_cash() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let state = make_state_with_accounts(&[(&sender, 50_000_000), (&dest, 10_000_000)]);

        let mut sandbox = Sandbox::new(&state);

        // Create a check
        let create_tx = TxFields {
            account: sender,
            tx_type: "CheckCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "SendMax": "5000000",
            }),
            inner_batch: false,
        };

        assert_eq!(CheckCreateTransactor.preflight(&create_tx), TxResult::Success);
        assert_eq!(CheckCreateTransactor.preclaim(&create_tx, &sandbox), TxResult::Success);
        assert_eq!(CheckCreateTransactor.do_apply(&create_tx, &mut sandbox), TxResult::Success);

        // Check object should exist
        let check_key = keylet::check_key(&sender, 1);
        assert!(sandbox.exists(&check_key));

        // OwnerCount should be 1
        assert_eq!(read_field_u64(&sandbox, &sender, "OwnerCount"), 1);

        // Cash the check
        let check_id_hex = hex::encode(check_key.0);
        let cash_tx = TxFields {
            account: dest,
            tx_type: "CheckCash".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "CheckID": check_id_hex,
                "Amount": "3000000",
            }),
            inner_batch: false,
        };

        assert_eq!(CheckCashTransactor.preflight(&cash_tx), TxResult::Success);
        assert_eq!(CheckCashTransactor.preclaim(&cash_tx, &sandbox), TxResult::Success);
        assert_eq!(CheckCashTransactor.do_apply(&cash_tx, &mut sandbox), TxResult::Success);

        // Check should be deleted
        assert!(!sandbox.exists(&check_key));

        // Sender balance: 50M - 3M = 47M
        assert_eq!(read_field_u64(&sandbox, &sender, "Balance"), 47_000_000);
        // Dest balance: 10M + 3M = 13M
        assert_eq!(read_field_u64(&sandbox, &dest, "Balance"), 13_000_000);
        // Sender OwnerCount back to 0
        assert_eq!(read_field_u64(&sandbox, &sender, "OwnerCount"), 0);
    }

    #[test]
    fn check_create_and_cancel() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let state = make_state_with_accounts(&[(&sender, 50_000_000), (&dest, 10_000_000)]);

        let mut sandbox = Sandbox::new(&state);

        // Create a check
        let create_tx = TxFields {
            account: sender,
            tx_type: "CheckCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "SendMax": "5000000",
            }),
            inner_batch: false,
        };
        assert_eq!(CheckCreateTransactor.do_apply(&create_tx, &mut sandbox), TxResult::Success);

        let check_key = keylet::check_key(&sender, 1);
        assert!(sandbox.exists(&check_key));
        assert_eq!(read_field_u64(&sandbox, &sender, "OwnerCount"), 1);

        // Cancel the check (as creator)
        let check_id_hex = hex::encode(check_key.0);
        let cancel_tx = TxFields {
            account: sender,
            tx_type: "CheckCancel".to_string(),
            fee: 12,
            sequence: 2,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "CheckID": check_id_hex,
            }),
            inner_batch: false,
        };

        assert_eq!(CheckCancelTransactor.preflight(&cancel_tx), TxResult::Success);
        assert_eq!(CheckCancelTransactor.preclaim(&cancel_tx, &sandbox), TxResult::Success);
        assert_eq!(CheckCancelTransactor.do_apply(&cancel_tx, &mut sandbox), TxResult::Success);

        // Check should be deleted
        assert!(!sandbox.exists(&check_key));
        // OwnerCount back to 0
        assert_eq!(read_field_u64(&sandbox, &sender, "OwnerCount"), 0);
        // Balances unchanged (no fund transfer)
        assert_eq!(read_field_u64(&sandbox, &sender, "Balance"), 50_000_000);
        assert_eq!(read_field_u64(&sandbox, &dest, "Balance"), 10_000_000);
    }

    /// Mainnet #105797946 (AD75E19EE0AC, 4B8AF3399363, 0AD4F6597D90): a Check
    /// is linked into BOTH the writer's and the destination's owner directory,
    /// so CheckCancel must unlink both — rippled CheckCancel.cpp:71-93 issues
    /// one dirRemove per directory. We deleted the object and adjusted the
    /// reserve but left two dangling directory entries, emitting 2 mutations
    /// where mainnet emits 4.
    #[test]
    fn check_cancel_unlinks_both_owner_directories() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let state = make_state_with_accounts(&[(&sender, 50_000_000), (&dest, 10_000_000)]);
        let mut sandbox = Sandbox::new(&state);

        let create_tx = TxFields {
            account: sender, tx_type: "CheckCreate".to_string(), fee: 12, sequence: 1,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "SendMax": "5000000",
            }),
            inner_batch: false,
        };
        assert_eq!(CheckCreateTransactor.do_apply(&create_tx, &mut sandbox), TxResult::Success);

        let check_key = keylet::check_key(&sender, 1);
        let entry = hex::encode_upper(check_key.0);
        let listed = |sandbox: &Sandbox, owner: &[u8; 20]| -> bool {
            let root = keylet::owner_dir_key(owner);
            sandbox
                .read(&root)
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                .and_then(|p| p.get("Indexes").and_then(|v| v.as_array()).cloned())
                .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(entry.as_str())))
        };
        // CheckCreate links the check into both directories.
        assert!(listed(&sandbox, &sender), "writer's dir should list the check");
        assert!(listed(&sandbox, &dest), "destination's dir should list the check");

        let cancel_tx = TxFields {
            account: sender, tx_type: "CheckCancel".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({ "CheckID": hex::encode(check_key.0) }),
            inner_batch: false,
        };
        assert_eq!(CheckCancelTransactor.do_apply(&cancel_tx, &mut sandbox), TxResult::Success);

        assert!(!sandbox.exists(&check_key));
        assert!(!listed(&sandbox, &sender), "writer's dir still lists a cancelled check");
        assert!(!listed(&sandbox, &dest), "destination's dir still lists a cancelled check");
        // The reserve is the writer's alone (adjustOwnerCount(sleSrc, -1)).
        assert_eq!(read_field_u64(&sandbox, &sender, "OwnerCount"), 0);
    }

    /// rippled refuses an expired check in CheckCash::preclaim (CheckCash.cpp:88-137), after the
    /// check, the destination and the destination's tag. A preclaim tecEXPIRED waits for the last
    /// pass under tapRETRY like any tec; only a doApply one is claimed at once. Mainnet #108167573
    /// 7D9C347F165F and #108167575 D8719C579BDD: rP8N1iBN cashes check 1A235388 after its
    /// Expiration; the network applied each in the retry pass. We found the expiry in do_apply,
    /// claimed it in pass 0, and the order differed, so both ledgers went unsigned.
    #[test]
    fn an_expired_check_is_refused_in_preclaim() {
        let writer = [0x01u8; 20];
        let casher = [0x02u8; 20];
        let state = make_state_with_accounts(&[(&writer, 50_000_000), (&casher, 10_000_000)]);
        let mut sandbox = Sandbox::new(&state);
        // The parent closed at 10: a check expiring at 11 is live, one expiring at 10 is not.
        for (seq, exp) in [(1u32, 11u64), (2, 10)] {
            let create = TxFields {
                account: writer, tx_type: "CheckCreate".into(), fee: 12, sequence: seq,
                ticket_seq: None, last_ledger_seq: None,
                fields: serde_json::json!({ "Destination": hex::encode(casher), "SendMax": "5000000", "Expiration": exp }),
                inner_batch: false,
            };
            assert_eq!(CheckCreateTransactor.do_apply(&create, &mut sandbox), TxResult::Success);
        }
        let cash = |account: [u8; 20], check: Hash256| TxFields {
            account, tx_type: "CheckCash".into(), fee: 12, sequence: 1,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({ "CheckID": hex::encode(check.0), "Amount": "3000000" }),
            inner_batch: false,
        };
        let (live, expired) = (keylet::check_key(&writer, 1), keylet::check_key(&writer, 2));

        assert_eq!(CheckCashTransactor.preclaim(&cash(casher, live), &sandbox), TxResult::Success);
        assert_eq!(CheckCashTransactor.preclaim(&cash(casher, expired), &sandbox), TxResult::Expired);
        // rippled's order: no check, then the wrong casher, then the tag, then the expiry.
        assert_eq!(CheckCashTransactor.preclaim(&cash(casher, Hash256([9; 32])), &sandbox), TxResult::NoEntry);
        assert_eq!(CheckCashTransactor.preclaim(&cash(writer, expired), &sandbox), TxResult::NoPermission);
        let dkey = keylet::account_root_key(&casher);
        let mut d: serde_json::Value = serde_json::from_slice(&sandbox.read(&dkey).unwrap()).unwrap();
        d["Flags"] = serde_json::json!(0x0002_0000u64);
        sandbox.write(dkey, serde_json::to_vec(&d).unwrap());
        assert_eq!(
            CheckCashTransactor.preclaim(&cash(casher, expired), &sandbox),
            TxResult::DstTagNeeded,
            "a destination that now requires a tag refuses an untagged check before its expiry",
        );
    }

    /// F1 class (CheckCancel.cpp:35-40, :64-70; CheckCash.cpp:91-96, :304-311): rippled
    /// reads CheckID through CheckEntryR/W, a keylet typed ltCHECK, so a CheckID naming
    /// any other entry is "Check does not exist": tecNO_ENTRY. We read the key untyped
    /// and treated whatever was there as a check: the writer of an Escrow "cancelled"
    /// it (the escrowed XRP vanished from the ledger), anyone "cancelled" an expired
    /// PayChannel, and a CheckCash on an Escrow fell to temMALFORMED.
    #[test]
    fn a_check_id_naming_another_entry_type_is_no_check() {
        let writer = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let stranger = [0x03u8; 20];
        let mut state =
            make_state_with_accounts(&[(&writer, 50_000_000), (&dest, 10_000_000), (&stranger, 10_000_000)]);
        let escrow = keylet::escrow_key(&writer, 3);
        let channel = keylet::pay_channel_key(&writer, &dest, 4);
        for (key, obj) in [
            (escrow, serde_json::json!({
                "LedgerEntryType": "Escrow", "Flags": 0, "Account": hex::encode(writer),
                "Destination": hex::encode(dest), "Amount": "5000000", "FinishAfter": 1000,
                "OwnerNode": "0", "DestinationNode": "0",
            })),
            // Expired (the parent closed at 10): an expired Check may be cancelled by anyone.
            (channel, serde_json::json!({
                "LedgerEntryType": "PayChannel", "Flags": 0, "Account": hex::encode(writer),
                "Destination": hex::encode(dest), "Amount": "10000000", "Balance": "0", "SettleDelay": 100,
                "Expiration": 5, "OwnerNode": "0", "DestinationNode": "0",
            })),
        ] {
            state.state_map.insert(key, serde_json::to_vec(&obj).unwrap()).unwrap();
        }
        let t = |account: [u8; 20], tx_type: &str, id: Hash256| TxFields {
            account, tx_type: tx_type.into(), fee: 12, sequence: 1, ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({ "CheckID": hex::encode_upper(id.0), "Amount": "1000000" }),
            inner_batch: false,
        };
        for (who, tx_type, id) in [
            (writer, "CheckCancel", escrow),
            (dest, "CheckCancel", escrow),
            (stranger, "CheckCancel", channel),
            (dest, "CheckCash", escrow),
            (dest, "CheckCash", channel),
        ] {
            let tx = t(who, tx_type, id);
            let mut sandbox = Sandbox::new(&state);
            let (pre, applied) = if tx_type == "CheckCancel" {
                (CheckCancelTransactor.preclaim(&tx, &sandbox), CheckCancelTransactor.do_apply(&tx, &mut sandbox))
            } else {
                (CheckCashTransactor.preclaim(&tx, &sandbox), CheckCashTransactor.do_apply(&tx, &mut sandbox))
            };
            assert_eq!((pre, applied), (TxResult::NoEntry, TxResult::NoEntry), "{tx_type} on {}", hex::encode(&id.0[..4]));
            assert!(sandbox.exists(&escrow) && sandbox.exists(&channel), "{tx_type}: nothing deleted");
        }
    }

    #[test]
    fn check_cash_exceeds_send_max() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let state = make_state_with_accounts(&[(&sender, 50_000_000), (&dest, 10_000_000)]);

        let mut sandbox = Sandbox::new(&state);

        // Create a check with SendMax of 5 XRP
        let create_tx = TxFields {
            account: sender,
            tx_type: "CheckCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "SendMax": "5000000",
            }),
            inner_batch: false,
        };
        CheckCreateTransactor.do_apply(&create_tx, &mut sandbox);

        let check_key = keylet::check_key(&sender, 1);
        let check_id_hex = hex::encode(check_key.0);

        // Try to cash more than SendMax
        let cash_tx = TxFields {
            account: dest,
            tx_type: "CheckCash".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "CheckID": check_id_hex,
                "Amount": "10000000",
            }),
            inner_batch: false,
        };

        assert_eq!(CheckCashTransactor.do_apply(&cash_tx, &mut sandbox), TxResult::PathPartial);

        // Check should still exist
        assert!(sandbox.exists(&check_key));
    }

    /// CheckCash cashes an IOU check through `flow()` (CheckCash.cpp:567-586 at 3.4.1) and answers what the strand's
    /// own checks answer, on mainnet today (commit aa4490a builds that strand first; the direct route used to claim
    /// tecPATH_DRY for both of these). The fixtures are gw's USD with alice writing bob a check for 10 of her 100.
    mod strand_checks {
        use super::*;
        use crate::tx::lptoken_auth::tests::{blank, cur, line, root, ALICE, BOB, GW};
        use serde_json::{json, Value};

        const LSF_DEFAULT_RIPPLE: u64 = 0x0080_0000;
        const LSF_LOW_FREEZE: u64 = 0x0040_0000;
        const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
        /// gw sorts above alice and bob: its side of their lines is the high side.
        const LSF_HIGH_NO_RIPPLE: u64 = 0x0020_0000;

        fn tx(account: [u8; 20], tx_type: &str, fields: Value) -> TxFields {
            TxFields { account, tx_type: tx_type.into(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None, fields, inner_batch: false }
        }

        fn usd(v: &str) -> Value {
            json!({"currency": hex::encode_upper(cur("USD")), "issuer": hex::encode(GW), "value": v})
        }

        /// The whole pipeline on `st`, kept when it applied.
        fn apply(st: &mut LedgerState, t: &TxFields) -> (TxResult, bool) {
            let mut sb = Sandbox::new(st);
            let r = crate::tx::dispatch::apply_on_sandbox(t, &mut sb);
            crate::ledger::sandbox::apply_modifications(st, sb.into_modifications()).unwrap();
            r
        }

        /// gw (`gw_flags`) issues USD; alice holds 100 on a line flagged `alice_line`, bob holds none on one flagged
        /// `bob_line`; alice writes bob a check for 10 USD; then `after` is set on bob's line; bob cashes it for 10.
        /// The result, whether it applied, whether the check is still there, and bob's balance after.
        fn cash(gw_flags: u64, alice_line: u64, bob_line: u64, after: u64) -> (TxResult, bool, bool, Value) {
            let mut st = blank(&[]);
            root(&mut st, &GW, gw_flags, json!({}));
            root(&mut st, &ALICE, 0, json!({}));
            root(&mut st, &BOB, 0, json!({}));
            line(&mut st, &ALICE, &GW, cur("USD"), "100", alice_line);
            line(&mut st, &BOB, &GW, cur("USD"), "0", bob_line);
            let create = tx(ALICE, "CheckCreate", json!({"Destination": hex::encode(BOB), "SendMax": usd("10")}));
            assert_eq!(apply(&mut st, &create), (TxResult::Success, true));
            let lk = keylet::ripple_state_key(&BOB, &GW, &cur("USD"));
            if after != 0 {
                let mut l: Value = serde_json::from_slice(&Sandbox::new(&st).read(&lk).unwrap()).unwrap();
                l["Flags"] = json!(l["Flags"].as_u64().unwrap() | after);
                st.state_map.insert(lk, serde_json::to_vec(&l).unwrap()).unwrap();
            }
            let check_id = keylet::check_key(&ALICE, 1);
            let cash = tx(BOB, "CheckCash", json!({"CheckID": hex::encode_upper(check_id.0), "Amount": usd("10")}));
            let (r, applied) = apply(&mut st, &cash);
            let sb = Sandbox::new(&st);
            let bob_line: Value = serde_json::from_slice(&sb.read(&lk).unwrap()).unwrap();
            (r, applied, sb.exists(&check_id), bob_line["Balance"]["value"].clone())
        }

        /// (a) StepChecks.h:70-92 at 3.4.1 and 3.5.0 (checkNoRipple, DirectStepI::check's second step): gw, without
        /// lsfDefaultRipple, has NoRipple on its side of both alice's and bob's lines, so the default path through
        /// it is refused: terNO_RIPPLE, nothing applied, the check stays. NoRipple on one of the two lines only is
        /// no obstacle.
        #[test]
        fn an_issuer_with_no_ripple_on_both_lines_is_ter_no_ripple() {
            let (r, applied, check, _) = cash(0, LSF_HIGH_NO_RIPPLE, LSF_HIGH_NO_RIPPLE, 0);
            assert_eq!((r, applied, check), (TxResult::NoRipple, false, true));
            assert_eq!(r.code_str(), "terNO_RIPPLE");
            let (r, applied, check, bob) = cash(0, LSF_HIGH_NO_RIPPLE, 0, 0);
            assert_eq!((r, applied, check), (TxResult::Success, true, false));
            assert_eq!(bob, json!("10"));
        }

        /// (b) StepChecks.h:36-41 at 3.4.1 and 3.5.0 (checkFreeze of the gw → bob step): bob froze his own side of
        /// his USD line after the check was written; the strand is refused, terNO_LINE, nothing applied. gw's freeze
        /// of bob's line is CheckCash::preclaim's own tecFROZEN instead (isFrozen reads the issuer's side), the fee
        /// claimed; no freeze, the check is cashed.
        #[test]
        fn a_casher_that_froze_its_own_side_is_ter_no_line() {
            let (r, applied, check, bob) = cash(LSF_DEFAULT_RIPPLE, 0, 0, LSF_LOW_FREEZE);
            assert_eq!((r, applied, check), (TxResult::TerNoLine, false, true));
            assert_eq!(r.code_str(), "terNO_LINE");
            assert_eq!(bob, json!("0"));
            let (r, applied, check, _) = cash(LSF_DEFAULT_RIPPLE, 0, 0, LSF_HIGH_FREEZE);
            assert_eq!((r, applied, check), (TxResult::Frozen, true, true));
            let (r, applied, check, bob) = cash(LSF_DEFAULT_RIPPLE, 0, 0, 0);
            assert_eq!((r, applied, check, bob), (TxResult::Success, true, false, json!("10")));
        }
    }

    #[test]
    fn check_cancel_wrong_party() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let outsider = [0x03u8; 20];
        let state = make_state_with_accounts(&[
            (&sender, 50_000_000),
            (&dest, 10_000_000),
            (&outsider, 10_000_000),
        ]);

        let mut sandbox = Sandbox::new(&state);

        // Create a check
        let create_tx = TxFields {
            account: sender,
            tx_type: "CheckCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "SendMax": "5000000",
            }),
            inner_batch: false,
        };
        CheckCreateTransactor.do_apply(&create_tx, &mut sandbox);

        let check_key = keylet::check_key(&sender, 1);
        let check_id_hex = hex::encode(check_key.0);

        // An outsider tries to cancel — should fail
        let cancel_tx = TxFields {
            account: outsider,
            tx_type: "CheckCancel".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "CheckID": check_id_hex,
            }),
            inner_batch: false,
        };

        assert_eq!(
            CheckCancelTransactor.do_apply(&cancel_tx, &mut sandbox),
            TxResult::NoPermission
        );
        // Check should still exist
        assert!(sandbox.exists(&check_key));
    }
}
