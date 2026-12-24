//! TrustSet transaction — create or modify trust lines (RippleState).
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

/// TrustSet transactor.
pub struct TrustSetTransactor;

impl TrustSetTransactor {
    /// Decode an account id from a tx-field string. Mainnet JSON encodes the
    /// LimitAmount issuer as a base58 classic address (`r…`); the engine's own
    /// internal state uses 20-byte hex. Accept both so real transactions parse.
    fn decode_issuer(s: &str) -> Option<[u8; 20]> {
        if let Ok(bytes) = hex::decode(s) {
            if bytes.len() == 20 {
                let mut a = [0u8; 20];
                a.copy_from_slice(&bytes);
                return Some(a);
            }
        }
        xrpl_core::types::AccountId::from_address(s).ok().map(|a| a.0)
    }

    fn extract_limit_amount(tx: &TxFields) -> Option<(&str, [u8; 20])> {
        let limit = tx.fields.get("LimitAmount")?;
        let currency = limit.get("currency")?.as_str()?;
        let issuer = Self::decode_issuer(limit.get("issuer")?.as_str()?)?;
        Some((currency, issuer))
    }

    /// Whether the sender's side of the (post-tx) trust line holds an
    /// *interest* — a non-default flag/quality/limit/balance that obliges the
    /// sender to reserve for the line. Faithful port of rippled SetTrust's
    /// `bLowReserveSet`/`bHighReserveSet` for the sender's side only (the sole
    /// side whose reserve rippled can newly charge, and thus the only side that
    /// drives `bReserveIncrease`). Reserve enforcement keys off THIS, not off a
    /// naive "limit != 0" — e.g. #105765230 clears NoRipple with limit 0 yet
    /// still triggers `tecINSUF_RESERVE_LINE` because a cleared NoRipple differs
    /// from a non-DefaultRipple account's default.
    ///
    /// Returns `(reserve_set, currently_reserved)` for the sender's side.
    fn sender_reserve_state(
        tx: &TxFields,
        sandbox: &Sandbox,
        line: &serde_json::Value,
        issuer: &[u8; 20],
    ) -> (bool, bool) {
        const LSF_LOW_RESERVE: u64 = 0x0001_0000;
        const LSF_HIGH_RESERVE: u64 = 0x0002_0000;
        const LSF_LOW_NO_RIPPLE: u64 = 0x0010_0000;
        const LSF_HIGH_NO_RIPPLE: u64 = 0x0020_0000;
        const LSF_LOW_FREEZE: u64 = 0x0040_0000;
        const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
        const LSF_DEFAULT_RIPPLE: u64 = 0x0080_0000; // AccountRoot flag
        const TF_SET_NO_RIPPLE: u64 = 0x0002_0000;
        const TF_CLEAR_NO_RIPPLE: u64 = 0x0004_0000;
        const TF_SET_FREEZE: u64 = 0x0010_0000;
        const TF_CLEAR_FREEZE: u64 = 0x0020_0000;
        const QUALITY_ONE: u64 = 1_000_000_000;

        let sender_low = &tx.account < issuer;
        let (no_ripple_bit, freeze_bit, reserve_bit, q_in_field, q_out_field) = if sender_low {
            (LSF_LOW_NO_RIPPLE, LSF_LOW_FREEZE, LSF_LOW_RESERVE, "LowQualityIn", "LowQualityOut")
        } else {
            (LSF_HIGH_NO_RIPPLE, LSF_HIGH_FREEZE, LSF_HIGH_RESERVE, "HighQualityIn", "HighQualityOut")
        };

        let flags_in = line["Flags"].as_u64().unwrap_or(0);
        let txf = tx.fields.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0);

        // Low-account balance sign (line Balance is stored low-perspective).
        let bal = line["Balance"]["value"].as_str().unwrap_or("0");
        let bal_zero = bal == "0" || bal == "-0";
        let bal_neg = !bal_zero && bal.starts_with('-');
        let bal_pos = !bal_zero && !bal_neg;
        // Sender's balance is in-favor when the low-side balance leans their way.
        let sender_balance_positive = if sender_low { bal_pos } else { bal_neg };
        // "Cannot set noRipple on a negative balance" gate.
        let sender_balance_nonneg = if sender_low { !bal_neg } else { !bal_pos };

        // Post-tx NoRipple state for the sender's side.
        let mut no_ripple_set = flags_in & no_ripple_bit != 0;
        if txf & TF_SET_NO_RIPPLE != 0 && txf & TF_CLEAR_NO_RIPPLE == 0 {
            if sender_balance_nonneg {
                no_ripple_set = true;
            }
        } else if txf & TF_CLEAR_NO_RIPPLE != 0 && txf & TF_SET_NO_RIPPLE == 0 {
            no_ripple_set = false;
        }

        // Post-tx freeze state (simple set/clear, matching do_apply).
        let mut freeze_set = flags_in & freeze_bit != 0;
        if txf & TF_SET_FREEZE != 0 && txf & TF_CLEAR_FREEZE == 0 {
            freeze_set = true;
        } else if txf & TF_CLEAR_FREEZE != 0 && txf & TF_SET_FREEZE == 0 {
            freeze_set = false;
        }

        // Post-tx quality on the sender's side (tx value if setting, else line).
        let norm_quality = |q: u64| if q == QUALITY_ONE { 0 } else { q };
        let q_in = match tx.fields.get("QualityIn").and_then(|v| v.as_u64()) {
            Some(q) => norm_quality(q),
            None => norm_quality(line.get(q_in_field).and_then(|v| v.as_u64()).unwrap_or(0)),
        };
        let q_out = match tx.fields.get("QualityOut").and_then(|v| v.as_u64()) {
            Some(q) => norm_quality(q),
            None => norm_quality(line.get(q_out_field).and_then(|v| v.as_u64()).unwrap_or(0)),
        };

        // Sender's new limit (the tx sets the sender's side to LimitAmount).
        let new_limit = tx.fields["LimitAmount"]["value"].as_str().unwrap_or("0");
        let limit_nonzero = new_limit != "0";

        // Sender account's DefaultRipple flag.
        let sender_default_ripple = sandbox
            .read(&keylet::account_root_key(&tx.account))
            .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            .map(|a| a["Flags"].as_u64().unwrap_or(0) & LSF_DEFAULT_RIPPLE != 0)
            .unwrap_or(false);

        let reserve_set = q_in != 0
            || q_out != 0
            || ((!no_ripple_set) != sender_default_ripple)
            || freeze_set
            || limit_nonzero
            || sender_balance_positive
            || crate::tx::alphanet::firewall::on_line(line, !sender_low);
        let currently_reserved = flags_in & reserve_bit != 0;
        (reserve_set, currently_reserved)
    }

    /// Build the 20-byte currency code from a 3-char ISO code.
    fn currency_code(iso: &str) -> [u8; 20] {
        let mut code = [0u8; 20];
        if iso.len() == 3 {
            // Standard currency: 12 zero bytes + 3 ASCII bytes + 5 zero bytes
            code[12] = iso.as_bytes()[0];
            code[13] = iso.as_bytes()[1];
            code[14] = iso.as_bytes()[2];
        } else if iso.len() == 40 {
            // Hex currency code
            if let Ok(bytes) = hex::decode(iso) {
                if bytes.len() == 20 {
                    code.copy_from_slice(&bytes);
                }
            }
        }
        code
    }
}

