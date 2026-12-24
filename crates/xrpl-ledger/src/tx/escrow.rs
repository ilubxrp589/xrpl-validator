//! Escrow transactions — EscrowCreate, EscrowFinish, EscrowCancel.
//!
//! EscrowCreate: lock XRP until a condition or time is met.
//! EscrowFinish: release locked XRP to the destination.
//! EscrowCancel: return locked XRP to the creator.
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

use crate::tx::sponsor;
use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Parse a hex-encoded 20-byte account ID from a JSON field.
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

/// Read the `OwnerCount` of an account from the sandbox, returning a mutable
/// JSON value and the key so callers can write it back after mutation.
fn read_account(
    sandbox: &Sandbox,
    account_id: &[u8; 20],
) -> Option<(serde_json::Value, xrpl_core::types::Hash256)> {
    let key = keylet::account_root_key(account_id);
    let data = sandbox.read(&key)?;
    let val: serde_json::Value = serde_json::from_slice(&data).ok()?;
    Some((val, key))
}

/// Read balance in drops from an AccountRoot JSON value.
fn balance_of(acct: &serde_json::Value) -> u64 {
    acct["Balance"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

/// `calculateAdditionalReserve`: how many entries an escrow counts for, one, or one for each 500 bytes of its code begun
/// (AlphaNet, `SmartEscrow`).
pub(crate) fn items(code: Option<&serde_json::Value>) -> u64 {
    const PER_ITEM: usize = 500;
    code.and_then(|c| c.as_str()).map_or(1, |c| (c.len() / 2).div_ceil(PER_ITEM).max(1) as u64)
}

/// Read OwnerCount from an AccountRoot JSON value.
fn owner_count_of(acct: &serde_json::Value) -> u64 {
    acct["OwnerCount"].as_u64().unwrap_or(0)
}

// ===========================================================================
// EscrowCreate
// ===========================================================================

/// EscrowCreate transactor — locks XRP in an Escrow ledger entry.
pub struct EscrowCreateTransactor;

impl EscrowCreateTransactor {
    fn amount_drops(tx: &TxFields) -> Option<u64> {
        match &tx.fields.get("Amount")? {
            serde_json::Value::String(s) => s.parse::<u64>().ok(),
            serde_json::Value::Number(n) => n.as_u64(),
            _ => None,
        }
    }

    fn destination(tx: &TxFields) -> Option<[u8; 20]> {
        parse_account_id(tx.fields.get("Destination")?)
    }

    /// The escrowed Amount as an IOU `(leg, value)` when it is not XRP.
    ///
    /// Token escrow (`featureTokenEscrow`) lets an Escrow hold an issued
    /// currency; the value is locked OFF the sender's trust line rather than
    /// deducted from its XRP. #105823810 6AB38288 escrows 3750000 STSH and we
    /// rejected it temBAD_AMOUNT, where mainnet built the escrow in 7 nodes.
    fn iou_amount(tx: &TxFields) -> Option<(crate::tx::offer::Leg, (u128, i32))> {
        let amt = tx.fields.get("Amount")?;
        if !amt.is_object() {
            return None;
        }
        let leg = crate::tx::offer::leg_of(amt)?;
        if leg.xrp {
            return None;
        }
        let v = keylet::amount_mant_exp(amt)?;
        (v.0 != 0).then_some((leg, v))
    }

    /// The escrowed Amount as an MPT `(issuance id, value)`.
    ///
    /// Finding 332 (devnet 5418986 161CF6C1 / 5419010 C892D928): TokenEscrow
    /// covers MPTs too — `escrowCreatePreflightHelper<MPTIssue>` — and we
    /// answered temBAD_AMOUNT because the amount is neither drops nor an
    /// issued currency. The value is locked ON the holder's MPToken
    /// (MPTAmount −, LockedAmount +) and mirrored on the issuance.
    fn mpt_amount(tx: &TxFields) -> Option<([u8; 24], u64)> {
        let amt = tx.fields.get("Amount")?;
        if !amt.is_object() || amt.get("mpt_issuance_id").is_none() {
            return None;
        }
        crate::tx::mpt::parse_mpt_amount(amt)
    }
}

impl Transactor for EscrowCreateTransactor {
    /// val-070: Format validation — no state access.
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "EscrowCreate" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }

        // Amount is XRP drops, or — under token escrow — an issued currency
        // or an MPT (finding 332: zero or past kMaxMpTokenAmount is
        // temBAD_AMOUNT, Escrow.cpp:114-116).
        if let Some(amt) = tx.fields.get("Amount").filter(|a| a.get("mpt_issuance_id").is_some()) {
            match crate::tx::mpt::parse_mpt_amount(amt) {
                Some((_, v)) if v > 0 && v <= crate::tx::mpt::MAX_MPT_AMOUNT => {}
                _ => return TxResult::BadAmount,
            }
        } else if Self::iou_amount(tx).is_none() {
            let amount = match Self::amount_drops(tx) {
                Some(a) => a,
                None => return TxResult::BadAmount,
            };
            if amount == 0 || amount > 100_000_000_000_000_000 {
                return TxResult::BadAmount;
            }
        }

        // Destination must be present and valid
        if Self::destination(tx).is_none() {
            return TxResult::Malformed;
        }

        // Finding 322 (testnet 20864035 fuzz cancelafter:past): at least one
        // timeout, and a CancelAfter that is strictly after FinishAfter —
        // temBAD_EXPIRATION either way (Escrow.cpp:151-159), judged before
        // the fix1571 "FinishAfter or Condition" rule below.
        let finish_after = tx.fields.get("FinishAfter").and_then(|v| v.as_u64());
        let cancel_after = tx.fields.get("CancelAfter").and_then(|v| v.as_u64());
        if finish_after.is_none() && cancel_after.is_none() {
            return TxResult::BadExpiration;
        }
        if let (Some(c), Some(f)) = (cancel_after, finish_after) {
            if c <= f {
                return TxResult::BadExpiration;
            }
        }
        // Must have at least FinishAfter or Condition (or both); on AlphaNet code will do, with a CancelAfter.
        let has_finish_after = finish_after.is_some();
        let has_condition = tx.fields.get("Condition").is_some();
        let has_code = tx.fields.get("Bytecode").is_some();
        if has_code && cancel_after.is_none() {
            return TxResult::BadExpiration;
        }
        if !has_finish_after && !has_condition && !has_code {
            return TxResult::Malformed;
        }
        if tx.fields.get("Data").is_some() && !has_code {
            return TxResult::Malformed;
        }
        // The Condition must deserialize (EscrowCreate.cpp:165-176 at 3.4.1,
        // :192-204 at 3.5.0; ungated): `Condition::deserialize` failing — any
        // type but PREIMAGE-SHA-256, bad DER, an empty blob — is temMALFORMED,
        // the last preflight check. Without it such an escrow was created and
        // could then never be finished.
        if let Some(c) = tx.fields.get("Condition") {
            if c.as_str().and_then(|h| hex::decode(h).ok()).and_then(|b| parse_preimage_condition(&b)).is_none() {
                return TxResult::Malformed;
            }
        }

        TxResult::Success
    }

    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if ["Bytecode", "Data"].iter().any(|f| tx.fields.get(*f).is_some()) && !crate::tx::alphanet::escrow_code_on(rules) {
            return TxResult::Disabled;
        }
        self.preflight(tx)
    }

    /// val-071: State validation — read-only checks.
    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        let acct_data = match sandbox.read(&acct_key) {
            Some(d) => d,
            None => return TxResult::NoAccount,
        };
        let acct: serde_json::Value = match serde_json::from_slice(&acct_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };

        // rippled checks the destination in TWO places and the order differs
        // by AMOUNT TYPE. `EscrowCreate::preclaim` requires it to exist
        // (tecNO_DST, EscrowCreate.cpp:344-346). `doApply` then does the
        // reserve and — ONLY for an XRP amount, `if (isXRP(amount))` — the
        // funding test (tecUNFUNDED), and only after that the tag test
        // (tecDST_TAG_NEEDED, :450-457). A TOKEN escrow therefore reaches the
        // tag test having had NO funding test at all.
        //
        // #106143718 `A3A1944D0A83` escrows 3160 XRPL (an IOU) to a
        // destination carrying lsfRequireDestTag with no DestinationTag.
        // Mainnet claims the fee with tecDST_TAG_NEEDED; we returned
        // tecUNFUNDED_PAYMENT from our own token-holding test, which rippled
        // does not perform at this point.
        let Some(dest_id) = Self::destination(tx) else {
            return TxResult::Malformed;
        };
        let Some(dst) = sandbox
            .read(&keylet::account_root_key(&dest_id))
            .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
        else {
            return TxResult::NoDst;
        };
        // A PSEUDO-ACCOUNT CANNOT RECEIVE AN ESCROW. rippled tests this
        // immediately after the tecNO_DST read and BEFORE the token helper and
        // the tag test (EscrowCreate.cpp:350-352), so it outranks every other
        // reason this transaction could fail — and it is deliberately NOT
        // amendment-gated, because every write to a discriminator field is.
        //
        // `isPseudoAccount` is "an AccountRoot carrying any field marked
        // `kSmdPseudoAccount`" (AccountRootHelpers.cpp:194-208). The SOTemplate
        // marks exactly three: `sfAMMID`, `sfVaultID`, `sfLoanBrokerID`
        // (sfields.macro:180, :203, :206). An AMM's own account is the one that
        // turns up on mainnet.
        //
        // #106331706 is FOUR EscrowCreates from one sender at consecutive
        // sequences, and this single rule accounts for all four. Two name AMM
        // accounts as Destination and mainnet refuses them fee-only (83398EAD
        // seq …659, 17D6DD3C seq …663); we created the escrows. The other two
        // then diverged on MUTATION COUNT in OPPOSITE directions — 3B106F32
        // 10 v 6 and 42CB3ACF 6 v 10, four objects shared between the extra and
        // missing lists — because the escrows we wrongly created consumed
        // owner-directory slots, so each later escrow landed on a different
        // PAGE than mainnet's. Two of the shared objects are DirectoryNodes
        // mid-chain (`idx=2/13`, `2/6`), which is what page placement depends
        // on. ⇒ a mut-count pair erring in both directions and sharing keys is
        // one misplacement, not two bugs.
        if crate::tx::misc::is_pseudo_root(&dst) {
            return TxResult::NoPermission;
        }
        let needs_tag = dst["Flags"].as_u64().unwrap_or(0) & 0x0002_0000 != 0
            && tx.fields.get("DestinationTag").is_none();

        // A token escrow locks the issued currency off the sender's trust
        // line, so its XRP only has to cover the fee. The rules here are
        // `escrowCreatePreclaimHelper<Issue>` (EscrowCreate.cpp:189-257), in
        // rippled's order — and ALL of them run in preclaim, before the
        // doApply-stage time and tag tests below.
        if let Some((leg, want)) = Self::iou_amount(tx) {
            use crate::tx::offer as ox;
            // The issuer cannot escrow its own IOU (:199-201).
            if leg.issuer == tx.account {
                return TxResult::NoPermission;
            }
            // The issuer must be there (finding 442) and have opted into trust-line locking (:203-208).
            {
                let Some(iss) = ox::json_at(sandbox, &keylet::account_root_key(&leg.issuer)) else {
                    return TxResult::NoIssuer;
                };
                let iss_flags = iss["Flags"].as_u64().unwrap_or(0);
                if iss_flags & 0x4000_0000 == 0 && !crate::tx::alphanet::lockable_anyway(sandbox, &leg.issuer, &iss) {
                    // lsfAllowTrustLineLocking
                    return TxResult::NoPermission;
                }
                // The sender must have a line at all (:210-213).
                let lkey = keylet::ripple_state_key(&tx.account, &leg.issuer, &leg.cur);
                let Some(line) = ox::json_at(sandbox, &lkey) else {
                    return TxResult::NoLine;
                };
                // Finding 442: a line on which the issuer holds the sender's money (:85-90), asked before the authorization.
                let (neg, bal) = ox::signed_value(&line["Balance"]);
                let party_holds = if tx.account < leg.issuer { !neg } else { neg };
                if bal.0 > 0 && !party_holds {
                    return TxResult::NoPermission;
                }
                // Frozen sender or destination is tecFROZEN (:233-238):
                // the issuer's global freeze, or the ISSUER's side of that
                // party's line. The destination needs no line — only a
                // present-and-frozen one condemns. (The canAdd precision test,
                // :252-256, follows the funds test below.)
                //
                // Before the freeze tests, Legacy `requireAuth` on the sender
                // and then on the destination (:225-231): under the issuer's
                // RequireAuth an existing line without the issuer-side auth bit
                // is tecNO_AUTH and a missing one tecNO_LINE.
                for who in [&tx.account, &dest_id] {
                    if let Some(t) = ox::require_auth_ter(sandbox, &leg, who, false) {
                        if t != TxResult::Success {
                            return t;
                        }
                    }
                }
                let issuer_side = |who: &[u8; 20]| -> u64 {
                    if &leg.issuer > who { 0x0080_0000 } else { 0x0040_0000 }
                };
                let frozen = |who: &[u8; 20]| -> bool {
                    if iss_flags & 0x0040_0000 != 0 {
                        return true; // lsfGlobalFreeze
                    }
                    ox::json_at(sandbox, &keylet::ripple_state_key(who, &leg.issuer, &leg.cur))
                        .map(|l| l["Flags"].as_u64().unwrap_or(0) & issuer_side(who) != 0)
                        .unwrap_or(false)
                };
                if frozen(&tx.account) || frozen(&dest_id) {
                    return TxResult::Frozen;
                }
                // Funds under IgnoreFreeze (:240-250): non-positive holdings
                // or holdings short of the amount are tecINSUFFICIENT_FUNDS —
                // NOT tecUNFUNDED_PAYMENT, which this path used to answer
                // (and answered wrongly even for FUNDED senders whenever the
                // line was missing from the sandbox; the probe hydrates it
                // now).
                if !(party_holds && bal.0 > 0)
                    || ox::me_cmp(bal, want) == std::cmp::Ordering::Less
                {
                    return TxResult::InsufficientFunds;
                }
                // `canAdd(spendableAmount, amount)` (EscrowCreate.cpp:254-256,
                // STAmount.cpp:487-498): an amount the holding cannot absorb
                // back without losing more than 1e-4 of either is
                // tecPRECISION_LOSS.
                if !can_add_iou(bal, want) {
                    return TxResult::PrecisionLoss;
                }
            }
        }

        // Finding 332: `escrowCreatePreclaimHelper<MPTIssue>` (Escrow.cpp:
        // 284-364), in rippled's order. The issuer of an MPT is embedded in
        // its id (bytes 4..24), which is what `amount.getIssuer()` reads.
        if let Some((mptid, want)) = Self::mpt_amount(tx) {
            use crate::tx::mpt as mp;
            let id_issuer: [u8; 20] = mptid[4..24].try_into().expect("24-byte id");
            if id_issuer == tx.account {
                return TxResult::NoPermission;
            }
            let ikey = keylet::mpt_issuance_key(&mptid);
            let Some(issuance) = mp::json_at(sandbox, &ikey) else {
                return TxResult::ObjectNotFound;
            };
            let iflags = issuance["Flags"].as_u64().unwrap_or(0);
            if iflags & mp::LSF_MPT_CAN_ESCROW == 0 {
                return TxResult::NoPermission;
            }
            if mp::issuance_issuer(&issuance) != Some(id_issuer) {
                return TxResult::NoPermission;
            }
            let tkey = keylet::mptoken_key(&ikey, &tx.account);
            let Some(token) = mp::json_at(sandbox, &tkey) else {
                return TxResult::ObjectNotFound;
            };
            for who in [&tx.account, &dest_id] {
                if let Some(t) = mp::require_auth_weak(sandbox, &ikey, &issuance, who) {
                    return t;
                }
            }
            for who in [&tx.account, &dest_id] {
                if mp::any_frozen(sandbox, &ikey, &issuance, &[who]) {
                    return TxResult::Locked;
                }
            }
            let transferable = mp::can_transfer_ter(sandbox, &issuance, &tx.account, &dest_id);
            if transferable != TxResult::Success {
                return transferable;
            }
            // accountHolds(IGNORE_FREEZE, IGNORE_AUTH) = the token's MPTAmount.
            let locked = crate::tx::alphanet::ballots::locked(sandbox, &token);
            let spendable = mp::dec_field(&token, "MPTAmount").saturating_sub(locked);
            if spendable == 0 || spendable < want {
                return TxResult::InsufficientFunds;
            }
        }

        if let Err(refused) = crate::tx::alphanet::may_escrow_code(tx, sandbox) {
            return refused;
        }

        // doApply's FIRST act (EscrowCreate.cpp:422-428): a CancelAfter or
        // FinishAfter already at-or-before the parent close time is
        // tecNO_PERMISSION — `after(closeTime, mark)` is strictly `>`
        // (View.cpp:559-562), and the harness header's close_time IS the
        // parent's close. It outranks the XRP funding test and the tag test,
        // both later in doApply.
        //
        // The 14-specimen burst (#106261496/582/583, e.g. C9BB730F) is one
        // bot creating escrows with near-immediate FinishAfter and losing
        // the race — parent close 63-92s past BOTH marks, senders fully
        // funded (1e9 held against 3438 wanted). #617051F3 pins the order:
        // its destination also demands a tag, and mainnet still answers
        // NO_PERMISSION.
        let close = sandbox.base().close_time() as u64;
        for f in ["CancelAfter", "FinishAfter"] {
            if let Some(mark) = tx.fields.get(f).and_then(|v| v.as_u64()) {
                if close > mark {
                    return TxResult::NoPermission;
                }
            }
        }

        // F85 — EscrowCreate::doApply (Escrow.cpp:496-506) judges the
        // post-fee balance (mSourceBalance) against the reserve for
        // OwnerCount + 1 — the escrow about to exist — BEFORE anything else:
        // tecINSUFFICIENT_RESERVE for XRP and token escrows alike; then, for an
        // XRP amount only, mSourceBalance < reserve + amount is tecUNFUNDED.
        // The destination tests (tag) come after both. #106703533 F84D3EB3:
        // 1000 drops from an account with 96 objects and 20274654 drops —
        // reserve(97) = 20400000, mainnet refuses; we escrowed it.
        let post_fee = balance_of(&acct).saturating_sub(tx.account_fee());
        // Finding 416 — doApply peeks the AccountRoot after consumeSeqProxy
        // has deleted a spending Ticket (EscrowCreate.cpp:431-445); judged
        // here in preclaim, the spent ticket comes off first. Testnet campaign
        // 26 B esc1-esc3: OC 4/5 with a ticket needs reserve(OC), not
        // reserve(OC + 1) — the network escrows (or, short of reserve +
        // amount, answers tecUNFUNDED) where we said tecINSUFFICIENT_RESERVE.
        let adds = items(tx.fields.get("Bytecode")) as i64;
        let spent = crate::tx::alphanet::proposals::spent(tx, sandbox);
        let by = sponsor::payer(tx, &tx.account);
        let short = match by {
            None => post_fee < sponsor::reserve(sandbox, &acct, adds - spent, 0),
            Some(_) => sponsor::check_before_fee(sandbox, tx, &tx.account, post_fee, by, adds, TxResult::InsufficientReserve).is_err(),
        };
        if short {
            return TxResult::InsufficientReserve;
        }
        // The sponsor pays for the new entry, and never for the XRP it locks.
        let reserve = sponsor::reserve(sandbox, &acct, if by.is_some() { 0 } else { adds } - spent, 0);
        if Self::iou_amount(tx).is_some() || Self::mpt_amount(tx).is_some() {
            if needs_tag {
                return TxResult::DstTagNeeded;
            }
            return TxResult::Success;
        }
        let amount = Self::amount_drops(tx).unwrap_or(0);
        if post_fee < reserve.saturating_add(amount) {
            return TxResult::Unfunded;
        }
        // XRP escrow: the funding test comes FIRST, then the tag test.
        if needs_tag {
            return TxResult::DstTagNeeded;
        }

        TxResult::Success
    }

    /// val-072: Apply — deduct amount, create Escrow object, increment OwnerCount.
    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let iou = Self::iou_amount(tx);
        let mpt = Self::mpt_amount(tx);
        let amount = match (&iou, &mpt, Self::amount_drops(tx)) {
            (Some(_), _, _) | (_, Some(_), _) => 0, // token escrow moves no XRP
            (None, None, Some(a)) => a,
            (None, None, None) => return TxResult::BadAmount,
        };
        let dest_id = match Self::destination(tx) {
            Some(d) => d,
            None => return TxResult::Malformed,
        };

        // --- Sender: deduct amount and increment OwnerCount ---
        let sender_key = keylet::account_root_key(&tx.account);
        let sender_data = match sandbox.read(&sender_key) {
            Some(d) => d,
            None => return TxResult::NoAccount,
        };
        let mut sender: serde_json::Value = match serde_json::from_slice(&sender_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };

        let sender_balance = balance_of(&sender);
        if iou.is_none() && mpt.is_none() {
            if sender_balance < amount {
                return TxResult::UnfundedPayment;
            }
            sender["Balance"] = serde_json::Value::String((sender_balance - amount).to_string());
        }

        sandbox.write(sender_key, serde_json::to_vec(&sender).expect("serializing valid JSON Value"));
        let by = sponsor::payer(tx, &tx.account);
        sponsor::owner_count(sandbox, &tx.account, by, items(tx.fields.get("Bytecode")) as i64);

        // --- Create the Escrow ledger entry ---
        // rippled keys the escrow AND stamps the object with getSeqValue()
        // (Escrow.cpp:531+544) — the tx sequence, or the ticket sequence for
        // a ticketed create. The object carried no Sequence at all until
        // 2026-08-31 (live shadow #106674441: ours 114B vs canonical 119B,
        // diff @8 = exactly the missing 0x24 UInt32).
        let seq_value = if tx.uses_ticket() { tx.ticket_seq.unwrap_or(0) } else { tx.sequence };
        let escrow_key = keylet::escrow_key(&tx.account, seq_value);

        let mut escrow = serde_json::json!({
            "LedgerEntryType": "Escrow",
            "Flags": 0,
            "Account": hex::encode(tx.account),
            "Sequence": seq_value,
            "Destination": hex::encode(dest_id),
            "Amount": if iou.is_some() || mpt.is_some() {
                tx.fields["Amount"].clone()
            } else {
                serde_json::Value::String(amount.to_string())
            },
        });

        sponsor::mark(&mut escrow, "Sponsor", by);
        // Optional fields
        for f in ["FinishAfter", "CancelAfter", "Condition", "SourceTag", "DestinationTag", "Bytecode", "Data"] {
            if let Some(v) = tx.fields.get(f) {
                escrow[f] = v.clone();
            }
        }

        // An escrow is listed in every directory that needs to find it
        // (EscrowCreate.cpp doApply): always the sender's; the destination's
        // unless it is a self-send; and, for an IOU, the ISSUER's — "added to
        // the issuer's owner directory to help track the total locked
        // balance". The object stores each hint (byte census: our Escrow
        // lacked Flags AND DestinationNode — 14 bytes short of mainnet's
        // blob). The destination-root touch in the meta is threadOwners.
        let owner_node =
            crate::ledger::directory::owner_dir_insert(sandbox, &tx.account, &escrow_key);
        escrow["OwnerNode"] = serde_json::Value::String(format!("{owner_node:x}"));
        if dest_id != tx.account {
            let dn = crate::ledger::directory::owner_dir_insert(sandbox, &dest_id, &escrow_key);
            escrow["DestinationNode"] = serde_json::Value::String(format!("{dn:x}"));
        }
        if let Some((leg, want)) = iou {
            // Finding 164 (#106758324 330B52F56E04, r4uNAZYC2k escrowing 10
            // BST whose issuer charges 1.08): a token escrow snapshots the
            // issuer's transfer rate at creation — `(*slep)[sfTransferRate]
            // = transferRate(view, amount).value` when it is not parity
            // (EscrowCreate.cpp:497-499) — and EscrowFinish delivers against
            // the LESSER of that snapshot and the rate then in force. Our
            // object carried no rate (five bytes short) and the finish
            // credited the full 10 where mainnet credits 9.2592592592593.
            if let Some(rate) = crate::tx::offer::transfer_rate(sandbox, &leg) {
                if rate != 1_000_000_000 {
                    escrow["TransferRate"] = serde_json::Value::from(rate);
                }
            }
            // AlphaNet: the escrow opts a pool's, or nobody's, tokens in; and an issuer that is no person has no list.
            let issuer = crate::tx::offer::json_at(sandbox, &keylet::account_root_key(&leg.issuer));
            if let Some(mut root) = issuer.clone().filter(|r| crate::tx::alphanet::lockable_anyway(sandbox, &leg.issuer, r)) {
                root["Flags"] = serde_json::Value::from(root["Flags"].as_u64().unwrap_or(0) | 0x4000_0000);
                crate::tx::offer::put_json(sandbox, keylet::account_root_key(&leg.issuer), &root);
            }
            let unlisted = issuer.is_some_and(|r| crate::tx::alphanet::unlisted_issuer(sandbox, &r));
            if leg.issuer != tx.account && leg.issuer != dest_id && !unlisted {
                let inode =
                    crate::ledger::directory::owner_dir_insert(sandbox, &leg.issuer, &escrow_key);
                escrow["IssuerNode"] = serde_json::Value::String(format!("{inode:x}"));
            }
            // Lock the tokens: they leave the sender's line and are held by the
            // escrow object itself, so no counterparty is credited
            // (`escrowLockApplyHelper`). #105823810's sender goes from holding
            // 92500000 STSH to 88750000 — exactly the escrowed 3750000.
            crate::tx::offer::line_adjust(sandbox, &tx.account, &leg, want, false);
        }
        if let Some((mptid, want)) = mpt {
            // Finding 332: the MPT rate snapshot is the issuance's TransferFee
            // (View.cpp:851), stored when not parity; no IssuerNode — "the
            // locked balance is already stored directly in the
            // MPTokenIssuance object" (Escrow.cpp:580-583); then
            // `rippleLockEscrowMPT`.
            use crate::tx::mpt as mp;
            let ikey = keylet::mpt_issuance_key(&mptid);
            if let Some(issuance) = mp::json_at(sandbox, &ikey) {
                let rate = mp::issuance_transfer_rate(&issuance);
                if rate != 1_000_000_000 {
                    escrow["TransferRate"] = serde_json::Value::from(rate);
                }
            }
            let r = mp::lock_escrow(sandbox, &ikey, &tx.account, want);
            if r != TxResult::Success {
                return r;
            }
        }
        sandbox.write(escrow_key, serde_json::to_vec(&escrow).expect("serializing valid JSON Value"));

        TxResult::Success
    }
}