impl Transactor for TrustSetTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "TrustSet" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("LimitAmount").is_none() {
            return TxResult::Malformed;
        }
        // Reject self-trust-lines: account cannot trust itself
        if let Some((_, issuer)) = Self::extract_limit_amount(tx) {
            if tx.account == issuer {
                return TxResult::Malformed;
            }
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        let Some(data) = sandbox.read(&acct_key) else {
            return TxResult::NoAccount;
        };
        let Ok(acct) = serde_json::from_slice::<serde_json::Value>(&data) else {
            return TxResult::Malformed;
        };
        // Finding 316 (fuzz flag:setfauth on 107060755 2A1407585FEC):
        // tfSetfAuth on an account without lsfRequireAuth is
        // tefNO_AUTH_REQUIRED (SetTrust.cpp:204-210).
        let tx_flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        if tx_flags & 0x0001_0000 != 0 && acct["Flags"].as_u64().unwrap_or(0) & 0x0004_0000 == 0 {
            return TxResult::NoAuthRequired;
        }

        let Some((currency_str, issuer)) = Self::extract_limit_amount(tx) else {
            return TxResult::Malformed;
        };

        // Destination rules (TrustSet.cpp:220-278), in rippled's order —
        // both run in preclaim, before any reserve arithmetic. The line's
        // counterparty is the LimitAmount's issuer, whose AccountRoot is
        // hydrated for every tx (collect_issuers).
        //
        // Finding 161 (#106759500 D92BD1028719 and six more from rMY7ERFxNN
        // in the same day, all "RLUSD" lines toward rQhWct2f…, an account
        // that does not exist): with AMM (or SingleAssetVault) enabled a
        // missing destination is tecNO_DST — `if ((ammEnabled(rules) ||
        // featureSingleAssetVault) && sleDst == nullptr) return tecNO_DST;`,
        // TrustSet.cpp:213-216 — and both amendments are live on mainnet.
        // We skipped every destination rule when the root was absent and
        // created the line: a RippleState, two directory entries and an
        // OwnerCount against mainnet's fee-only root.
        {
            let currency = Self::currency_code(currency_str);
            let dst_key = keylet::account_root_key(&issuer);
            let Some(dst) = sandbox
                .read(&dst_key)
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            else {
                return TxResult::NoDst;
            };
            {
                let line_exists =
                    sandbox.exists(&keylet::ripple_state_key(&tx.account, &issuer, &currency));
                // lsfDisallowIncomingTrustline, softened by
                // fixDisallowIncomingV1: an EXISTING line may still be
                // adjusted; only a NEW one is refused (:220-236).
                if dst["Flags"].as_u64().unwrap_or(0) & 0x2000_0000 != 0 && !line_exists {
                    return TxResult::NoPermission;
                }
                // Pseudo-account destinations (:238-278). An AMM accepts a
                // NEW line only for its own LP token on a non-empty pool;
                // Vault/LoanBroker accept none.
                //
                // #106250239 2BC6AFA8: a bot (memo "OWNER_OVERRIDE") opens a
                // 1e9 PLHINX line toward rn8dw362…, which carries AMMID — a
                // pool account. PLHINX is not the pool's LP token, so
                // mainnet takes the fee and refuses; we created the line
                // (5 mutations against 1).
                if !line_exists {
                    if let Some(ammid) = dst.get("AMMID").and_then(|v| v.as_str()) {
                        let amm_key = hex::decode(ammid)
                            .ok()
                            .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                            .map(xrpl_core::types::Hash256);
                        let amm = amm_key.and_then(|k| {
                            sandbox
                                .read(&k)
                                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                        });
                        if let Some(amm) = amm {
                            if matches!(
                                amm["LPTokenBalance"]["value"].as_str(),
                                Some("0") | Some("-0")
                            ) {
                                return TxResult::AmmEmpty;
                            }
                            let lp_cur = amm["LPTokenBalance"]["currency"]
                                .as_str()
                                .and_then(|c| hex::decode(c).ok());
                            if lp_cur.as_deref() != Some(&currency[..]) {
                                return TxResult::NoPermission;
                            }
                        } else if currency[0] != 0x03 {
                            // Unhydrated pool: an exact LP comparison is
                            // impossible, but a currency without the 0x03 LP
                            // prefix can never be any AMM's LP token. (An
                            // empty pool would say tecAMM_EMPTY instead —
                            // undecidable here; the probe hydrates the AMM
                            // object for issuers carrying AMMID, so this
                            // fallback covers only stale fixtures.)
                            return TxResult::NoPermission;
                        }
                    } else if dst.get("VaultID").is_some() || dst.get("LoanBrokerID").is_some() {
                        return TxResult::NoPermission;
                    }
                }
            }
        }

        // TrustSet::preclaim's freeze invariants (TrustSet.cpp:237-282, in
        // force since DeepFreeze): a NoFreeze issuer may not freeze or
        // deep-freeze; setting and clearing in one tx is refused; and the
        // resulting line may not be deep-frozen without being frozen — which
        // also refuses clearing the plain freeze while deep-frozen. All
        // tecNO_PERMISSION, and they run BEFORE the reserve and redundancy
        // checks below (those are doApply's). Finding 167.
        {
            const TF_SET_FREEZE: u64 = 0x0010_0000;
            const TF_CLEAR_FREEZE: u64 = 0x0020_0000;
            const TF_SET_DEEP_FREEZE: u64 = 0x0040_0000;
            const TF_CLEAR_DEEP_FREEZE: u64 = 0x0080_0000;
            const LSF_NO_FREEZE: u64 = 0x0020_0000;
            let txf = tx.fields.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0);
            let (set_f, clr_f) = (txf & TF_SET_FREEZE != 0, txf & TF_CLEAR_FREEZE != 0);
            let (set_d, clr_d) = (txf & TF_SET_DEEP_FREEZE != 0, txf & TF_CLEAR_DEEP_FREEZE != 0);
            let no_freeze = acct["Flags"].as_u64().unwrap_or(0) & LSF_NO_FREEZE != 0;
            if no_freeze && (set_f || set_d) {
                return TxResult::NoPermission;
            }
            if (set_f || set_d) && (clr_f || clr_d) {
                return TxResult::NoPermission;
            }
            let high = tx.account > issuer;
            let (fz_bit, deep_bit): (u64, u64) =
                if high { (0x0080_0000, 0x0400_0000) } else { (0x0040_0000, 0x0200_0000) };
            let cur = Self::currency_code(currency_str);
            let mut lf = sandbox
                .read(&keylet::ripple_state_key(&tx.account, &issuer, &cur))
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                .and_then(|l| l["Flags"].as_u64())
                .unwrap_or(0);
            if set_f && !clr_f && !no_freeze {
                lf |= fz_bit;
            } else if clr_f && !set_f {
                lf &= !fz_bit;
            }
            if set_d && !clr_d && !no_freeze {
                lf |= deep_bit;
            } else if clr_d && !set_d {
                lf &= !deep_bit;
            }
            if lf & deep_bit != 0 && lf & fz_bit == 0 {
                return TxResult::NoPermission;
            }
        }
        // Owner reserve required to gain a trust line. rippled SetTrust:
        // reserve is NOT enforced until the account owns >= 2 objects — the
        // gateway-funding carve-out — otherwise accountReserve(ownerCount + 1).
        // Finding 415 — rippled reads ownerCount in doApply (TrustSet.cpp:330),
        // after consumeSeqProxy has deleted a spending Ticket; we judge here in
        // preclaim, so the spent ticket comes off first (the F402/F404 class).
        // Testnet campaign 26 B ts1/ts3/ts5/ts8: OC 2 → 1 is the free tier
        // (tes at 1.2 XRP), OC 3 needs reserve(3) not reserve(4) — the network
        // creates the line where we answered tecNO_LINE_INSUF_RESERVE /
        // tecINSUF_RESERVE_LINE.
        let spent = crate::tx::alphanet::proposals::spent(tx, sandbox);
        let by = sponsor::payer(tx, &tx.account);
        let reserve_create = if by.is_none() && sponsor::owns(&acct) - spent < 2 { 0 } else { sponsor::reserve(sandbox, &acct, 1 - spent, 0) };
        // preclaim runs before apply_common deducts the fee → this IS
        // rippled's preFeeBalance_.
        let balance = acct["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        // A sponsor pays from the first entry on: the two free ones are the account's own.
        let too_little = |code| match by {
            None => balance < reserve_create,
            Some(_) => sponsor::check_before_fee(sandbox, tx, &tx.account, balance, by, 1, code).is_err(),
        };

        let currency = Self::currency_code(currency_str);
        let line_key = keylet::ripple_state_key(&tx.account, &issuer, &currency);

        if let Some(line_data) = sandbox.read(&line_key) {
            // Existing line: charge the sender only when this tx flips their
            // side from unreserved to reserved (bReserveIncrease) and they
            // cannot cover the incremental reserve → tecINSUF_RESERVE_LINE
            // (#105765230, #105765676, #105779597, #105795073, #105796649).
            if let Ok(line) = serde_json::from_slice::<serde_json::Value>(&line_data) {
                // Finding 199: "Cannot set noRipple on a negative balance" —
                // TrustSet::doApply, the first refusal on an existing line
                // and ahead of its reserve check:
                //     if (bSetNoRipple && !bClearNoRipple) {
                //         if ((bHigh ? saHighBalance : saLowBalance) >= beast::zero)
                //             uFlagsOut |= (bHigh ? lsfHighNoRipple : lsfLowNoRipple);
                //         else
                //             return tecNO_PERMISSION;
                //     }
                // The sender's balance is the stored (low-perspective) one
                // negated for the high side. #106814855 4C02C566F2A3 and
                // #106814864 8B679340DE6E (r4bCkC8, tfSetNoRipple on its XRR
                // line toward rDdfed7Sh, which holds 899,000,000 XRR r4bCkC8
                // issued): mainnet claims the fee; we set the flag
                // (do_apply's unconditional `lf |= no_ripple_bit`) and wrote
                // the line — a ter mismatch and an extra object.
                {
                    const TF_SET_NO_RIPPLE: u64 = 0x0002_0000;
                    const TF_CLEAR_NO_RIPPLE: u64 = 0x0004_0000;
                    let txf = tx.fields.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0);
                    if txf & TF_SET_NO_RIPPLE != 0 && txf & TF_CLEAR_NO_RIPPLE == 0 {
                        let bal = line["Balance"]["value"].as_str().unwrap_or("0");
                        let bal_zero = bal == "0" || bal == "-0";
                        let bal_neg = !bal_zero && bal.starts_with('-');
                        let sender_negative = if tx.account < issuer { bal_neg } else { !bal_zero && !bal_neg };
                        if sender_negative {
                            return TxResult::NoPermission;
                        }
                    }
                }
                let (reserve_set, currently_reserved) =
                    Self::sender_reserve_state(tx, sandbox, &line, &issuer);
                let reserve_increase = reserve_set && !currently_reserved;
                if reserve_increase && too_little(TxResult::InsufReserveLine) {
                    return TxResult::InsufReserveLine;
                }
            }
        } else {
            // New line. rippled orders these two checks: the redundant guard
            // fires BEFORE the reserve guard, so replicate that order.
            const QUALITY_ONE: u64 = 1_000_000_000;
            const TF_SETF_AUTH: u64 = 0x0001_0000;
            let txf = tx.fields.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0);
            let limit_zero = tx.fields["LimitAmount"]["value"].as_str().unwrap_or("0") == "0";
            let q_in = tx.fields.get("QualityIn").and_then(|v| v.as_u64());
            let q_out = tx.fields.get("QualityOut").and_then(|v| v.as_u64());
            // Only QualityOut is folded to 0 when it is QUALITY_ONE (TrustSet.cpp:340); a QualityIn of
            // QUALITY_ONE is a setting, so it is not redundant (#108119206).
            let setting_q_in = matches!(q_in, Some(q) if q != 0);
            let setting_q_out = matches!(q_out, Some(q) if q != 0 && q != QUALITY_ONE);
            let set_auth = txf & TF_SETF_AUTH != 0;
            if limit_zero && !setting_q_in && !setting_q_out && !set_auth {
                // Setting a non-existent line to defaults changes nothing
                // (#105765676 DD72D291).
                return TxResult::NoLineRedundant;
            }
            if too_little(TxResult::NoLineInsufReserve) {
                return TxResult::NoLineInsufReserve;
            }
        }

        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let (currency_str, issuer) = match Self::extract_limit_amount(tx) {
            Some(v) => v,
            None => return TxResult::Malformed,
        };

        let currency = Self::currency_code(currency_str);
        let line_key = keylet::ripple_state_key(&tx.account, &issuer, &currency);

        if let Some(data) = sandbox.read(&line_key) {
            // Trust line exists — update the correct side (LowLimit or HighLimit).
            // RippleState has LowLimit (lower account) and HighLimit (higher account).
            // Determine which side the sender is on by lexicographic comparison.
            if let Ok(mut line) = serde_json::from_slice::<serde_json::Value>(&data) {
                let new_value = tx.fields["LimitAmount"]["value"].as_str().unwrap_or("0");
                if tx.account < issuer {
                    // Sender is the low side
                    line["LowLimit"]["value"] = serde_json::Value::String(new_value.to_string());
                } else {
                    // Sender is the high side
                    line["HighLimit"]["value"] = serde_json::Value::String(new_value.to_string());
                }
                // Finding 188: the sender-side quality fields — `bHigh ?
                // sfHighQualityIn : sfLowQualityIn` (and Out) — are SET when the
                // transaction's value is non-zero and not QUALITY_ONE and
                // `makeFieldAbsent` otherwise (TrustSet.cpp doApply). This used
                // to copy the transaction's QualityIn/QualityOut onto the line
                // under the TRANSACTION field names, so a RippleState went out
                // carrying sfQualityIn (20) / sfQualityOut (21) — and a real
                // quality never reached its side field. #106800767 5DDFFF08DAD2
                // (rKYS7VMBjX, QualityIn 0, QualityOut 0 on an existing
                // Greyhound line): mainnet 211 bytes, ours 223.
                //
                // Finding 422: only QualityOut folds QUALITY_ONE to 0 first
                // (TrustSet.cpp:340); `uQualityIn` keeps it, so a QualityIn
                // of 1e9 is STORED. #108119206/208/211 (rJ3EcP8X, RLUSD lines,
                // QualityIn 1000000000): mainnet set HighQualityIn, we cleared it.
                {
                    const QUALITY_ONE: u64 = 1_000_000_000;
                    let sender_low = tx.account < issuer;
                    let (qin_f, qout_f) = if sender_low {
                        ("LowQualityIn", "LowQualityOut")
                    } else {
                        ("HighQualityIn", "HighQualityOut")
                    };
                    for (txf, lf, folds_one) in [("QualityIn", qin_f, false), ("QualityOut", qout_f, true)] {
                        if let Some(q) = tx.fields.get(txf).and_then(|v| v.as_u64()) {
                            if q == 0 || (folds_one && q == QUALITY_ONE) {
                                if let Some(o) = line.as_object_mut() {
                                    o.remove(lf);
                                }
                            } else {
                                line[lf] = serde_json::json!(q);
                            }
                        }
                    }
                }

                // Apply the tx's tf-flags to the SENDER's side of the line
                // (tfSetNoRipple/tfClearNoRipple/tfSetFreeze/tfClearFreeze)
                // BEFORE the default-state test below — rippled evaluates
                // deletability on the post-flag state.
                {
                    const TF_SET_NO_RIPPLE: u64 = 0x0002_0000;
                    const TF_CLEAR_NO_RIPPLE: u64 = 0x0004_0000;
                    const TF_SET_FREEZE: u64 = 0x0010_0000;
                    const TF_CLEAR_FREEZE: u64 = 0x0020_0000;
                    let txf = tx.fields.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0);
                    let sender_low = tx.account < issuer;
                    const TF_SETF_AUTH: u64 = 0x0001_0000;
                    let (no_ripple_bit, freeze_bit, auth_bit) = if sender_low {
                        (0x0010_0000u64, 0x0040_0000u64, 0x0004_0000u64) // low: NoRipple, Freeze, Auth
                    } else {
                        (0x0020_0000u64, 0x0080_0000u64, 0x0008_0000u64) // high: NoRipple, Freeze, Auth
                    };
                    let mut lf = line["Flags"].as_u64().unwrap_or(0);
                    // tfSetfAuth authorises the counterparty to hold the
                    // sender's IOU: `uFlagsOut |= (bHigh ? lsfHighAuth :
                    // lsfLowAuth)` (TrustSet.cpp:553-556). There is deliberately
                    // no clear — authorisation is one-way in XRPL.
                    //
                    // We honoured tfSetfAuth in preclaim's redundancy test but
                    // never APPLIED it, so a TrustSet whose only effect is the
                    // auth bit left the line untouched. #105814446 E4C89E28625D
                    // sets it on an existing CAPYS line; mainnet Modifies
                    // D65919CA, we emitted 3 nodes to its 4.
                    if txf & TF_SETF_AUTH != 0 {
                        lf |= auth_bit;
                    }
                    // Set only without the matching clear, clear only without
                    // the set (TrustSet::doApply); a negative sender balance
                    // was refused in preclaim (finding 199).
                    if txf & TF_SET_NO_RIPPLE != 0 && txf & TF_CLEAR_NO_RIPPLE == 0 {
                        lf |= no_ripple_bit;
                    } else if txf & TF_CLEAR_NO_RIPPLE != 0 && txf & TF_SET_NO_RIPPLE == 0 {
                        lf &= !no_ripple_bit;
                    }
                    // computeFreezeFlags (TrustSet.cpp:43-58): set wins
                    // only without the matching clear; deep freeze has its
                    // own pair (tfSetDeepFreeze 0x400000 / tfClearDeepFreeze
                    // 0x800000 → lsfLow/HighDeepFreeze). Finding 167.
                    const TF_SET_DEEP_FREEZE: u64 = 0x0040_0000;
                    const TF_CLEAR_DEEP_FREEZE: u64 = 0x0080_0000;
                    let deep_bit: u64 = if sender_low { 0x0200_0000 } else { 0x0400_0000 };
                    if txf & TF_SET_FREEZE != 0 && txf & TF_CLEAR_FREEZE == 0 {
                        lf |= freeze_bit;
                    } else if txf & TF_CLEAR_FREEZE != 0 && txf & TF_SET_FREEZE == 0 {
                        lf &= !freeze_bit;
                    }
                    if txf & TF_SET_DEEP_FREEZE != 0 && txf & TF_CLEAR_DEEP_FREEZE == 0 {
                        lf |= deep_bit;
                    } else if txf & TF_CLEAR_DEEP_FREEZE != 0 && txf & TF_SET_DEEP_FREEZE == 0 {
                        lf &= !deep_bit;
                    }
                    line["Flags"] = serde_json::Value::Number(lf.into());
                }

                // Default-line deletion (mirrors rippled SetTrust): after the
                // limit update, each side keeps the line only if it still has
                // an *interest* — a limit, a balance in its favor, quality
                // settings, freeze, auth, or a NoRipple state differing from
                // its account default. A side's default NoRipple is SET iff
                // its account lacks lsfDefaultRipple, so "non-default" is the
                // elegant `noRipple == defaultRipple`. No interest on either
                // side + zero balance → delete the RippleState, unlink it from
                // both owners' directories (via the line's LowNode/HighNode
                // page hints, rippled's no-walk design), and decrement
                // OwnerCount for each side whose reserve flag was set.
                const LSF_LOW_RESERVE: u64 = 0x0001_0000;
                const LSF_HIGH_RESERVE: u64 = 0x0002_0000;
                const LSF_LOW_NO_RIPPLE: u64 = 0x0010_0000;
                const LSF_HIGH_NO_RIPPLE: u64 = 0x0020_0000;
                const LSF_LOW_FREEZE: u64 = 0x0040_0000;
                const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
                const LSF_DEFAULT_RIPPLE: u64 = 0x0080_0000; // AccountRoot flag

                let flags = line["Flags"].as_u64().unwrap_or(0);
                let bal = line["Balance"]["value"].as_str().unwrap_or("0");
                let bal_zero = bal == "0" || bal == "-0";
                let bal_pos = !bal_zero && !bal.starts_with('-');
                let bal_neg = !bal_zero && bal.starts_with('-');
                let limit_zero = |side: &str| line[side]["value"].as_str().unwrap_or("0") == "0";
                // Finding 407: a stored quality of QUALITY_ONE is no quality. rippled reads the line's qualities and
                // zeroes QUALITY_ONE before this decision (TrustSet.cpp: `if (QUALITY_ONE == uHighQualityIn)
                // uHighQualityIn = 0`, the same for Low and for QualityOut). A TrustSet with QualityIn = 1e9 STORES
                // it, so a line can carry it; counting it as an interest kept #107311328 59262A2D67A7's line (and
                // its reserve) that mainnet deleted.
                const QUALITY_ONE: u64 = 1_000_000_000;
                let quality = |f: &str| {
                    let q = line.get(f).and_then(|v| v.as_u64()).unwrap_or(0);
                    q != 0 && q != QUALITY_ONE
                };
                let (low_id, high_id) = if tx.account < issuer {
                    (tx.account, issuer)
                } else {
                    (issuer, tx.account)
                };
                let default_ripple = |data: Option<&[u8]>| {
                    data.and_then(|d| serde_json::from_slice::<serde_json::Value>(d).ok())
                        .map(|a| a["Flags"].as_u64().unwrap_or(0) & LSF_DEFAULT_RIPPLE != 0)
                        .unwrap_or(false)
                };
                let low_root = sandbox.read(&keylet::account_root_key(&low_id));
                let high_root = sandbox.read(&keylet::account_root_key(&high_id));
                let low_dr = default_ripple(low_root.as_deref());
                let high_dr = default_ripple(high_root.as_deref());
                // ⚠ AUTH IS NOT AN INTEREST. rippled's bLowReserveSet /
                // bHighReserveSet (SetTrust.cpp:611-620) are exactly quality-in,
                // quality-out, NoRipple-vs-DefaultRipple, freeze, limit and
                // balance. There is no lsfLowAuth/lsfHighAuth term. We had one,
                // so a single authorisation bit pinned a line open forever:
                // #106110230 4893BD092441 zeroed the low limit on a line
                // carrying lsfHighAuth and mainnet deleted it while we Modified.
                let low_interest = !limit_zero("LowLimit")
                    || bal_pos
                    || quality("LowQualityIn")
                    || quality("LowQualityOut")
                    || ((flags & LSF_LOW_NO_RIPPLE != 0) == low_dr)
                    || flags & LSF_LOW_FREEZE != 0
                    || crate::tx::alphanet::firewall::on_line(&line, false);
                let high_interest = !limit_zero("HighLimit")
                    || bal_neg
                    || quality("HighQualityIn")
                    || quality("HighQualityOut")
                    || ((flags & LSF_HIGH_NO_RIPPLE != 0) == high_dr)
                    || flags & LSF_HIGH_FREEZE != 0
                    || crate::tx::alphanet::firewall::on_line(&line, true);

                if bal_zero && !low_interest && !high_interest {
                    let hint = |v: &serde_json::Value| -> Option<u64> {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
                    };
                    let low_hint = hint(&line["LowNode"]);
                    let high_hint = hint(&line["HighNode"]);
                    // rippled updates the line's SLE, then trustDelete erases that version: the metadata's
                    // DeletedNode FinalFields carry the new limit and flags (as #107541106's payment shows for
                    // rippleCreditIOU's delete).
                    // The reserve-clear blocks run first (SetTrust.cpp:645-665: `uFlagsOut &= ~lsf*Reserve` for a
                    // reserved side with no interest, which on a delete is every reserved side), so the erased
                    // version carries neither reserve bit (#107541200: 0x220000 → mainnet's 0x200000).
                    let mut erased = line.clone();
                    erased["Flags"] = serde_json::Value::from(flags & !(LSF_LOW_RESERVE | LSF_HIGH_RESERVE));
                    for field in ["LowSponsor", "HighSponsor"] {
                        erased.as_object_mut().map(|o| o.remove(field));
                    }
                    sandbox.write(line_key, serde_json::to_vec(&erased).unwrap_or_default());
                    sandbox.delete(line_key);
                    crate::ledger::directory::owner_dir_remove(sandbox, &low_id, &line_key, low_hint, false);
                    crate::ledger::directory::owner_dir_remove(sandbox, &high_id, &line_key, high_hint, false);
                    // `trustDelete` (View.cpp) adjusts NO OwnerCount — it only
                    // unlinks both directories and erases the line. Every
                    // OwnerCount move comes from rippled's reserve-clear blocks
                    // (SetTrust.cpp:645-665), which fire for a side only if that
                    // side's reserve bit was actually SET. Decrementing both
                    // sides was wrong in general and underflows an issuer that
                    // never paid a reserve: on #106110230 the high side sits at
                    // OwnerCount 0 and mainnet leaves it there.
                    for (id, reserve_bit) in [(low_id, LSF_LOW_RESERVE), (high_id, LSF_HIGH_RESERVE)] {
                        if flags & reserve_bit == 0 {
                            continue;
                        }
                        sponsor::line_side_gone(sandbox, &mut line, id == high_id, &id);
                    }
                } else {
                    // BOTH sides' reserve flags are recomputed on EVERY
                    // TrustSet that leaves the line standing
                    // (SetTrust.cpp:536-585): a side with interest and no
                    // reserve bit gains it (+1 OwnerCount); a reserved side
                    // with no interest loses it (−1). The interest terms
                    // above ARE rippled's bLow/HighReserveSet. This catches
                    // historical drift too — #106162505 4D758025 zeroes the
                    // holder's DRIPPY limit and mainnet charges the ISSUER
                    // rwprJf1 (+1, OwnerCount 66→67) because its side's
                    // NoRipple state disagrees with its DefaultRipple; we
                    // left the issuer's root untouched (2v3).
                    let mut lf = flags;
                    for (interest, id, bit) in [
                        (low_interest, low_id, LSF_LOW_RESERVE),
                        (high_interest, high_id, LSF_HIGH_RESERVE),
                    ] {
                        let reserved = flags & bit != 0;
                        if interest && !reserved {
                            lf |= bit;
                            let by = sponsor::payer(tx, &id);
                            sponsor::mark(&mut line, if id == high_id { "HighSponsor" } else { "LowSponsor" }, by);
                            sponsor::owner_count(sandbox, &id, by, 1);
                        } else if !interest && reserved {
                            lf &= !bit;
                            sponsor::line_side_gone(sandbox, &mut line, id == high_id, &id);
                        }
                    }
                    line["Flags"] = serde_json::Value::Number(lf.into());
                    sandbox.write(line_key, serde_json::to_vec(&line).expect("serializing valid JSON Value"));
                }
            }
        } else {
            // Create new trust line. Creation flags per rippled trustCreate
            // (RippleStateHelpers.cpp:258-283): the creator's side gets its
            // reserve bit, and its NoRipple bit comes ONLY from the tx —
            // `bNoRipple = tfSetNoRipple && !tfClearNoRipple` — there is NO
            // DefaultRipple defaulting on the creator's own side. The PEER's
            // side gets NoRipple when the PEER lacks lsfDefaultRipple: "The
            // other side's default is no rippling" (:277-281).
            //
            // #106455241 BD3CFFCF (Flags=0, plain bot TrustSet): our old
            // creator-side defaulting arm minted lsfLowNoRipple where
            // mainnet writes 0x10000 alone — invisible to every per-tx leg
            // (the mut compare is (key, kind) only; Flags are checked
            // nowhere but the replay's byte diff), and masked for months
            // because wallets send tfSetNoRipple explicitly.
            let creation_flags = {
                let sender_low = tx.account < issuer;
                let (my_nr, peer_nr): (u64, u64) = if sender_low {
                    (0x0010_0000, 0x0020_0000)
                } else {
                    (0x0020_0000, 0x0010_0000)
                };
                let reserve_bit: u64 = if sender_low { 0x0001_0000 } else { 0x0002_0000 };
                let txf = tx.fields.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0);
                let peer_default_ripple = sandbox
                    .read(&keylet::account_root_key(&issuer))
                    .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                    .map(|a| a["Flags"].as_u64().unwrap_or(0) & 0x0080_0000 != 0)
                    .unwrap_or(false);
                let mut f = reserve_bit;
                if txf & 0x0002_0000 != 0 && txf & 0x0004_0000 == 0 {
                    f |= my_nr; // tfSetNoRipple && !tfClearNoRipple
                }
                // trustCreate's other creator-side bits (RippleStateHelpers
                // .cpp:262-277): `bAuth` = tfSetfAuth, `bFreeze` =
                // tfSetFreeze && !tfClearFreeze, `bDeepFreeze` =
                // tfSetDeepFreeze (TrustSet.cpp:735-738; preclaim already
                // refused set-with-clear and deep-without-freeze). Finding
                // 167 (#106766868 63F07E36, #106774650): an issuer
                // authorising a holder that has no line yet CREATES it with
                // lsfLowAuth — mainnet 0x250000, we minted 0x210000.
                let (auth_bit, freeze_bit, deep_bit): (u64, u64, u64) = if sender_low {
                    (0x0004_0000, 0x0040_0000, 0x0200_0000)
                } else {
                    (0x0008_0000, 0x0080_0000, 0x0400_0000)
                };
                if txf & 0x0001_0000 != 0 {
                    f |= auth_bit; // tfSetfAuth
                }
                if txf & 0x0010_0000 != 0 && txf & 0x0020_0000 == 0 {
                    f |= freeze_bit; // tfSetFreeze && !tfClearFreeze
                }
                if txf & 0x0040_0000 != 0 {
                    f |= deep_bit; // tfSetDeepFreeze
                }
                if !peer_default_ripple {
                    f |= peer_nr;
                }
                f
            };
            let line_obj = serde_json::json!({
                "LedgerEntryType": "RippleState",
                // A line Balance's issuer is noAccount() — ACCOUNT_ONE
                // (rrrrrrrrrrrrrrrrrrrrBZbvji), not the zero account
                // (View.cpp trustCreate). #106455039 A72B9486 via the
                // full-ledger replay: one nibble, invisible to every
                // meta gate.
                "Balance": {
                    "currency": currency_str,
                    "issuer": "0000000000000000000000000000000000000001",
                    "value": "0"
                },
                "LowLimit": {
                    "currency": currency_str,
                    "issuer": hex::encode(if tx.account < issuer { tx.account } else { issuer }),
                    "value": if tx.account < issuer {
                        tx.fields["LimitAmount"]["value"].as_str().unwrap_or("0").to_string()
                    } else {
                        "0".to_string()
                    }
                },
                "HighLimit": {
                    "currency": currency_str,
                    "issuer": hex::encode(if tx.account < issuer { issuer } else { tx.account }),
                    "value": if tx.account >= issuer {
                        tx.fields["LimitAmount"]["value"].as_str().unwrap_or("0").to_string()
                    } else {
                        "0".to_string()
                    }
                },
                "Flags": creation_flags,
            });
            let mut line_obj = line_obj;
            // Finding 188 (creation): `trustCreate(…, uQualityIn, uQualityOut)`
            // stores the sender-side quality when non-zero (RippleStateHelpers.cpp:254-258).
            // Finding 422: only QualityOut had QUALITY_ONE folded to 0 before the call.
            {
                const QUALITY_ONE: u64 = 1_000_000_000;
                let sender_low = tx.account < issuer;
                let (qin_f, qout_f) = if sender_low {
                    ("LowQualityIn", "LowQualityOut")
                } else {
                    ("HighQualityIn", "HighQualityOut")
                };
                for (txf, lf, folds_one) in [("QualityIn", qin_f, false), ("QualityOut", qout_f, true)] {
                    if let Some(q) = tx.fields.get(txf).and_then(|v| v.as_u64()) {
                        if q != 0 && !(folds_one && q == QUALITY_ONE) {
                            line_obj[lf] = serde_json::json!(q);
                        }
                    }
                }
            }

            // A new RippleState is inserted into BOTH parties' owner
            // directories, and the line stores both hints (SoeRequired —
            // the byte census flagged our missing LowNode on 56557F05's
            // fresh line).
            let setter_node =
                crate::ledger::directory::owner_dir_insert(sandbox, &tx.account, &line_key);
            let issuer_node =
                crate::ledger::directory::owner_dir_insert(sandbox, &issuer, &line_key);
            let (lo_node, hi_node) = if tx.account < issuer {
                (setter_node, issuer_node)
            } else {
                (issuer_node, setter_node)
            };
            line_obj["LowNode"] = serde_json::Value::String(format!("{lo_node:x}"));
            line_obj["HighNode"] = serde_json::Value::String(format!("{hi_node:x}"));
            sandbox.write(line_key, serde_json::to_vec(&line_obj).expect("serializing valid JSON Value"));

            // rippled's trustCreate charges ONLY the creator
            // (adjustOwnerCount(sleAccount, +1)); the peer's count is
            // untouched however its side is flagged. Charging both was the
            // byte census's OwnerCount 14-vs-13 on rGm7 (56557F05) —
            // invisible to the key-level gates, which never compare counts.
            let by = sponsor::payer(tx, &tx.account);
            sponsor::owner_count(sandbox, &tx.account, None, 1);
            sponsor::pays_line(sandbox, &line_key, &tx.account, by);
        }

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

    fn make_state(accounts: &[([u8; 20], u64)]) -> LedgerState {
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
            state.state_map.insert(key, serde_json::to_vec(&acct).unwrap()).unwrap();
        }
        state
    }

    #[test]
    fn decode_issuer_accepts_hex_and_base58() {
        let id = [0x0Au8; 20];
        // internal-state convention: 20-byte hex
        assert_eq!(TrustSetTransactor::decode_issuer(&hex::encode(id)), Some(id));
        // mainnet JSON convention: base58 classic address
        let addr = xrpl_core::types::AccountId(id).to_address();
        assert_eq!(TrustSetTransactor::decode_issuer(&addr), Some(id));
        // junk decodes to nothing (not a panic, not a wrong id)
        assert_eq!(TrustSetTransactor::decode_issuer("not-an-address"), None);
    }

    #[test]
    fn create_trust_line() {
        let alice = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let state = make_state(&[(alice, 50_000_000), (issuer, 50_000_000)]);

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: alice,
            tx_type: "TrustSet".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "LimitAmount": {
                    "currency": "USD",
                    "issuer": hex::encode(issuer),
                    "value": "1000"
                }
            }),
            inner_batch: false,
        };

        assert_eq!(TrustSetTransactor.preflight(&tx), TxResult::Success);
        assert_eq!(TrustSetTransactor.preclaim(&tx, &sandbox), TxResult::Success);
        assert_eq!(TrustSetTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        // Trust line should exist
        let currency = TrustSetTransactor::currency_code("USD");
        let line_key = keylet::ripple_state_key(&alice, &issuer, &currency);
        assert!(sandbox.exists(&line_key));
    }

    /// tfSetfAuth authorises the counterparty to hold the sender's IOU —
    /// `uFlagsOut |= (bHigh ? lsfHighAuth : lsfLowAuth)` (TrustSet.cpp:553-556).
    /// There is deliberately no clear: authorisation is one-way in XRPL.
    ///
    /// We honoured the flag in preclaim's redundancy test but never APPLIED it,
    /// so a TrustSet whose only effect is the auth bit left the line untouched.
    /// #105814446 E4C89E28625D sets it on an existing CAPYS line — mainnet
    /// Modifies D65919CA, we emitted 3 nodes to its 4.
    #[test]
    fn set_auth_marks_the_senders_side_of_the_line() {
        let sender = [0x05u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");
        let sender_low = sender < issuer;
        let auth_bit: u64 = if sender_low { 0x0004_0000 } else { 0x0008_0000 };
        let (lo, hi) = if sender_low { (sender, issuer) } else { (issuer, sender) };

        let mut state = make_state(&[(sender, 100_000_000), (issuer, 100_000_000)]);
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState",
            // pre-existing reserve + NoRipple on the other side, no auth yet
            "Flags": 0x0011_0000u64,
            "Balance": {"currency": hex::encode_upper(cur),
                        "issuer": "0000000000000000000000000000000000000000", "value": "0"},
            "LowLimit":  {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000"},
        });
        let line_key = keylet::ripple_state_key(&sender, &issuer, &cur);
        state.state_map.insert(line_key, serde_json::to_vec(&line).unwrap()).unwrap();

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: sender, tx_type: "TrustSet".to_string(), fee: 12, sequence: 3,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "LimitAmount": {"currency": "USD", "issuer": hex::encode(issuer), "value": "1000"},
                "Flags": 0x0001_0000u64, // tfSetfAuth
            }),
            inner_batch: false,
        };
        assert_eq!(TrustSetTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        let after: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&line_key).expect("line survives")).unwrap();
        let f = after["Flags"].as_u64().unwrap();
        assert!(f & auth_bit != 0, "tfSetfAuth must set the sender's auth bit");
        assert_eq!(f & 0x0011_0000, 0x0011_0000, "existing flags are preserved");
    }

    /// The shape of mainnet #106110230 `4893BD092441`: the low side zeroes its
    /// limit on a line that carries `lsfHighAuth`, and mainnet DELETES it.
    ///
    /// low  = sender, no lsfDefaultRipple, OwnerCount 17, holds lsfLowReserve
    /// high = issuer, HAS lsfDefaultRipple, OwnerCount 0,  no reserve bit
    /// line = lsfLowReserve | lsfHighAuth | lsfLowNoRipple, balance 0
    fn line_106110230() -> (LedgerState, [u8; 20], [u8; 20], [u8; 20], Hash256) {
        let sender = [0x01u8; 20]; // low
        let issuer = [0x02u8; 20]; // high
        assert!(sender < issuer, "sender must be the low side");
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state(&[]);
        for (id, flags, owner_count) in [(sender, 0u64, 17u64), (issuer, 0x0080_0000u64, 0u64)] {
            let acct = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": hex::encode(id),
                "Balance": "100000000",
                "Sequence": 1,
                "Flags": flags,
                "OwnerCount": owner_count,
            });
            let key = keylet::account_root_key(&id);
            state.state_map.insert(key, serde_json::to_vec(&acct).unwrap()).unwrap();
        }

        let line = serde_json::json!({
            "LedgerEntryType": "RippleState",
            // lsfLowReserve | lsfHighAuth | lsfLowNoRipple — mainnet's 0x190000
            "Flags": 0x0019_0000u64,
            "Balance": {"currency": hex::encode_upper(cur),
                        "issuer": "0000000000000000000000000000000000000000", "value": "0"},
            "LowLimit":  {"currency": hex::encode_upper(cur), "issuer": hex::encode(sender), "value": "45000000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(issuer), "value": "0"},
            "LowNode": "7",
            "HighNode": "a",
        });
        let line_key = keylet::ripple_state_key(&sender, &issuer, &cur);
        state.state_map.insert(line_key, serde_json::to_vec(&line).unwrap()).unwrap();
        (state, sender, issuer, cur, line_key)
    }

    fn zero_the_limit(sender: [u8; 20], issuer: [u8; 20]) -> TxFields {
        TxFields {
            account: sender,
            tx_type: "TrustSet".to_string(),
            fee: 12,
            sequence: 3,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "LimitAmount": {"currency": "USD", "issuer": hex::encode(issuer), "value": "0"},
                "Flags": 0x0022_0000u64, // tfSetNoRipple | tfClearFreeze
            }),
            inner_batch: false,
        }
    }

    /// rippled's `bLowReserveSet`/`bHighReserveSet` (SetTrust.cpp:611-620) are
    /// quality, NoRipple-vs-DefaultRipple, freeze, limit and balance — there is
    /// NO auth term. We had one, so a single `lsfHighAuth` pinned a line open
    /// that mainnet deletes. Authorisation is not an interest in the line.
    #[test]
    fn an_authorised_line_with_no_other_interest_is_still_deleted() {
        let (state, sender, issuer, _cur, line_key) = line_106110230();
        let mut sandbox = Sandbox::new(&state);
        let tx = zero_the_limit(sender, issuer);
        assert_eq!(TrustSetTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
        assert!(
            !sandbox.exists(&line_key),
            "lsfHighAuth alone must not keep a zero-balance, zero-limit line alive"
        );
    }

    /// `trustDelete` (View.cpp) does NOT touch OwnerCount at all — it only
    /// unlinks both directories and erases. Every OwnerCount move comes from
    /// rippled's reserve set/clear blocks, which fire only for a side whose
    /// `lsfLowReserve`/`lsfHighReserve` bit was actually set. We decremented
    /// BOTH sides unconditionally, which underflows an issuer sitting at 0.
    #[test]
    fn deleting_a_line_only_decrements_the_side_that_held_the_reserve() {
        let (state, sender, issuer, _cur, line_key) = line_106110230();
        let mut sandbox = Sandbox::new(&state);
        let tx = zero_the_limit(sender, issuer);
        assert_eq!(TrustSetTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
        assert!(!sandbox.exists(&line_key), "precondition: the line is deleted");

        let owner_count = |id: &[u8; 20]| -> u64 {
            let d = sandbox.read(&keylet::account_root_key(id)).expect("account survives");
            serde_json::from_slice::<serde_json::Value>(&d).unwrap()["OwnerCount"]
                .as_u64()
                .unwrap()
        };
        assert_eq!(owner_count(&sender), 16, "the reserve holder pays back its reserve");
        assert_eq!(
            owner_count(&issuer),
            0,
            "the side with no reserve bit is untouched — mainnet leaves it at 0"
        );
    }

    /// Finding 199 — TrustSet::doApply: "Cannot set noRipple on a negative
    /// balance" → tecNO_PERMISSION, judged on the SENDER's side of the stored
    /// (low-perspective) balance. #106814855 4C02C566F2A3.
    #[test]
    fn setting_no_ripple_on_a_negative_balance_is_refused() {
        let (state, sender, issuer, _cur, line_key) = line_106110230();
        let base = state.state_map.lookup(&line_key).expect("fixture line").clone();
        let with_balance = |value: &str| -> Vec<u8> {
            let mut line: serde_json::Value = serde_json::from_slice(&base).unwrap();
            line["Balance"]["value"] = serde_json::Value::String(value.to_string());
            serde_json::to_vec(&line).unwrap()
        };
        let tx = TxFields {
            account: sender,
            tx_type: "TrustSet".to_string(),
            fee: 12,
            sequence: 3,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "LimitAmount": {"currency": "USD", "issuer": hex::encode(issuer), "value": "45000000"},
                "Flags": 0x0002_0000u64, // tfSetNoRipple
            }),
            inner_batch: false,
        };
        // The sender is the LOW side: a negative stored balance is its debt.
        let mut sandbox = Sandbox::new(&state);
        sandbox.write(line_key, with_balance("-5"));
        assert_eq!(TrustSetTransactor.preclaim(&tx, &sandbox), TxResult::NoPermission);

        // Zero and positive balances may set it.
        for v in ["0", "5"] {
            let mut sandbox = Sandbox::new(&state);
            sandbox.write(line_key, with_balance(v));
            assert_eq!(TrustSetTransactor.preclaim(&tx, &sandbox), TxResult::Success, "balance {v}");
            assert_eq!(TrustSetTransactor.do_apply(&tx, &mut sandbox), TxResult::Success, "balance {v}");
            let line: serde_json::Value =
                serde_json::from_slice(&sandbox.read(&line_key).expect("line stays")).unwrap();
            assert_ne!(line["Flags"].as_u64().unwrap() & 0x0010_0000, 0, "lsfLowNoRipple set at {v}");
        }
    }

    /// Finding 422 — TrustSet.cpp:337-341 folds QUALITY_ONE to 0 for QualityOut
    /// only, so a QualityIn of 1e9 is stored on the sender's side and a QualityOut
    /// of 1e9 clears it. #108119211 97AFE67D5E53: mainnet HighQualityIn 1000000000,
    /// ours absent.
    #[test]
    fn a_quality_in_of_one_is_stored_and_a_quality_out_of_one_is_cleared() {
        let sender = [0x05u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");
        let (lo, hi) = if sender < issuer { (sender, issuer) } else { (issuer, sender) };
        let (q_in_f, q_out_f) =
            if sender < issuer { ("LowQualityIn", "LowQualityOut") } else { ("HighQualityIn", "HighQualityOut") };

        let mut state = make_state(&[(sender, 100_000_000), (issuer, 100_000_000)]);
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur),
                        "issuer": "0000000000000000000000000000000000000000", "value": "0"},
            "LowLimit":  {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "20"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "20"},
            q_in_f: 900_000_000u64,
            q_out_f: 900_000_000u64,
        });
        let line_key = keylet::ripple_state_key(&sender, &issuer, &cur);
        state.state_map.insert(line_key, serde_json::to_vec(&line).unwrap()).unwrap();

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: sender, tx_type: "TrustSet".to_string(), fee: 12, sequence: 3,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "LimitAmount": {"currency": "USD", "issuer": hex::encode(issuer), "value": "20"},
                "QualityIn": 1_000_000_000u64,
                "QualityOut": 1_000_000_000u64,
            }),
            inner_batch: false,
        };
        assert_eq!(TrustSetTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
        let after: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&line_key).expect("line stays")).unwrap();
        assert_eq!(after[q_in_f].as_u64(), Some(1_000_000_000), "QualityIn of one is stored");
        assert!(after.get(q_out_f).is_none(), "QualityOut of one is cleared");
    }

    /// Finding 422 — the same rule on a new line: trustCreate stores a QualityIn of
    /// one, so a zero-limit TrustSet that sets it is not tecNO_LINE_REDUNDANT
    /// (TrustSet.cpp:678-686 tests the unfolded `uQualityIn`).
    #[test]
    fn a_new_line_with_a_quality_in_of_one_is_created_with_it() {
        let alice = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let state = make_state(&[(alice, 50_000_000), (issuer, 50_000_000)]);
        let tx = |q_field: &str| TxFields {
            account: alice, tx_type: "TrustSet".to_string(), fee: 12, sequence: 1,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "LimitAmount": {"currency": "USD", "issuer": hex::encode(issuer), "value": "0"},
                q_field: 1_000_000_000u64,
            }),
            inner_batch: false,
        };
        let sandbox = Sandbox::new(&state);
        assert_eq!(TrustSetTransactor.preclaim(&tx("QualityOut"), &sandbox), TxResult::NoLineRedundant);
        assert_eq!(TrustSetTransactor.preclaim(&tx("QualityIn"), &sandbox), TxResult::Success);

        let mut sandbox = Sandbox::new(&state);
        assert_eq!(TrustSetTransactor.do_apply(&tx("QualityIn"), &mut sandbox), TxResult::Success);
        let line_key = keylet::ripple_state_key(&alice, &issuer, &TrustSetTransactor::currency_code("USD"));
        let line: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&line_key).expect("line created")).unwrap();
        assert_eq!(line["LowQualityIn"].as_u64(), Some(1_000_000_000));
    }
}