// ===========================================================================
// EscrowFinish
// ===========================================================================

/// EscrowFinish transactor — releases locked XRP to the destination.
/// The escrowed Amount off the ESCROW OBJECT as an IOU `(leg, value)`.
///
/// `EscrowCreate::iou_amount` reads the TRANSACTION, which is no use to Finish
/// and Cancel — those carry only `Owner` + `OfferSequence`, so the amount has
/// to come from the ledger entry. Both of them parsed `Amount` as
/// `as_str().parse::<u64>()` and fell back to `unwrap_or(0)`, which is how a
/// token escrow silently released NOTHING.
fn escrow_iou(escrow: &serde_json::Value) -> Option<(crate::tx::offer::Leg, (u128, i32))> {
    let amt = escrow.get("Amount")?;
    if !amt.is_object() {
        return None;
    }
    let leg = crate::tx::offer::leg_of(amt)?;
    if leg.xrp {
        return None;
    }
    let v = keylet::amount_mant_exp(amt)?;
    (v.0 != 0).then_some((leg, v))
}

/// Unlink an escrow from every directory `EscrowCreate` filed it in, and touch
/// the destination the way creation does. The mirror of the three
/// `owner_dir_insert` calls there: always the owner's, the destination's unless
/// self-sent, and — for a token escrow — the ISSUER's.
///
/// A real token escrow carries all three hints, e.g. #106179351's
/// `E7CFE233788C`: `OwnerNode "7"`, `DestinationNode "0"`, `IssuerNode "92"`.
/// Neither Finish nor Cancel removed ANY directory entry before this.
/// The escrowed Amount off the ESCROW OBJECT as an MPT `(issuance id, value)`.
fn escrow_mpt(escrow: &serde_json::Value) -> Option<([u8; 24], u64)> {
    let amt = escrow.get("Amount")?;
    if !amt.is_object() || amt.get("mpt_issuance_id").is_none() {
        return None;
    }
    crate::tx::mpt::parse_mpt_amount(amt)
}

/// Finding 332 — `escrowUnlockApplyHelper<MPTIssue>` (Escrow.cpp:955-1017),
/// the part that DECIDES before anything is written: the receiver's MPToken
/// is created when the destination finishes its own escrow (reserve at
/// OwnerCount + 1 on the prior balance, `createMPToken`, OwnerCount + 1 on
/// `dest`), a still-missing token is tecNO_PERMISSION, and the net is the
/// gross less the transfer fee at the LESSER of the snapshot and the
/// issuance's rate — issuer endpoints pay none. Returns
/// `(issuance key, net, gross)`; the caller runs `unlock_escrow`.
fn mpt_unlock_plan(
    sandbox: &mut Sandbox,
    tx: &TxFields,
    mptid: [u8; 24],
    want: u64,
    owner_id: &[u8; 20],
    dest_id: &[u8; 20],
    dest: &mut serde_json::Value,
    create_asset: bool,
    prior_balance: u64,
    locked_rate: u64,
) -> Result<(xrpl_core::types::Hash256, u64, u64), TxResult> {
    use crate::tx::mpt as mp;
    let ikey = keylet::mpt_issuance_key(&mptid);
    let Some(issuance) = mp::json_at(sandbox, &ikey) else {
        return Err(TxResult::ObjectNotFound);
    };
    let Some(issuer) = mp::issuance_issuer(&issuance) else {
        return Err(TxResult::Malformed);
    };
    let dest_is_issuer = *dest_id == issuer;
    let owner_is_issuer = *owner_id == issuer;
    let tkey = keylet::mptoken_key(&ikey, dest_id);
    if !sandbox.exists(&tkey) && create_asset && !dest_is_issuer {
        sponsor::check(sandbox, tx, dest_id, prior_balance, sponsor::payer(tx, dest_id), 1, 0, TxResult::InsufficientReserve)?;
        mp::create_mptoken(sandbox, &ikey, &mptid, dest_id);
        sponsor::owner_count(sandbox, dest_id, None, 1);
        sponsor::pays(sandbox, &tkey, dest_id, sponsor::payer(tx, dest_id), 1);
        *dest = crate::tx::offer::json_at(sandbox, &keylet::account_root_key(dest_id)).unwrap_or_default();
    }
    if !sandbox.exists(&tkey) && !dest_is_issuer {
        return Err(TxResult::NoPermission);
    }
    let mut locked = locked_rate;
    let now = mp::issuance_transfer_rate(&issuance);
    if now < locked {
        locked = now;
    }
    let net = if !owner_is_issuer && !dest_is_issuer && locked != 1_000_000_000 {
        // Finding 338 (devnet 5423379 082003AB, 100 units at a 10% fee →
        // 90): the 3.4.0 RELEASE gates the MPT fee on fixCleanup3_4_0 —
        // "MPTs are integral, so round the delivered amount down":
        // `mulRatio(amount, parity, lockedRate, false)`; before it, the
        // divideRound-up delivery (91). Mainnet has not enabled the
        // amendment (2026-09-18); the rule follows the ledger's own
        // Amendments singleton, as fixCleanup3_3_0 does.
        if crate::ledger::amendments::fix_cleanup_3_4_0(sandbox) {
            ((want as u128 * 1_000_000_000u128) / locked as u128) as u64
        } else if crate::ledger::amendments::fix_cleanup_3_5_0(sandbox) {
            // 3.5.0-rc1 STAmount.cpp:1670-1685: divRound with an MPT operand
            // takes the Number path under fixCleanup3_5_0 (as under
            // MPTokensV2) — the quotient at Upward, materialised at Upward.
            crate::tx::mpt::mpt_divide_round_up_number(want, locked).unwrap_or(want)
        } else {
            // Finding 371 (campaign 18 6-12 / 6-14): divideRound's legacy
            // canonicalizeRound, not a ceiling — 73 @1.25% delivers 72, and
            // 1.5e15 @50% delivers 1e15 + 1.
            // A quotient past 64 bits throws in muldivRound: tefEXCEPTION (fix350/b R11).
            crate::tx::mpt::mpt_divide_round_up_legacy(want, locked).ok_or(TxResult::TefException)?
        }
    } else {
        want
    };
    Ok((ikey, net, want))
}

/// Finding 444: the owner's and the destination's directories, which both Finish and Cancel leave BEFORE what the escrow held arrives: a line or a
/// token that begins with it is filed after. The issuer's comes last (`escrow_leave_issuer`).
/// `mark_destination`: EscrowFinish's `view().update(sled)` (EscrowFinish.cpp, after the credit) marks the
/// destination's root as modified whatever the credit did to it; EscrowCancel never touches it.
fn escrow_leave_parties(
    sandbox: &mut Sandbox,
    escrow: &serde_json::Value,
    escrow_key: &xrpl_core::types::Hash256,
    owner_id: &[u8; 20],
    mark_destination: bool,
) {
    use crate::ledger::directory::owner_dir_remove;
    let dirnum = |k: &str| escrow.get(k).map(crate::tx::offer::dirnum);
    owner_dir_remove(sandbox, owner_id, escrow_key, dirnum("OwnerNode"), true);

    let dest_id = escrow.get("Destination").and_then(parse_account_id);
    if let Some(d) = dest_id {
        if d != *owner_id {
            owner_dir_remove(sandbox, &d, escrow_key, dirnum("DestinationNode"), true);
            // The destination's root is in the meta either way: threadOwners threads it for the deleted escrow
            // (#106179351's third AccountRoot, no FinalFields). Only a finish also marks it written, which gives
            // it FinalFields when that threading happens before rippled's loop reaches it; a cancel leaves it a
            // threading-only node (mainnet #107656021 1458D55C06B4: C912D4EF, no FinalFields).
            if mark_destination {
                let dkey = keylet::account_root_key(&d);
                if let Some(b) = sandbox.read(&dkey) {
                    sandbox.write(dkey, b);
                }
            }
        }
    }
}

/// The issuer's directory, of a token escrow, after the credit.
fn escrow_leave_issuer(sandbox: &mut Sandbox, escrow: &serde_json::Value, escrow_key: &xrpl_core::types::Hash256, owner_id: &[u8; 20]) {
    let Some((leg, _)) = escrow_iou(escrow) else { return };
    if leg.issuer != *owner_id && Some(leg.issuer) != escrow.get("Destination").and_then(parse_account_id) {
        let node = escrow.get("IssuerNode").map(crate::tx::offer::dirnum);
        crate::ledger::directory::owner_dir_remove(sandbox, &leg.issuer, escrow_key, node, true);
    }
}

/// Whether a line, as the receiver's, would hold more than its limit with so much more on it (`escrowUnlockApplyHelper`).
fn line_over_limit(line: &serde_json::Value, receiver: &[u8; 20], issuer: &[u8; 20], more: (u128, i32)) -> bool {
    use crate::tx::offer::{me_cmp, signed_value, stamount_signed_add_checked};
    let low = receiver < issuer;
    let limit = signed_value(&line[if low { "LowLimit" } else { "HighLimit" }]).1;
    let (neg, held) = signed_value(&line["Balance"]);
    let Some((neg, held)) = stamount_signed_add_checked(if low { neg } else { !neg }, held, false, more) else {
        crate::flow::exception::throw_overflow(); // `lineBalance += finalAmt` (finding 482)
        return true;
    };
    !neg && me_cmp(held, limit).is_gt()
}

/// rippled's crypto-conditions, PREIMAGE-SHA-256 only (`Condition::deserialize`,
/// `Fulfillment::deserialize`, `PreimageSha256`, `validate` — Condition.cpp,
/// Fulfillment.cpp, detail/PreimageSha256.h, detail/utils.h). Every other type
/// (prefix, threshold, RSA, ed25519) is unsupported by rippled too.
///
/// DER as rippled parses it: a preamble byte (class bits, constructed bit,
/// tag < 31) and a length (short, or long-form with a byte count; a long-form
/// length that comes to 0 is refused — [`der_preamble`]).
///   condition   = A0 <len> 80 20 <32-byte fingerprint> 81 <n> <cost>, at
///                 most 128 bytes, cost at most 128, nothing trailing;
///   fulfillment = A0 <len> 80 <n> <preimage>, at most 256 bytes, the outer
///                 length exactly the buffer, the preimage at most 128 bytes.
/// A fulfillment satisfies a condition when sha256(preimage) is the
/// fingerprint and the preimage's length is the cost.
///
/// `der::parsePreamble` (include/xrpl/conditions/detail/utils.h:85-140, the
/// same at 3.4.1 and 3.5.0), its checks in its order. Each failure is an
/// error code there (all of them fail the parse) and None here.
fn der_preamble(s: &mut &[u8]) -> Option<(u8, u8, usize)> {
    if s.len() < 2 {
        return None; // ShortPreamble
    }
    let ty = s[0] & 0xE0;
    let tag = s[0] & 0x1F;
    if tag == 0x1F {
        return None; // LongTag: unsupported
    }
    let mut len = s[1] as usize;
    *s = &s[2..];
    if len & 0x80 != 0 {
        // Long form: the low seven bits count the length's bytes.
        let cnt = len & 0x7F;
        if cnt == 0 {
            return None; // MalformedEncoding
        }
        if cnt > 8 {
            return None; // LargeSize: more bytes than sizeof(std::size_t)
        }
        if cnt > s.len() {
            return None; // ShortPreamble
        }
        len = 0;
        for &b in &s[..cnt] {
            len = (len << 8) | b as usize;
        }
        *s = &s[cnt..];
        if len == 0 {
            // MalformedEncoding (utils.h:121-125): a long-form length of 0, as
            // in the fulfillment A0 03 80 81 00 (an empty preimage spelled with
            // a one-byte long-form length). The short form A0 02 80 00 parses.
            return None;
        }
    }
    Some((ty, tag, len))
}

fn der_context_primitive(ty: u8) -> bool {
    ty & 0x20 == 0 && ty & 0xC0 == 0x80
}

/// The fingerprint and cost of a PREIMAGE-SHA-256 condition, or None when
/// rippled's `Condition::deserialize` would fail.
pub(crate) fn parse_preimage_condition(c: &[u8]) -> Option<([u8; 32], u32)> {
    if c.is_empty() || c.len() > 128 {
        return None;
    }
    let mut s = c;
    let (ty, tag, len) = der_preamble(&mut s)?;
    if ty & 0x20 == 0 || ty & 0xC0 != 0x80 || tag != 0 || len > s.len() {
        return None;
    }
    let (mut payload, rest) = s.split_at(len);
    if !rest.is_empty() {
        return None; // trailing garbage
    }
    let (ty, tag, len) = der_preamble(&mut payload)?;
    if !der_context_primitive(ty) || tag != 0 || len != 32 || payload.len() < 32 {
        return None;
    }
    let mut fp = [0u8; 32];
    fp.copy_from_slice(&payload[..32]);
    payload = &payload[32..];
    let (ty, tag, len) = der_preamble(&mut payload)?;
    if !der_context_primitive(ty) || tag != 1 || len == 0 || len > 5 || len > payload.len() {
        return None;
    }
    let int = &payload[..len];
    if int[0] & 0x80 != 0 || (len == 5 && int[0] != 0) {
        return None;
    }
    let mut cost: u64 = 0;
    for &b in int {
        cost = (cost << 8) | b as u64;
    }
    if !payload[len..].is_empty() || cost > 128 {
        return None;
    }
    Some((fp, cost as u32))
}

/// The preimage of a PREIMAGE-SHA-256 fulfillment, or None when rippled's
/// `Fulfillment::deserialize` would fail.
pub(crate) fn parse_preimage_fulfillment(f: &[u8]) -> Option<Vec<u8>> {
    if f.is_empty() {
        return None;
    }
    let mut s = f;
    let (ty, tag, len) = der_preamble(&mut s)?;
    if ty & 0x20 == 0 || ty & 0xC0 != 0x80 || tag != 0 || len != s.len() || len > 256 {
        return None;
    }
    let (ty, tag, len) = der_preamble(&mut s)?;
    if !der_context_primitive(ty) || tag != 0 || len != s.len() || len > 128 {
        return None;
    }
    Some(s.to_vec())
}

/// rippled `checkCondition(fulfillment, condition)` (EscrowFinish.cpp:48-61):
/// both parse, and `validate` — same type, the fulfillment's derived
/// condition (fingerprint = sha256(preimage), cost = its length) equals the
/// stated one.
pub(crate) fn check_condition(fulfillment: &[u8], condition: &[u8]) -> bool {
    use sha2::{Digest, Sha256};
    let (Some((fp, cost)), Some(preimage)) = (parse_preimage_condition(condition), parse_preimage_fulfillment(fulfillment)) else {
        return false;
    };
    let digest: [u8; 32] = Sha256::digest(&preimage).into();
    digest == fp && cost as usize == preimage.len()
}

pub struct EscrowFinishTransactor;

impl EscrowFinishTransactor {
    fn owner(tx: &TxFields) -> Option<[u8; 20]> {
        parse_account_id(tx.fields.get("Owner")?)
    }

    fn offer_sequence(tx: &TxFields) -> Option<u32> {
        tx.fields
            .get("OfferSequence")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
    }
}

impl Transactor for EscrowFinishTransactor {
    /// val-073: Format validation.
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "EscrowFinish" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if Self::owner(tx).is_none() {
            return TxResult::Malformed;
        }
        if Self::offer_sequence(tx).is_none() {
            return TxResult::Malformed;
        }
        // A Condition needs a Fulfillment and vice versa (EscrowFinish.cpp:74-80).
        if tx.fields.get("Condition").is_some() != tx.fields.get("Fulfillment").is_some() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    /// fixCleanup3_5_0 (EscrowFinish.cpp:141-163 at tag 3.5.0,
    /// `preflightSigValidated`): with both fields present, a pair that fails
    /// `checkCondition` is temMALFORMED when the Condition itself does not
    /// deserialize (rc1, :147-152), or — new in final (B-N1, 89ebe442c,
    /// :154-162) — when the Fulfillment does not (`Fulfillment::deserialize`,
    /// which also refuses a payload over kMaxSerializedFulfillment, 256
    /// bytes). Only a parsed pair reaches doApply's tecCRYPTOCONDITION_ERROR.
    /// A condition or fulfillment that fails to parse always fails the
    /// check, so the parses alone decide.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        let basic = self.preflight(tx);
        if basic != TxResult::Success {
            return basic;
        }
        if crate::ledger::amendments::fix_cleanup_3_5_0(rules) {
            if let (Some(c), Some(f)) = (tx.fields.get("Condition"), tx.fields.get("Fulfillment")) {
                let blob = |v: &serde_json::Value| v.as_str().and_then(|h| hex::decode(h).ok());
                if blob(c).and_then(|b| parse_preimage_condition(&b)).is_none() {
                    return TxResult::Malformed;
                }
                if blob(f).and_then(|b| parse_preimage_fulfillment(&b)).is_none() {
                    return TxResult::Malformed;
                }
            }
        }
        TxResult::Success
    }

    /// val-074: State validation — escrow must exist.
    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        // Finding 349 (devnet #5488110 32C544D4, an EscrowFinish naming a
        // credential that does not exist): `credentials::valid` is the FIRST
        // thing EscrowFinish::preclaim does (EscrowFinish.cpp:196-201) —
        // tecBAD_CREDENTIALS, where we fell through to tecNO_PERMISSION.
        let cv = crate::tx::credential::credentials_valid(sandbox, tx, &tx.account);
        if cv != TxResult::Success {
            return cv;
        }
        let owner_id = match Self::owner(tx) {
            Some(id) => id,
            None => return TxResult::Malformed,
        };
        let offer_seq = match Self::offer_sequence(tx) {
            Some(s) => s,
            None => return TxResult::Malformed,
        };
        let esc_key = keylet::escrow_key(&owner_id, offer_seq);

        if !sandbox.exists(&esc_key) {
            // rippled Escrow: a missing escrow is tecNO_TARGET, not tecNO_ENTRY
            return TxResult::NoTarget;
        }

        if let Err(refused) = crate::tx::alphanet::may_run_escrow_code(tx, sandbox, &esc_key) {
            return refused;
        }

        // Finding 332: `escrowFinishPreclaimHelper<MPTIssue>` (Escrow.cpp:
        // 741-772) — the destination, unless it is the issuer, must pass the
        // issuance's weak auth and not be frozen.
        if let Some(escrow) = crate::tx::offer::json_at(sandbox, &esc_key) {
            if let Some((mptid, _)) = escrow_mpt(&escrow) {
                use crate::tx::mpt as mp;
                let id_issuer: [u8; 20] = mptid[4..24].try_into().expect("24-byte id");
                let dest_id = escrow.get("Destination").and_then(parse_account_id).unwrap_or(owner_id);
                if dest_id != id_issuer {
                    let ikey = keylet::mpt_issuance_key(&mptid);
                    let Some(issuance) = mp::json_at(sandbox, &ikey) else {
                        return TxResult::ObjectNotFound;
                    };
                    if let Some(t) = mp::require_auth_weak(sandbox, &ikey, &issuance, &dest_id) {
                        return t;
                    }
                    if mp::any_frozen(sandbox, &ikey, &issuance, &[&dest_id]) {
                        return TxResult::Locked;
                    }
                }
            }
            // `escrowFinishPreclaimHelper<Issue>` (EscrowFinish.cpp:141-160):
            // unless the destination is the issuer, Legacy `requireAuth` on the
            // destination (an existing but unauthorized line is tecNO_AUTH, a
            // missing one under RequireAuth tecNO_LINE), then `isDeepFrozen` —
            // either deep-freeze bit on the destination's line — is tecFROZEN.
            if let Some((leg, _)) = escrow_iou(&escrow) {
                const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;
                const LSF_HIGH_DEEP_FREEZE: u64 = 0x0400_0000;
                let dest_id = escrow.get("Destination").and_then(parse_account_id).unwrap_or(owner_id);
                if dest_id != leg.issuer {
                    if let Some(t) = crate::tx::offer::require_auth_ter(sandbox, &leg, &dest_id, false) {
                        if t != TxResult::Success {
                            return t;
                        }
                    }
                    let line = crate::tx::offer::json_at(sandbox, &keylet::ripple_state_key(&dest_id, &leg.issuer, &leg.cur));
                    if line.is_some_and(|l| l["Flags"].as_u64().unwrap_or(0) & (LSF_LOW_DEEP_FREEZE | LSF_HIGH_DEEP_FREEZE) != 0) {
                        return TxResult::Frozen;
                    }
                }
            }
        }

        TxResult::Success
    }

    /// val-075: Apply — credit destination, delete escrow, decrement OwnerCount.
    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let owner_id = match Self::owner(tx) {
            Some(id) => id,
            None => return TxResult::Malformed,
        };
        let offer_seq = match Self::offer_sequence(tx) {
            Some(s) => s,
            None => return TxResult::Malformed,
        };

        // --- Read the Escrow object ---
        let esc_key = keylet::escrow_key(&owner_id, offer_seq);
        let esc_data = match sandbox.read(&esc_key) {
            Some(d) => d,
            None => return TxResult::NoTarget,
        };
        let escrow: serde_json::Value = match serde_json::from_slice(&esc_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };

        // --- Time checks ---
        let close_time = sandbox.base().header.close_time as u64;

        // Bug 3 fix: If escrow has CancelAfter and it has passed, the escrow is
        // expired and can only be cancelled, not finished.
        if let Some(cancel_after) = escrow.get("CancelAfter").and_then(|v| v.as_u64()) {
            if close_time > cancel_after {
                return TxResult::NoPermission;
            }
        }

        // Bug 2 fix: If escrow has FinishAfter, close_time must be past it.
        if let Some(finish_after) = escrow.get("FinishAfter").and_then(|v| v.as_u64()) {
            if close_time <= finish_after {
                return TxResult::NoPermission;
            }
        }
        // AlphaNet (SmartEscrow): who may pay the destination is asked ahead of the condition.
        let code_on = crate::tx::alphanet::escrow_code_on(sandbox);
        if code_on {
            let dest = escrow.get("Destination").and_then(parse_account_id);
            let Some((id, root)) = dest.and_then(|d| Some((d, crate::tx::offer::json_at(sandbox, &keylet::account_root_key(&d))?))) else {
                return TxResult::NoDst;
            };
            let r = crate::tx::misc::verify_deposit_preauth(sandbox, tx, &tx.account, &id, &root);
            if !matches!(r, TxResult::Success) {
                return r;
            }
        }
        // Finding 353 — the crypto-condition (EscrowFinish.cpp:255-306): a
        // Fulfillment that does not satisfy the transaction's Condition, a
        // Condition on a finish of an escrow created without one, or a
        // Condition that differs from the escrow's — all tecCRYPTOCONDITION_ERROR.
        // We never looked at either field.
        {
            let cb = tx.fields.get("Condition").and_then(|v| v.as_str());
            let fb = tx.fields.get("Fulfillment").and_then(|v| v.as_str());
            if let (Some(c), Some(f)) = (cb, fb) {
                let (Ok(cbytes), Ok(fbytes)) = (hex::decode(c), hex::decode(f)) else {
                    return TxResult::CryptoConditionError;
                };
                if !check_condition(&fbytes, &cbytes) {
                    return TxResult::CryptoConditionError;
                }
            }
            let cond = escrow.get("Condition").and_then(|v| v.as_str());
            match (cond, cb) {
                (None, Some(_)) => return TxResult::CryptoConditionError,
                (Some(cond), cb) if cb.map(|c| c.eq_ignore_ascii_case(cond)) != Some(true) => {
                    return TxResult::CryptoConditionError;
                }
                _ => {}
            }
        }

        // Parse Amount from escrow
        let amount = escrow["Amount"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        // Parse Destination from escrow
        let dest_id = match escrow.get("Destination").and_then(|v| parse_account_id(v)) {
            Some(d) => d,
            None => return TxResult::Malformed,
        };

        // --- Credit the destination ---
        let dest_key = keylet::account_root_key(&dest_id);
        let dest_data = match sandbox.read(&dest_key) {
            Some(d) => d,
            None => return TxResult::NoDst,
        };
        let mut dest: serde_json::Value = match serde_json::from_slice(&dest_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };
        // Finding 356: verifyDepositPreauth (EscrowFinish.cpp:316) — right
        // after tecNO_DST, before any delivery.
        if !code_on {
            let r = crate::tx::misc::verify_deposit_preauth(sandbox, tx, &tx.account, &dest_id, &dest);
            if !matches!(r, TxResult::Success) {
                return r;
            }
        }
        // AlphaNet: the escrow's own code says whether it is finished, and may write its data anew.
        let mut escrow = escrow;
        if let Err(refused) = crate::tx::alphanet::run_escrow_code(tx, sandbox, &esc_key, &mut escrow) {
            return refused;
        }

        // `recycleReserve`: with fixCleanup3_4_0 (or Sponsor) the escrow's own count is given back before anything new is made.
        let recycled = crate::ledger::amendments::fix_cleanup_3_4_0(sandbox) || sponsor::on(sandbox);
        if recycled {
            sponsor::gone(sandbox, &owner_id, &escrow, items(escrow.get("Bytecode")) as i64);
            // The destination may be the owner, or who paid for the escrow.
            dest = crate::tx::offer::json_at(sandbox, &dest_key).unwrap_or_default();
        }

        escrow_leave_parties(sandbox, &escrow, &esc_key, &owner_id, true);

        // Finding 164: a token escrow's delivery, `escrowUnlockApplyHelper`
        // (EscrowHelpers.h). The receiver must hold a line unless it is the
        // sender (tecNO_LINE), the locked rate is the lesser of the escrow's
        // snapshot and the issuer's current rate, the receiver gets
        // `amount − (amount − divideRound(amount, rate, up))` when neither
        // party is the issuer, and the credit may not breach the line's
        // limit (tecLIMIT_EXCEEDED). All decided before anything is written.
        let iou_credit: Option<(crate::tx::offer::Leg, (u128, i32))> = match escrow_iou(&escrow) {
            None => None,
            Some((leg, want)) => {
                use crate::tx::offer::{div_round16_up, norm16, stamount_signed_add};
                let dest_is_issuer = dest_id == leg.issuer;
                let owner_is_issuer = owner_id == leg.issuer;
                let line_key = keylet::ripple_state_key(&dest_id, &leg.issuer, &leg.cur);
                let line = if dest_is_issuer { None } else { crate::tx::offer::json_at(sandbox, &line_key) };
                // Finding 340 (#107088326 7B29A3CAC3C1, rnMYFsTv finishing its
                // OWN self-escrow of 1400000 XRPL14 with no line and 1.399968
                // XRP against a reserve of 1.6): `createAsset = destID ==
                // account_` — the owner being the destination changes nothing;
                // the line is created (reserve permitting) or the finish is
                // tecNO_LINE. The `dest != owner` guard here skipped both and
                // credited a line that did not exist (5 muts v 1).
                if !dest_is_issuer && line.is_none() {
                    // Finding 266 (#106937018 D157B8D102BD): a token escrow
                    // finished BY ITS DESTINATION creates the missing line.
                    // rippled's `escrowUnlockApplyHelper<Issue>`
                    // (EscrowHelpers.h) runs `trustCreate` when
                    // `createAsset = destID == accountID_` (EscrowFinish.cpp:368)
                    // — limit zero, NoRipple per the destination's
                    // DefaultRipple, the reserve on its side, both owner
                    // directories, OwnerCount + 1 — after `checkReserve` at
                    // OwnerCount + 1 on the PRE-FEE balance
                    // (tecNO_LINE_INSUF_RESERVE) and after preclaim's Legacy
                    // `requireAuth` on the destination (EscrowFinish.cpp:152).
                    // A finisher who is not the destination still needs the
                    // line (finding 164's tecNO_LINE). 992230e1 finished its own
                    // 46245596244 BBB escrow with no BBB line; mainnet built the
                    // line (0x220000, HighLimit 0) and moved it — we said
                    // tecNO_LINE, eight objects short.
                    if dest_id != tx.account {
                        return TxResult::NoLine;
                    }
                    if let Some(t) = crate::tx::offer::require_auth_ter(sandbox, &leg, &dest_id, false) {
                        if t != TxResult::Success {
                            return t;
                        }
                    }
                    // fixCleanup3_4_0 (EscrowFinish.cpp:345-348): the escrow
                    // being removed no longer counts against its owner's
                    // reserve — `decreaseOwnerCountForObject(account)` runs
                    // BEFORE the delivery, so when the destination IS the owner
                    // the line's reserve is judged at OwnerCount (not + 1).
                    // The count is given back above, so one more is asked here.
                    if let Err(short) = sponsor::affords(sandbox, tx, 1, TxResult::NoLineInsufReserve) {
                        return short;
                    }
                    // `line_adjust` below creates the line as `trustCreate` does.
                }
                // The lower one of the rate at the time and the rate now, which is parity where the issuer has none any more (finding 492).
                let then = escrow.get("TransferRate").and_then(|v| v.as_u64()).unwrap_or(1_000_000_000);
                let locked = then.min(crate::tx::offer::transfer_rate(sandbox, &leg).unwrap_or(1_000_000_000));
                let final_amt = if !owner_is_issuer && !dest_is_issuer && locked != 1_000_000_000 {
                    let net = div_round16_up(want, (locked as u128, -9));
                    let fee = stamount_signed_add(false, want, true, net).1;
                    norm16(stamount_signed_add(false, want, true, fee).1)
                } else {
                    want
                };
                // The limit test runs only when the finisher is NOT the receiver
                // (`if (!createAsset)`, Escrow.cpp:921).
                if line.as_ref().is_some_and(|l| dest_id != tx.account && line_over_limit(l, &dest_id, &leg.issuer, final_amt)) {
                    return TxResult::LimitExceeded;
                }
                Some((leg, final_amt))
            }
        };

        // Finding 332: the MPT unlock is decided here (token creation, reserve,
        // rate) and applied after the destination root is written.
        let mpt_unlock = match escrow_mpt(&escrow) {
            None => None,
            Some((mptid, want)) => {
                let locked_rate = escrow.get("TransferRate").and_then(|v| v.as_u64()).unwrap_or(1_000_000_000);
                // mPriorBalance is the FINISHER's pre-fee balance; the token is
                // created only when the finisher IS the destination.
                let prior = balance_of(&dest).saturating_add(tx.account_fee());
                match mpt_unlock_plan(
                    sandbox, tx, mptid, want, &owner_id, &dest_id, &mut dest,
                    dest_id == tx.account, prior, locked_rate,
                ) {
                    Ok(plan) => Some(plan),
                    Err(t) => return t,
                }
            }
        };

        let dest_balance = balance_of(&dest);
        let new_dest_balance = match dest_balance.checked_add(amount) {
            Some(b) => b,
            None => return TxResult::Malformed,
        };
        dest["Balance"] = serde_json::Value::String(new_dest_balance.to_string());
        sandbox.write(dest_key, serde_json::to_vec(&dest).expect("serializing valid JSON Value"));
        if let Some((ikey, net, gross)) = mpt_unlock {
            let r = crate::tx::mpt::unlock_escrow(sandbox, &ikey, &owner_id, &dest_id, net, gross);
            if r != TxResult::Success {
                return r;
            }
        }

        // A TOKEN escrow RELEASES the issued currency to the destination. Same
        // hole Cancel had: `Amount` is an object, so the XRP credit above adds
        // 0 drops and the tokens simply never arrived. `EscrowCreate` locked
        // them off the sender's line and nothing ever gave them back.
        // Finding 164: net of the locked transfer rate (decided above).
        if let Some((leg, final_amt)) = iou_credit {
            let line_key = keylet::ripple_state_key(&dest_id, &leg.issuer, &leg.cur);
            let new = !sandbox.exists(&line_key);
            crate::tx::offer::line_adjust(sandbox, &dest_id, &leg, final_amt, true);
            if new {
                sponsor::pays_line(sandbox, &line_key, &dest_id, sponsor::payer(tx, &dest_id));
            }
        }

        // --- Delete the Escrow object ---
        sandbox.delete(esc_key);

        // --- Decrement the owner's OwnerCount ---
        if !recycled {
            sponsor::gone(sandbox, &owner_id, &escrow, items(escrow.get("Bytecode")) as i64);
        }

        escrow_leave_issuer(sandbox, &escrow, &esc_key, &owner_id);

        TxResult::Success
    }
}

// ===========================================================================
// EscrowCancel
// ===========================================================================

/// EscrowCancel transactor — returns locked XRP to the creator.
pub struct EscrowCancelTransactor;

impl EscrowCancelTransactor {
    fn owner(tx: &TxFields) -> Option<[u8; 20]> {
        parse_account_id(tx.fields.get("Owner")?)
    }

    fn offer_sequence(tx: &TxFields) -> Option<u32> {
        tx.fields
            .get("OfferSequence")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
    }
}

impl Transactor for EscrowCancelTransactor {
    /// val-076: Format validation.
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "EscrowCancel" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if Self::owner(tx).is_none() {
            return TxResult::Malformed;
        }
        if Self::offer_sequence(tx).is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    /// val-077: State validation — escrow must exist.
    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let owner_id = match Self::owner(tx) {
            Some(id) => id,
            None => return TxResult::Malformed,
        };
        let offer_seq = match Self::offer_sequence(tx) {
            Some(s) => s,
            None => return TxResult::Malformed,
        };
        let esc_key = keylet::escrow_key(&owner_id, offer_seq);

        if !sandbox.exists(&esc_key) {
            // rippled Escrow: a missing escrow is tecNO_TARGET, not tecNO_ENTRY
            return TxResult::NoTarget;
        }

        // Finding 332: `escrowCancelPreclaimHelper<MPTIssue>` (Escrow.cpp:
        // 1270-1296) — the owner must pass the issuance's weak auth.
        if let Some(escrow) = crate::tx::offer::json_at(sandbox, &esc_key) {
            if let Some((mptid, _)) = escrow_mpt(&escrow) {
                use crate::tx::mpt as mp;
                let ikey = keylet::mpt_issuance_key(&mptid);
                let Some(issuance) = mp::json_at(sandbox, &ikey) else {
                    return TxResult::ObjectNotFound;
                };
                if let Some(t) = mp::require_auth_weak(sandbox, &ikey, &issuance, &owner_id) {
                    return t;
                }
            }
            // Finding 443: `escrowUnlockPreclaimHelper<Issue>` without the freeze test: the issuer's authorization, which a missing line lacks.
            if let Some((leg, _)) = escrow_iou(&escrow) {
                if let Some(t) = crate::tx::offer::require_auth_ter(sandbox, &leg, &owner_id, false).filter(|t| *t != TxResult::Success) {
                    return t;
                }
            }
        }

        TxResult::Success
    }

    /// val-078: Apply — credit owner with Amount, delete escrow, decrement OwnerCount.
    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let owner_id = match Self::owner(tx) {
            Some(id) => id,
            None => return TxResult::Malformed,
        };
        let offer_seq = match Self::offer_sequence(tx) {
            Some(s) => s,
            None => return TxResult::Malformed,
        };

        // --- Read the Escrow object ---
        let esc_key = keylet::escrow_key(&owner_id, offer_seq);
        let esc_data = match sandbox.read(&esc_key) {
            Some(d) => d,
            None => return TxResult::NoTarget,
        };
        let escrow: serde_json::Value = match serde_json::from_slice(&esc_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };

        // --- Time check (rippled EscrowCancel::doApply, EscrowCancel.cpp:133-141): an escrow
        // with no CancelAfter can't be cancelled at all, and none can before CancelAfter has
        // passed (`after(now, CancelAfter)`, now = the parent ledger's close time), WHOEVER
        // signs. (This used to let the owner cancel early, and anyone cancel an escrow with no
        // CancelAfter; rippled refuses both with tecNO_PERMISSION.) ---
        let close_time = sandbox.base().header.close_time as u64;
        match escrow.get("CancelAfter").and_then(|v| v.as_u64()) {
            None => return TxResult::NoPermission,
            Some(cancel_after) if close_time <= cancel_after => return TxResult::NoPermission,
            Some(_) => {}
        }

        escrow_leave_parties(sandbox, &escrow, &esc_key, &owner_id, false);

        // Parse Amount from escrow
        let amount = escrow["Amount"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        // --- Credit the owner (escrow creator) ---
        let owner_key = keylet::account_root_key(&owner_id);
        let owner_data = match sandbox.read(&owner_key) {
            Some(d) => d,
            None => return TxResult::NoAccount,
        };
        let mut owner_acct: serde_json::Value = match serde_json::from_slice(&owner_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };

        let owner_balance = balance_of(&owner_acct);
        let new_owner_balance = match owner_balance.checked_add(amount) {
            Some(b) => b,
            None => return TxResult::Malformed,
        };
        owner_acct["Balance"] = serde_json::Value::String(new_owner_balance.to_string());
        sandbox.write(owner_key, serde_json::to_vec(&owner_acct).expect("serializing valid JSON Value"));
        // With fixCleanup3_4_0 the escrow's own count is given back before anything new is made, without it after.
        let counts = items(escrow.get("Bytecode")) as i64;
        let recycled = crate::ledger::amendments::fix_cleanup_3_4_0(sandbox);
        if recycled {
            sponsor::gone(sandbox, &owner_id, &escrow, counts);
        }

        // A TOKEN escrow returns the issued currency to the sender's line —
        // the mirror of the `line_adjust(.., false)` that `EscrowCreate` used
        // to lock it. The XRP credit above is a no-op for one of these, since
        // `Amount` is an object and parses to 0 drops.
        //
        // #106179351: EscrowCancel attempted=192, MATCH=0, every one of them
        // this shape. We returned nothing and unlinked nothing.
        if let Some((leg, want)) = escrow_iou(&escrow) {
            // EscrowCancel.cpp:174-178 + escrowUnlockApplyHelper<Issue>: the
            // owner cancelling its OWN token escrow (`createAsset = account ==
            // accountID_`) re-creates a line it deleted meanwhile, against
            // the reserve at OwnerCount + 1 on the pre-fee balance
            // (tecNO_LINE_INSUF_RESERVE) — under fixCleanup3_4_0 the escrow's
            // own count is recycled first, so the bar is OwnerCount.
            let line_key = keylet::ripple_state_key(&owner_id, &leg.issuer, &leg.cur);
            let line = crate::tx::offer::json_at(sandbox, &line_key);
            let new = owner_id != leg.issuer && line.is_none();
            // Finding 443: anybody else who cancels it makes no line for the owner (tecNO_LINE) and does not exceed the limit of the one there is.
            if owner_id != tx.account && owner_id != leg.issuer {
                match &line {
                    None => return TxResult::NoLine,
                    Some(l) if line_over_limit(l, &owner_id, &leg.issuer, want) => return TxResult::LimitExceeded,
                    Some(_) => {}
                }
            }
            if new && owner_id == tx.account {
                if let Err(short) = sponsor::affords(sandbox, tx, 1, TxResult::NoLineInsufReserve) {
                    return short;
                }
            }
            crate::tx::offer::line_adjust(sandbox, &owner_id, &leg, want, true);
            if new {
                sponsor::pays_line(sandbox, &line_key, &owner_id, sponsor::payer(tx, &owner_id));
            }
        }
        // Finding 332: an MPT escrow unlocks back onto the owner's own token
        // at parity — sender and receiver are the same (Escrow.cpp:1407-1424).
        if let Some((mptid, want)) = escrow_mpt(&escrow) {
            let mut owner_json = crate::tx::offer::json_at(sandbox, &owner_key).unwrap_or_default();
            let prior = balance_of(&owner_json).saturating_add(tx.account_fee());
            match mpt_unlock_plan(
                sandbox, tx, mptid, want, &owner_id, &owner_id, &mut owner_json,
                owner_id == tx.account, prior, 1_000_000_000,
            ) {
                Ok((ikey, net, gross)) => {
                    sandbox.write(owner_key, serde_json::to_vec(&owner_json).expect("serializing valid JSON Value"));
                    let r = crate::tx::mpt::unlock_escrow(sandbox, &ikey, &owner_id, &owner_id, net, gross);
                    if r != TxResult::Success {
                        return r;
                    }
                }
                Err(t) => return t,
            }
        }

        // --- Delete the Escrow object and unlink it everywhere ---
        sandbox.delete(esc_key);
        if !recycled {
            sponsor::gone(sandbox, &owner_id, &escrow, counts);
        }
        escrow_leave_issuer(sandbox, &escrow, &esc_key, &owner_id);

        TxResult::Success
    }
}

/// rippled `canAdd` for two issued amounts (STAmount.cpp:487-498), both
/// positive here: `lhs = divide((a - b) + b, a) - 1`, `rhs = divide((b - a) + a, b) - 1`,
/// and the sum fits when `|lhs| + |rhs| <= 1e-4`. Sums go through the ported
/// STAmount addition (`stamount_signed_add`), the quotients through STAmount
/// `divide` (`st_divide_legacy`), as rippled computes them.
pub fn can_add_iou(a: (u128, i32), b: (u128, i32)) -> bool {
    use crate::tx::offer::{me_cmp, st_divide_legacy, stamount_signed_add as add};
    if a.0 == 0 || b.0 == 0 {
        return true;
    }
    const ONE: (u128, i32) = (1_000_000_000_000_000, -15);
    const MAX_LOSS: (u128, i32) = (1_000_000_000_000_000, -19);
    let rel = |x: (u128, i32), y: (u128, i32)| -> (u128, i32) {
        // |divide((x - y) + y, x) - 1|
        let (n1, d) = add(false, x, true, y);
        let (n2, s) = add(n1, d, false, y);
        let q = if s.0 == 0 { (0, 0) } else { st_divide_legacy(s, x) };
        let (_, r) = add(n2, q, true, ONE);
        r
    };
    let (_, sum) = add(false, rel(a, b), false, rel(b, a));
    me_cmp(sum, MAX_LOSS) != std::cmp::Ordering::Greater
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::sandbox::{apply_modifications, Sandbox};
    use crate::ledger::state::LedgerState;
    use crate::ledger::transactor::apply_common;
    use xrpl_core::types::Hash256;

    fn make_state() -> LedgerState {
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
        LedgerState::new_unverified(header)
    }

    fn add_account(state: &mut LedgerState, id: &[u8; 20], balance: u64, seq: u32) {
        let acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(id),
            "Balance": balance.to_string(),
            "Sequence": seq,
            "OwnerCount": 0,
            "Flags": 0,
        });
        let key = keylet::account_root_key(id);
        state
            .state_map
            .insert(key, serde_json::to_vec(&acct).unwrap())
            .unwrap();
    }

    fn read_balance(sandbox: &Sandbox, id: &[u8; 20]) -> u64 {
        let key = keylet::account_root_key(id);
        let data = sandbox.read(&key).expect("account not found");
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        balance_of(&v)
    }

    fn read_owner_count(sandbox: &Sandbox, id: &[u8; 20]) -> u64 {
        let key = keylet::account_root_key(id);
        let data = sandbox.read(&key).expect("account not found");
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        owner_count_of(&v)
    }

    fn read_balance_from_state(state: &LedgerState, id: &[u8; 20]) -> u64 {
        let key = keylet::account_root_key(id);
        let data = state.state_map.lookup(&key).expect("account not found");
        let v: serde_json::Value = serde_json::from_slice(data).unwrap();
        balance_of(&v)
    }

    // -----------------------------------------------------------------------
    // EscrowCreate tests
    // -----------------------------------------------------------------------

    /// Token escrow: a non-XRP Amount is legal, the value is locked OFF the
    /// sender's trust line rather than deducted from its XRP, and the escrow is
    /// listed in THREE owner directories — sender, destination and issuer
    /// ("added to the issuer's owner directory to help track the total locked
    /// balance", EscrowCreate.cpp doApply). #105823810 6AB38288 escrows
    /// 3750000 STSH: we returned temBAD_AMOUNT and applied nothing, where
    /// mainnet built it in 7 nodes.
    /// A pseudo-account cannot receive an escrow: rippled refuses fee-only with
    /// tecNO_PERMISSION before the token helper or the tag test ever run
    /// (EscrowCreate.cpp:350-352). The discriminators are `AMMID`, `VaultID`
    /// and `LoanBrokerID` (sfields.macro:180, :203, :206) — an AMM's own
    /// account is the mainnet case, #106331706 83398EAD and 17D6DD3C.
    #[test]
    fn an_escrow_to_a_pseudo_account_is_refused() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];

        let build = |disc: Option<&str>| {
            let mut state = make_state();
            add_account(&mut state, &sender, 50_000_000, 1);
            add_account(&mut state, &dest, 50_000_000, 1);
            if let Some(f) = disc {
                let dkey = keylet::account_root_key(&dest);
                let mut acct: serde_json::Value =
                    serde_json::from_slice(state.state_map.lookup(&dkey).unwrap()).unwrap();
                acct[f] = serde_json::json!(hex::encode_upper([0xABu8; 32]));
                state.state_map.insert(dkey, serde_json::to_vec(&acct).unwrap()).unwrap();
            }
            state
        };
        let tx = TxFields {
            account: sender,
            tx_type: "EscrowCreate".to_string(),
            fee: 12,
            sequence: 5,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "Amount": "1000000",
                "FinishAfter": 900,
            }),
            inner_batch: false,
        };

        // An ordinary destination is fine — this is the control, and it is what
        // proves the refusal below is the discriminator and not the fixture.
        let plain = build(None);
        assert_eq!(
            EscrowCreateTransactor.preclaim(&tx, &Sandbox::new(&plain)),
            TxResult::Success,
            "an ordinary destination must still accept an escrow"
        );

        // Each discriminator alone is enough, and it outranks everything after.
        for f in ["AMMID", "VaultID", "LoanBrokerID", "OptionPairID", "ContractID"] {
            let state = build(Some(f));
            assert_eq!(
                EscrowCreateTransactor.preclaim(&tx, &Sandbox::new(&state)),
                TxResult::NoPermission,
                "a destination carrying {f} is a pseudo-account and cannot receive an escrow"
            );
        }
    }

    #[test]
    fn a_token_escrow_locks_the_line_and_lists_three_directories() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let issuer = [0x03u8; 20];
        let cur = crate::tx::offer::amount_currency20(
            &serde_json::json!({"currency": "STS", "issuer": hex::encode(issuer), "value": "1"}),
        )
        .unwrap();

        let mut state = make_state();
        for id in [&sender, &dest, &issuer] {
            add_account(&mut state, id, 50_000_000, 1);
        }
        // A lockable token's issuer carries lsfAllowTrustLineLocking — the
        // preclaim now enforces it (tecNO_PERMISSION otherwise), so the
        // fixture must model what mainnet's escrowable issuers actually set.
        {
            let ikey = keylet::account_root_key(&issuer);
            let mut ia: serde_json::Value =
                serde_json::from_slice(&Sandbox::new(&state).read(&ikey).unwrap()).unwrap();
            ia["Flags"] = serde_json::json!(0x4000_0000u64);
            state.state_map.insert(ikey, serde_json::to_vec(&ia).unwrap()).unwrap();
        }
        let (lo, hi) = if sender < issuer { (sender, issuer) } else { (issuer, sender) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur),
                        "issuer": "0000000000000000000000000000000000000000",
                        "value": if sender < issuer { "100" } else { "-100" }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
        });
        let lkey = keylet::ripple_state_key(&sender, &issuer, &cur);
        state.state_map.insert(lkey, serde_json::to_vec(&line).unwrap()).unwrap();

        let tx = TxFields {
            account: sender,
            tx_type: "EscrowCreate".to_string(),
            fee: 12,
            sequence: 5,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "Amount": {"currency": "STS", "issuer": hex::encode(issuer), "value": "30"},
                "FinishAfter": 900,
            }),
            inner_batch: false,
        };
        let mut sandbox = Sandbox::new(&state);
        assert_eq!(EscrowCreateTransactor.preflight(&tx), TxResult::Success, "an IOU Amount is legal");
        assert_eq!(EscrowCreateTransactor.preclaim(&tx, &sandbox), TxResult::Success);
        assert_eq!(EscrowCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        let ekey = keylet::escrow_key(&sender, 5);
        let esc: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&ekey).expect("escrow created")).unwrap();
        assert_eq!(esc["Amount"]["value"].as_str(), Some("30"), "the IOU amount is kept verbatim");

        // The tokens left the sender's line and no counterparty was credited.
        let held = crate::tx::offer::available(
            &sandbox,
            &sender,
            &crate::tx::offer::leg_of(&tx.fields["Amount"]).unwrap(),
        );
        assert!(
            crate::tx::offer::me_cmp(held, (70_000_000_000_000_000u128, -15)).is_eq(),
            "100 held minus 30 escrowed leaves 70, got {held:?}",
        );

        // Sender, destination AND issuer all list the escrow.
        for (who, label) in [(&sender, "sender"), (&dest, "destination"), (&issuer, "issuer")] {
            let root = keylet::owner_dir_key(who);
            let dir: serde_json::Value =
                serde_json::from_slice(&sandbox.read(&root).unwrap_or_else(|| panic!("{label} dir"))).unwrap();
            let listed = dir["Indexes"].as_array().map(|a| {
                a.iter().any(|e| e.as_str() == Some(&hex::encode_upper(ekey.0)))
            });
            assert_eq!(listed, Some(true), "{label}'s owner directory must list the escrow");
        }
    }

    #[test]
    fn escrow_create_full_pipeline() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let mut state = make_state();
        add_account(&mut state, &alice, 100_000_000, 1); // 100 XRP
        add_account(&mut state, &bob, 50_000_000, 1);

        let tx = TxFields {
            account: alice,
            tx_type: "EscrowCreate".to_string(),
            fee: 12,
            sequence: 1,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(bob),
                "Amount": "25000000",
                "FinishAfter": 600000000,
            }),
            inner_batch: false,
        };

        let transactor = EscrowCreateTransactor;

        // Preflight
        assert_eq!(transactor.preflight(&tx), TxResult::Success);

        let mods = {
            let mut sandbox = Sandbox::new(&state);

            // Preclaim
            assert_eq!(transactor.preclaim(&tx, &sandbox), TxResult::Success);

            // Common (deducts fee=12, increments sequence 1→2)
            assert_eq!(apply_common(&tx, &mut sandbox), TxResult::Success);

            // do_apply
            assert_eq!(transactor.do_apply(&tx, &mut sandbox), TxResult::Success);

            // Alice: 100M - 12(fee) - 25M(amount) = 74,999,988
            assert_eq!(read_balance(&sandbox, &alice), 74_999_988);
            // Alice OwnerCount: 0 → 1
            assert_eq!(read_owner_count(&sandbox, &alice), 1);

            // Escrow object should exist
            let esc_key = keylet::escrow_key(&alice, 1);
            assert!(sandbox.exists(&esc_key));

            // Verify escrow contents
            let esc_data = sandbox.read(&esc_key).unwrap();
            let esc: serde_json::Value = serde_json::from_slice(&esc_data).unwrap();
            assert_eq!(esc["LedgerEntryType"], "Escrow");
            assert_eq!(esc["Amount"].as_str().unwrap(), "25000000");
            assert_eq!(esc["Destination"].as_str().unwrap(), hex::encode(bob));
            assert_eq!(esc["FinishAfter"], 600000000);

            sandbox.into_modifications()
        };

        apply_modifications(&mut state, mods).unwrap();
        assert_eq!(read_balance_from_state(&state, &alice), 74_999_988);
    }

    #[test]
    fn escrow_create_preflight_no_condition_no_finish() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let tx = TxFields {
            account: alice,
            tx_type: "EscrowCreate".to_string(),
            fee: 12,
            sequence: 1,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(bob),
                "Amount": "25000000",
                // No FinishAfter, no Condition — and no CancelAfter either, so
                // rippled's first rule answers: temBAD_EXPIRATION (finding 322).
            }),
            inner_batch: false,
        };
        assert_eq!(EscrowCreateTransactor.preflight(&tx), TxResult::BadExpiration);
    }

    /// EscrowCreate's last preflight check (EscrowCreate.cpp:165-176 at 3.4.1):
    /// a Condition that `Condition::deserialize` refuses is temMALFORMED. A
    /// PREIMAGE-SHA-256 condition passes; an unsupported type, a shifted or
    /// trailing-garbage encoding, an empty blob and a long-form zero length do not.
    #[test]
    fn escrow_create_condition_must_deserialize() {
        use sha2::{Digest, Sha256};
        let fp: [u8; 32] = Sha256::digest(b"").into();
        let mut good = vec![0xA0, 0x25, 0x80, 0x20];
        good.extend_from_slice(&fp);
        good.extend_from_slice(&[0x81, 0x01, 0x00]);
        let create = |cond: &[u8], finish_after: bool| {
            let mut fields = serde_json::json!({
                "Destination": hex::encode([0x02u8; 20]), "Amount": "25000000", "CancelAfter": 1000,
                "Condition": hex::encode_upper(cond),
            });
            if finish_after {
                fields["FinishAfter"] = serde_json::json!(500);
            }
            TxFields {
                account: [0x01u8; 20], tx_type: "EscrowCreate".to_string(), fee: 12, sequence: 1,
                last_ledger_seq: None, ticket_seq: None, fields, inner_batch: false,
            }
        };
        assert_eq!(EscrowCreateTransactor.preflight(&create(&good, false)), TxResult::Success);
        let mut ed25519 = good.clone();
        ed25519[0] = 0xA4;
        let mut trailing = good.clone();
        trailing.push(0);
        let mut cost_long_zero = good[..36].to_vec();
        cost_long_zero.extend_from_slice(&[0x81, 0x81, 0x00]);
        cost_long_zero[1] = (cost_long_zero.len() - 2) as u8;
        for (name, c) in [
            ("ed25519", ed25519),
            ("shifted", good[1..].to_vec()),
            ("trailing", trailing),
            ("empty", Vec::new()),
            ("cost long-form 0", cost_long_zero),
        ] {
            for finish_after in [false, true] {
                assert_eq!(EscrowCreateTransactor.preflight(&create(&c, finish_after)), TxResult::Malformed, "{name}");
            }
        }
    }

    #[test]
    fn escrow_create_insufficient_balance() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let mut state = make_state();
        add_account(&mut state, &alice, 1_000_000, 1); // only 1 XRP
        // The DESTINATION has to exist for this to be a funding test at all:
        // `EscrowCreate::preclaim` reads it and returns tecNO_DST before any
        // funding is considered (EscrowCreate.cpp:344-346). Without bob here
        // the case asserted UnfundedPayment while rippled would say tecNO_DST,
        // and it only passed because we had no destination check.
        add_account(&mut state, &bob, 50_000_000, 1);

        let tx = TxFields {
            account: alice,
            tx_type: "EscrowCreate".to_string(),
            fee: 12,
            sequence: 1,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(bob),
                "Amount": "50000000",
                "FinishAfter": 600000000,
            }),
            inner_batch: false,
        };

        let sandbox = Sandbox::new(&state);
        assert_eq!(
            EscrowCreateTransactor.preclaim(&tx, &sandbox),
            TxResult::InsufficientReserve
        );
    }

    // -----------------------------------------------------------------------
    // EscrowFinish tests
    // -----------------------------------------------------------------------

    #[test]
    fn escrow_finish_full_pipeline() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let charlie = [0x03u8; 20]; // finisher (anyone can finish)
        let mut state = make_state();
        add_account(&mut state, &alice, 74_999_988, 2); // after escrow create
        add_account(&mut state, &bob, 50_000_000, 1);
        add_account(&mut state, &charlie, 10_000_000, 1);

        // Set Alice's OwnerCount to 1 (she has an escrow)
        {
            let key = keylet::account_root_key(&alice);
            let data = state.state_map.lookup(&key).unwrap();
            let mut acct: serde_json::Value = serde_json::from_slice(data).unwrap();
            acct["OwnerCount"] = serde_json::Value::Number(1.into());
            state
                .state_map
                .insert(key, serde_json::to_vec(&acct).unwrap())
                .unwrap();
        }

        // Insert the Escrow object (as if created by EscrowCreate with seq=1)
        // FinishAfter=5 so that close_time=10 > 5 allows finishing
        let escrow_obj = serde_json::json!({
            "LedgerEntryType": "Escrow",
            "Account": hex::encode(alice),
            "Destination": hex::encode(bob),
            "Amount": "25000000",
            "FinishAfter": 5,
            "OwnerNode": "0",
        });
        let esc_key = keylet::escrow_key(&alice, 1);
        state
            .state_map
            .insert(esc_key, serde_json::to_vec(&escrow_obj).unwrap())
            .unwrap();

        // Charlie finishes Alice's escrow
        let tx = TxFields {
            account: charlie,
            tx_type: "EscrowFinish".to_string(),
            fee: 12,
            sequence: 1,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::json!({
                "Owner": hex::encode(alice),
                "OfferSequence": 1,
            }),
            inner_batch: false,
        };

        let transactor = EscrowFinishTransactor;
        assert_eq!(transactor.preflight(&tx), TxResult::Success);

        let mods = {
            let mut sandbox = Sandbox::new(&state);
            assert_eq!(transactor.preclaim(&tx, &sandbox), TxResult::Success);
            assert_eq!(apply_common(&tx, &mut sandbox), TxResult::Success);
            assert_eq!(transactor.do_apply(&tx, &mut sandbox), TxResult::Success);

            // Bob receives 25 XRP: 50M + 25M = 75M
            assert_eq!(read_balance(&sandbox, &bob), 75_000_000);
            // Alice's OwnerCount goes from 1 → 0
            assert_eq!(read_owner_count(&sandbox, &alice), 0);
            // Escrow object deleted
            assert!(!sandbox.exists(&esc_key));

            sandbox.into_modifications()
        };

        apply_modifications(&mut state, mods).unwrap();
        assert_eq!(read_balance_from_state(&state, &bob), 75_000_000);
    }

    /// Finding 332 fixtures: an issuance (CanEscrow|CanTransfer, TransferFee
    /// as given) held 500 by `holder`; `dest` holds an empty token.
    fn mpt_fixture(state: &mut LedgerState, issuer: &[u8; 20], holder: &[u8; 20], dest: &[u8; 20], fee: Option<u64>) -> [u8; 24] {
        let mut id = [0u8; 24];
        id[..4].copy_from_slice(&7u32.to_be_bytes());
        id[4..].copy_from_slice(issuer);
        let ikey = keylet::mpt_issuance_key(&id);
        let mut iss = serde_json::json!({
            "LedgerEntryType": "MPTokenIssuance",
            "Issuer": hex::encode(issuer),
            "Flags": crate::tx::mpt::LSF_MPT_CAN_ESCROW | crate::tx::mpt::LSF_MPT_CAN_TRANSFER,
            "Sequence": 7,
            "OutstandingAmount": "500",
            "OwnerNode": "0",
        });
        if let Some(f) = fee {
            iss["TransferFee"] = serde_json::Value::from(f);
        }
        state.state_map.insert(ikey, serde_json::to_vec(&iss).unwrap()).unwrap();
        for (who, bal) in [(holder, Some("500")), (dest, None)] {
            let mut t = serde_json::json!({
                "LedgerEntryType": "MPToken",
                "Account": hex::encode(who),
                "MPTokenIssuanceID": hex::encode_upper(id),
                "Flags": 0,
                "OwnerNode": "0",
            });
            if let Some(b) = bal {
                t["MPTAmount"] = serde_json::Value::String(b.into());
            }
            state.state_map.insert(keylet::mptoken_key(&ikey, who), serde_json::to_vec(&t).unwrap()).unwrap();
        }
        id
    }

    fn mpt_json(sandbox: &Sandbox, key: &Hash256) -> serde_json::Value {
        serde_json::from_slice(&sandbox.read(key).expect("object")).unwrap()
    }

    fn run_tx<'a>(state: &'a LedgerState, t: &dyn Transactor, tx: &TxFields) -> (TxResult, Sandbox<'a>) {
        let mut sb = Sandbox::new(state);
        let r = t.preflight(tx);
        if r != TxResult::Success {
            return (r, sb);
        }
        let r = t.preclaim(tx, &sb);
        if r != TxResult::Success {
            return (r, sb);
        }
        assert_eq!(apply_common(tx, &mut sb), TxResult::Success);
        (t.do_apply(tx, &mut sb), sb)
    }

    /// Finding 332: create locks the holder's token and the issuance; cancel
    /// by the owner puts it all back — LockedAmount absent again at zero.
    #[test]
    fn an_mpt_escrow_locks_on_create_and_unlocks_on_cancel() {
        let issuer = [0x0Au8; 20];
        let holder = [0x0Bu8; 20];
        let dest = [0x0Cu8; 20];
        let mut state = make_state();
        add_account(&mut state, &issuer, 100_000_000, 5);
        add_account(&mut state, &holder, 100_000_000, 3);
        add_account(&mut state, &dest, 100_000_000, 9);
        let id = mpt_fixture(&mut state, &issuer, &holder, &dest, None);
        let ikey = keylet::mpt_issuance_key(&id);
        let hkey = keylet::mptoken_key(&ikey, &holder);
        let create = TxFields {
            account: holder, tx_type: "EscrowCreate".into(), fee: 12, sequence: 3, last_ledger_seq: None, ticket_seq: None,
            fields: serde_json::json!({
                "Amount": {"mpt_issuance_id": hex::encode_upper(id), "value": "100"},
                "Destination": hex::encode(dest), "FinishAfter": 15, "CancelAfter": 20,
            }),
            inner_batch: false,
        };
        let (r, sb) = run_tx(&state, &EscrowCreateTransactor, &create);
        assert_eq!(r, TxResult::Success);
        let tok = mpt_json(&sb, &hkey);
        assert_eq!(tok["MPTAmount"], "400");
        assert_eq!(tok["LockedAmount"], "100");
        let iss = mpt_json(&sb, &ikey);
        assert_eq!(iss["LockedAmount"], "100");
        assert_eq!(iss["OutstandingAmount"], "500");
        let esc = mpt_json(&sb, &keylet::escrow_key(&holder, 3));
        assert!(esc.get("IssuerNode").is_none(), "MPT escrows carry no IssuerNode");
        assert!(esc.get("TransferRate").is_none(), "parity rate is not snapshotted");
        let mods = sb.into_modifications();
        apply_modifications(&mut state, mods).unwrap();

        // The cancel comes in a later ledger, past CancelAfter (20). rippled refuses a cancel before
        // it, whoever signs (EscrowCancel.cpp:140-141); this test used to cancel in the same ledger,
        // which only our old owner exception allowed.
        state.header.close_time = 21;
        let cancel = TxFields {
            account: holder, tx_type: "EscrowCancel".into(), fee: 12, sequence: 4, last_ledger_seq: None, ticket_seq: None,
            fields: serde_json::json!({"Owner": hex::encode(holder), "OfferSequence": 3}),
            inner_batch: false,
        };
        let (r, sb) = run_tx(&state, &EscrowCancelTransactor, &cancel);
        assert_eq!(r, TxResult::Success);
        let tok = mpt_json(&sb, &hkey);
        assert_eq!(tok["MPTAmount"], "500");
        assert!(tok.get("LockedAmount").is_none());
        let iss = mpt_json(&sb, &ikey);
        assert!(iss.get("LockedAmount").is_none());
        assert_eq!(iss["OutstandingAmount"], "500");
        assert!(!sb.exists(&keylet::escrow_key(&holder, 3)));
    }

    /// Finding 332: with a 10% TransferFee the create snapshots the rate
    /// (1.1e9) and the finish delivers divideRound(100, 1.1, up) = 91, the
    /// 9-unit fee leaving OutstandingAmount; the holder's lock drops by the
    /// gross 100.
    #[test]
    fn an_mpt_escrow_finish_takes_the_transfer_fee_off_the_outstanding_amount() {
        let issuer = [0x0Au8; 20];
        let holder = [0x0Bu8; 20];
        let dest = [0x0Cu8; 20];
        let mut state = make_state();
        add_account(&mut state, &issuer, 100_000_000, 5);
        add_account(&mut state, &holder, 100_000_000, 3);
        add_account(&mut state, &dest, 100_000_000, 9);
        let id = mpt_fixture(&mut state, &issuer, &holder, &dest, Some(10_000));
        let ikey = keylet::mpt_issuance_key(&id);
        let create = TxFields {
            account: holder, tx_type: "EscrowCreate".into(), fee: 12, sequence: 3, last_ledger_seq: None, ticket_seq: None,
            fields: serde_json::json!({
                "Amount": {"mpt_issuance_id": hex::encode_upper(id), "value": "100"},
                "Destination": hex::encode(dest), "FinishAfter": 15,
            }),
            inner_batch: false,
        };
        let (r, sb) = run_tx(&state, &EscrowCreateTransactor, &create);
        assert_eq!(r, TxResult::Success);
        assert_eq!(mpt_json(&sb, &keylet::escrow_key(&holder, 3))["TransferRate"], 1_100_000_000u64);
        let mods = sb.into_modifications();
        apply_modifications(&mut state, mods).unwrap();

        state.header.close_time = 20; // past FinishAfter
        let finish = TxFields {
            account: dest, tx_type: "EscrowFinish".into(), fee: 12, sequence: 9, last_ledger_seq: None, ticket_seq: None,
            fields: serde_json::json!({"Owner": hex::encode(holder), "OfferSequence": 3}),
            inner_batch: false,
        };
        let (r, sb) = run_tx(&state, &EscrowFinishTransactor, &finish);
        assert_eq!(r, TxResult::Success);
        assert_eq!(mpt_json(&sb, &keylet::mptoken_key(&ikey, &dest))["MPTAmount"], "91");
        let htok = mpt_json(&sb, &keylet::mptoken_key(&ikey, &holder));
        assert_eq!(htok["MPTAmount"], "400");
        assert!(htok.get("LockedAmount").is_none());
        let iss = mpt_json(&sb, &ikey);
        assert!(iss.get("LockedAmount").is_none());
        assert_eq!(iss["OutstandingAmount"], "491");
        assert!(!sb.exists(&keylet::escrow_key(&holder, 3)));

        // Finding 338: with fixCleanup3_4_0 enabled in the ledger's
        // Amendments singleton the delivery floors — 90, fee 10.
        let am = serde_json::json!({
            "LedgerEntryType": "Amendments", "Flags": 0,
            "Amendments": [crate::ledger::amendments::FIX_CLEANUP_3_4_0],
        });
        state.state_map.insert(keylet::amendments_key(), serde_json::to_vec(&am).unwrap()).unwrap();
        let (r, sb) = run_tx(&state, &EscrowFinishTransactor, &finish);
        assert_eq!(r, TxResult::Success);
        assert_eq!(mpt_json(&sb, &keylet::mptoken_key(&ikey, &dest))["MPTAmount"], "90");
        assert_eq!(mpt_json(&sb, &ikey)["OutstandingAmount"], "490");
    }

    #[test]
    fn escrow_finish_no_escrow() {
        let alice = [0x01u8; 20];
        let charlie = [0x03u8; 20];
        let mut state = make_state();
        add_account(&mut state, &charlie, 10_000_000, 1);

        let tx = TxFields {
            account: charlie,
            tx_type: "EscrowFinish".to_string(),
            fee: 12,
            sequence: 1,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::json!({
                "Owner": hex::encode(alice),
                "OfferSequence": 99, // does not exist
            }),
            inner_batch: false,
        };

        let sandbox = Sandbox::new(&state);
        assert_eq!(
            EscrowFinishTransactor.preclaim(&tx, &sandbox),
            TxResult::NoTarget
        );
    }

    // -----------------------------------------------------------------------
    // EscrowCancel tests
    // -----------------------------------------------------------------------

    #[test]
    fn escrow_cancel_full_pipeline() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let mut state = make_state();
        add_account(&mut state, &alice, 74_999_988, 2); // after escrow create
        add_account(&mut state, &bob, 50_000_000, 1);

        // Set Alice's OwnerCount to 1
        {
            let key = keylet::account_root_key(&alice);
            let data = state.state_map.lookup(&key).unwrap();
            let mut acct: serde_json::Value = serde_json::from_slice(data).unwrap();
            acct["OwnerCount"] = serde_json::Value::Number(1.into());
            state
                .state_map
                .insert(key, serde_json::to_vec(&acct).unwrap())
                .unwrap();
        }

        // Insert the Escrow object
        let escrow_obj = serde_json::json!({
            "LedgerEntryType": "Escrow",
            "Account": hex::encode(alice),
            "Destination": hex::encode(bob),
            "Amount": "25000000",
            "CancelAfter": 500000000,
            "OwnerNode": "0",
        });
        let esc_key = keylet::escrow_key(&alice, 1);
        state
            .state_map
            .insert(esc_key, serde_json::to_vec(&escrow_obj).unwrap())
            .unwrap();
        // ...in a ledger past CancelAfter. rippled refuses a cancel before it, whoever signs
        // (EscrowCancel.cpp:140-141). This test used to cancel at close time 10, which only our
        // old owner exception allowed.
        state.header.close_time = 500_000_001;

        // Alice cancels the escrow
        let tx = TxFields {
            account: alice,
            tx_type: "EscrowCancel".to_string(),
            fee: 12,
            sequence: 2,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::json!({
                "Owner": hex::encode(alice),
                "OfferSequence": 1,
            }),
            inner_batch: false,
        };

        let transactor = EscrowCancelTransactor;
        assert_eq!(transactor.preflight(&tx), TxResult::Success);

        let mods = {
            let mut sandbox = Sandbox::new(&state);
            assert_eq!(transactor.preclaim(&tx, &sandbox), TxResult::Success);
            assert_eq!(apply_common(&tx, &mut sandbox), TxResult::Success);
            assert_eq!(transactor.do_apply(&tx, &mut sandbox), TxResult::Success);

            // Alice gets her 25 XRP back: 74,999,988 - 12(fee) + 25,000,000 = 99,999,976
            assert_eq!(read_balance(&sandbox, &alice), 99_999_976);
            // Alice's OwnerCount: 1 → 0
            assert_eq!(read_owner_count(&sandbox, &alice), 0);
            // Escrow deleted
            assert!(!sandbox.exists(&esc_key));

            sandbox.into_modifications()
        };

        apply_modifications(&mut state, mods).unwrap();
        assert_eq!(read_balance_from_state(&state, &alice), 99_999_976);
    }

    #[test]
    fn escrow_cancel_preflight_missing_owner() {
        let alice = [0x01u8; 20];
        let tx = TxFields {
            account: alice,
            tx_type: "EscrowCancel".to_string(),
            fee: 12,
            sequence: 1,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::json!({
                // no Owner
                "OfferSequence": 1,
            }),
            inner_batch: false,
        };
        assert_eq!(EscrowCancelTransactor.preflight(&tx), TxResult::Malformed);
    }

    #[test]
    fn escrow_cancel_preflight_missing_offer_sequence() {
        let alice = [0x01u8; 20];
        let tx = TxFields {
            account: alice,
            tx_type: "EscrowCancel".to_string(),
            fee: 12,
            sequence: 1,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::json!({
                "Owner": hex::encode(alice),
                // no OfferSequence
            }),
            inner_batch: false,
        };
        assert_eq!(EscrowCancelTransactor.preflight(&tx), TxResult::Malformed);
    }

    fn enable_fix340(state: &mut LedgerState) {
        let am = serde_json::json!({
            "LedgerEntryType": "Amendments", "Flags": 0,
            "Amendments": [crate::ledger::amendments::FIX_CLEANUP_3_4_0],
        });
        state.state_map.insert(crate::ledger::keylet::amendments_key(), serde_json::to_vec(&am).unwrap()).unwrap();
    }

    /// fixCleanup3_4_0 (EscrowFinish.cpp:345-348): finishing one's OWN
    /// self-escrow onto a line deleted meanwhile — the escrow's reserve is
    /// recycled first, so the new line is judged at OwnerCount, not + 1.
    #[test]
    fn escrow_finish_self_escrow_reserve_is_recycled_under_fixcleanup340() {
        let sender = [0x01u8; 20];
        let issuer = [0x03u8; 20];
        let cur = crate::tx::offer::amount_currency20(
            &serde_json::json!({"currency": "STS", "issuer": hex::encode(issuer), "value": "1"}),
        )
        .unwrap();
        let mut state = make_state();
        add_account(&mut state, &sender, 50_000_000, 1);
        add_account(&mut state, &issuer, 50_000_000, 1);
        {
            let ikey = keylet::account_root_key(&issuer);
            let mut ia: serde_json::Value = serde_json::from_slice(&Sandbox::new(&state).read(&ikey).unwrap()).unwrap();
            ia["Flags"] = serde_json::json!(0x4000_0000u64);
            state.state_map.insert(ikey, serde_json::to_vec(&ia).unwrap()).unwrap();
        }
        let (lo, hi) = if sender < issuer { (sender, issuer) } else { (issuer, sender) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                        "value": if sender < issuer { "100" } else { "-100" }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
        });
        let lkey = keylet::ripple_state_key(&sender, &issuer, &cur);
        state.state_map.insert(lkey, serde_json::to_vec(&line).unwrap()).unwrap();
        let create = TxFields {
            account: sender, tx_type: "EscrowCreate".to_string(), fee: 12, sequence: 1,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(sender),
                "Amount": {"currency": "STS", "issuer": hex::encode(issuer), "value": "30"},
                "FinishAfter": 15,
            }),
            inner_batch: false,
        };
        let (r, sb) = run_tx(&state, &EscrowCreateTransactor, &create);
        assert_eq!(r, TxResult::Success);
        let mods = sb.modifications().clone();
        drop(sb);
        // The finish happens in a later ledger: past FinishAfter.
        state.header.close_time = 20;
        // Fold the create into the base, then delete the line (the owner
        // dropped it while the escrow was pending) and pin the XRP balance at
        // exactly the reserve for ONE object plus the fee.
        for (k, e) in mods {
            match e {
                crate::ledger::sandbox::SandboxEntry::Created(b) | crate::ledger::sandbox::SandboxEntry::Modified(b) => {
                    state.state_map.insert(k, b).unwrap();
                }
                crate::ledger::sandbox::SandboxEntry::Deleted => {
                    state.state_map.delete(&k).unwrap();
                }
            }
        }
        state.state_map.delete(&lkey).unwrap();
        let reserve_one = crate::ledger::fees::account_reserve(&Sandbox::new(&state), 1);
        {
            let akey = keylet::account_root_key(&sender);
            let mut a: serde_json::Value = serde_json::from_slice(&Sandbox::new(&state).read(&akey).unwrap()).unwrap();
            assert_eq!(a["OwnerCount"].as_u64(), Some(1), "the escrow is the owner's one object");
            a["Balance"] = serde_json::Value::String((reserve_one + 12).to_string());
            state.state_map.insert(akey, serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let finish = TxFields {
            account: sender, tx_type: "EscrowFinish".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({"Owner": hex::encode(sender), "OfferSequence": 1}),
            inner_batch: false,
        };
        let (r, _) = run_tx(&state, &EscrowFinishTransactor, &finish);
        assert_eq!(r, TxResult::NoLineInsufReserve, "pre-amendment: the escrow still counts, the line needs reserve for two");
        enable_fix340(&mut state);
        let (r, sb) = run_tx(&state, &EscrowFinishTransactor, &finish);
        assert_eq!(r, TxResult::Success, "recycled: the line takes the escrow's place");
        assert!(sb.exists(&lkey), "the line was re-created");
    }



    /// Finding 353: PREIMAGE-SHA-256 parsing and matching as rippled does it.
    #[test]
    fn preimage_sha256_conditions_parse_and_match() {
        use sha2::{Digest, Sha256};
        // the empty preimage: fulfillment A0 02 80 00; condition A0 25 80 20 <sha256("")> 81 01 00
        let fp: [u8; 32] = Sha256::digest(b"").into();
        let mut cond = vec![0xA0, 0x25, 0x80, 0x20];
        cond.extend_from_slice(&fp);
        cond.extend_from_slice(&[0x81, 0x01, 0x00]);
        let ful = vec![0xA0, 0x02, 0x80, 0x00];
        assert_eq!(parse_preimage_condition(&cond), Some((fp, 0)));
        assert_eq!(parse_preimage_fulfillment(&ful), Some(Vec::new()));
        assert!(check_condition(&ful, &cond));
        // a 32-byte preimage
        let pre = [0x42u8; 32];
        let fp2: [u8; 32] = Sha256::digest(pre).into();
        let mut cond2 = vec![0xA0, 0x25, 0x80, 0x20];
        cond2.extend_from_slice(&fp2);
        cond2.extend_from_slice(&[0x81, 0x01, 0x20]);
        let mut ful2 = vec![0xA0, 0x22, 0x80, 0x20];
        ful2.extend_from_slice(&pre);
        assert!(check_condition(&ful2, &cond2));
        assert!(!check_condition(&ful, &cond2), "wrong preimage");
        assert!(!check_condition(&ful2, &cond), "wrong condition");
        // cost must equal the preimage length
        let mut cond3 = cond2.clone();
        *cond3.last_mut().unwrap() = 0x21;
        assert!(!check_condition(&ful2, &cond3));
        // malformed: a primitive outer tag, trailing garbage, a long-tag form
        let mut bad = cond2.clone();
        bad[0] = 0x80;
        assert!(parse_preimage_condition(&bad).is_none());
        let mut trailing = cond2.clone();
        trailing.push(0x00);
        assert!(parse_preimage_condition(&trailing).is_none());
        assert!(parse_preimage_fulfillment(&[0xBF, 0x02, 0x80, 0x00]).is_none());
        // a preimage past 128 bytes is refused even when it would hash right
        let big = vec![0x01u8; 129];
        let mut fbig = vec![0xA0, 0x81, 0x83, 0x80, 0x81, 0x81];
        fbig.extend_from_slice(&big);
        assert!(parse_preimage_fulfillment(&fbig).is_none());
    }

    /// `parsePreamble` (utils.h:85-140) refuses a long-form length that comes
    /// to 0 (MalformedEncoding, :121-125), at every level: the empty preimage
    /// spelled A0 03 80 81 00 is no fulfillment, though A0 02 80 00 is. Other
    /// long forms with leading zero bytes still parse (rippled does not ask for
    /// minimal DER), as do the other preamble refusals.
    #[test]
    fn a_long_form_length_of_zero_is_malformed() {
        use sha2::{Digest, Sha256};
        let fp: [u8; 32] = Sha256::digest(b"").into();
        let cond = |fp_len: &[u8], cost: &[u8]| {
            let mut inner = vec![0x80];
            inner.extend_from_slice(fp_len);
            inner.extend_from_slice(&fp);
            inner.push(0x81);
            inner.extend_from_slice(cost);
            let mut c = vec![0xA0, inner.len() as u8];
            c.extend_from_slice(&inner);
            c
        };
        let empty_cond = cond(&[0x20], &[0x01, 0x00]);
        assert_eq!(parse_preimage_condition(&empty_cond), Some((fp, 0)));
        // The fulfillment: the preimage's length in long form, 0.
        let long_zero = [0xA0, 0x03, 0x80, 0x81, 0x00];
        assert!(parse_preimage_fulfillment(&long_zero).is_none());
        assert!(!check_condition(&long_zero, &empty_cond));
        assert!(parse_preimage_fulfillment(&[0xA0, 0x04, 0x80, 0x82, 0x00, 0x00]).is_none(), "two zero bytes");
        assert!(check_condition(&[0xA0, 0x02, 0x80, 0x00], &empty_cond), "the short form parses");
        // The outer length in long form, 0 (and the buffer otherwise consistent).
        assert!(parse_preimage_fulfillment(&[0xA0, 0x81, 0x00]).is_none());
        // A long-form length that is not zero parses, leading zero bytes and all.
        let long_two = [0xA0, 0x84, 0x00, 0x00, 0x00, 0x02, 0x80, 0x00];
        assert_eq!(parse_preimage_fulfillment(&long_two), Some(Vec::new()));
        assert_eq!(parse_preimage_fulfillment(&[0xA0, 0x04, 0x80, 0x82, 0x00, 0x01, 0x61]), None, "outer length 4 over a 5-byte remainder");
        assert_eq!(parse_preimage_fulfillment(&[0xA0, 0x05, 0x80, 0x82, 0x00, 0x01, 0x61]), Some(b"a".to_vec()));
        // In a condition: the fingerprint's length (0 is also not 32) and the cost's.
        assert_eq!(parse_preimage_condition(&cond(&[0x81, 0x20], &[0x01, 0x00])), Some((fp, 0)), "long-form 32 parses");
        assert!(parse_preimage_condition(&cond(&[0x81, 0x00], &[0x01, 0x00])).is_none());
        assert!(parse_preimage_condition(&cond(&[0x20], &[0x81, 0x00])).is_none(), "cost length 0 in long form");
        assert_eq!(parse_preimage_condition(&cond(&[0x20], &[0x81, 0x01, 0x00])), Some((fp, 0)), "cost length 1 in long form");
        // The other preamble refusals: a long form counting 0 bytes, more than 8, more than are left.
        assert!(parse_preimage_fulfillment(&[0xA0, 0x80, 0x80, 0x00]).is_none());
        let mut nine = vec![0xA0, 0x89];
        nine.extend_from_slice(&[0; 8]);
        nine.extend_from_slice(&[0x02, 0x80, 0x00]);
        assert!(parse_preimage_fulfillment(&nine).is_none());
        assert!(parse_preimage_fulfillment(&[0xA0, 0x82, 0x00]).is_none());
        assert!(parse_preimage_fulfillment(&[0xA0]).is_none(), "a one-byte preamble");
    }

    /// Finding 356: an EscrowFinish into a destination under lsfDepositAuth
    /// by anyone but the destination or a preauthorized account is
    /// tecNO_PERMISSION (verifyDepositPreauth, EscrowFinish.cpp:316).
    #[test]
    fn escrow_finish_into_a_deposit_auth_destination_needs_preauth() {
        let owner = [0x11u8; 20];
        let dest = [0x22u8; 20];
        let finisher = [0x33u8; 20];
        let mut state = make_state();
        add_account(&mut state, &owner, 50_000_000, 1);
        add_account(&mut state, &dest, 50_000_000, 1);
        add_account(&mut state, &finisher, 50_000_000, 1);
        {
            let dkey = keylet::account_root_key(&dest);
            let mut d: serde_json::Value = serde_json::from_slice(&Sandbox::new(&state).read(&dkey).unwrap()).unwrap();
            d["Flags"] = serde_json::json!(0x0100_0000u64);
            state.state_map.insert(dkey, serde_json::to_vec(&d).unwrap()).unwrap();
        }
        let create = TxFields {
            account: owner, tx_type: "EscrowCreate".to_string(), fee: 12, sequence: 1,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({"Destination": hex::encode(dest), "Amount": "1000000", "FinishAfter": 15}),
            inner_batch: false,
        };
        let (r, sb) = run_tx(&state, &EscrowCreateTransactor, &create);
        assert_eq!(r, TxResult::Success);
        let mods = sb.modifications().clone();
        drop(sb);
        state.header.close_time = 20;
        for (k, e) in mods {
            match e {
                crate::ledger::sandbox::SandboxEntry::Created(b) | crate::ledger::sandbox::SandboxEntry::Modified(b) => {
                    state.state_map.insert(k, b).unwrap();
                }
                crate::ledger::sandbox::SandboxEntry::Deleted => {
                    state.state_map.delete(&k).unwrap();
                }
            }
        }
        let finish = |who: [u8; 20]| TxFields {
            account: who, tx_type: "EscrowFinish".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({"Owner": hex::encode(owner), "OfferSequence": 1}),
            inner_batch: false,
        };
        let (r, _) = run_tx(&state, &EscrowFinishTransactor, &finish(finisher));
        assert_eq!(r, TxResult::NoPermission, "a stranger cannot push funds into a DepositAuth account");
        let (r, _) = run_tx(&state, &EscrowFinishTransactor, &finish(owner));
        assert_eq!(r, TxResult::NoPermission, "nor can the owner");
        let (r, _) = run_tx(&state, &EscrowFinishTransactor, &finish(dest));
        assert_eq!(r, TxResult::Success, "the destination itself may");
        state.state_map.insert(keylet::deposit_preauth_key(&dest, &finisher), serde_json::to_vec(&serde_json::json!({"LedgerEntryType": "DepositPreauth", "Account": hex::encode(dest), "Authorize": hex::encode(finisher), "Flags": 0, "OwnerNode": "0"})).unwrap()).unwrap();
        let (r, _) = run_tx(&state, &EscrowFinishTransactor, &finish(finisher));
        assert_eq!(r, TxResult::Success, "a preauthorized finisher may");
    }

    mod cleanup350;
}
