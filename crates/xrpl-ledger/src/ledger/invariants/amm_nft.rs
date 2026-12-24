//! Invariant checks ported from rippled 3.4.1 AMMInvariant.cpp and NFTInvariant.cpp
//! (src/libxrpl/tx/invariants/, headers in include/xrpl/tx/invariants/).
//!
//! The AMM check reuses the engine's own `Number` arithmetic (`tx::amm_swap`'s `n_*`, `amm_lp_tokens`, `n_sqrt`) and
//! runs it at the ledger's mantissa scale (`amendments::number_scale_guard`), as rippled's invariant runs inside the
//! transaction's `CurrentTransactionRulesGuard`.

use std::cmp::Ordering;

use serde_json::Value;

use super::util::*;
use super::{Change, Ctx, Invariant};
use crate::ledger::keylet;
use crate::tx::amm_swap::{self as sw, Rnd};
use crate::tx::offer::{self as ox, Me};

// ─── ValidAMM ────────────────────────────────────────────────────────────────────────────────────────────────────

/// lsfAMMNode (LedgerFormats.h:168): a trust line that holds one side of an AMM pool.
const LSF_AMM_NODE: u32 = 0x0100_0000;
/// lsfMPTAMM (LedgerFormats.h:196): an MPToken that holds one side of an AMM pool.
const LSF_MPT_AMM: u32 = 0x0000_0004;

/// An STAmount as the check compares it: its issue (currency and issuer, zero for XRP) and its signed value, the
/// magnitude normalised to sixteen digits ((0, 0) for zero, which is never negative).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Amt {
    cur: Option<[u8; 20]>,
    issuer: Option<[u8; 20]>,
    neg: bool,
    mag: Me,
}

fn norm(m: Me) -> Me {
    if m.0 == 0 {
        (0, 0)
    } else {
        sw::round16(m.0, m.1, false, Rnd::Near)
    }
}

/// An amount field (`LPTokenBalance`); an absent one reads as zero.
fn amt_of(v: Option<&Value>) -> Amt {
    let Some(v) = v else { return Amt { cur: None, issuer: None, neg: false, mag: (0, 0) } };
    let (neg, m) = ox::signed_value(v);
    let mag = norm(m);
    Amt { cur: ox::amount_currency20(v), issuer: ox::amount_issuer20(v), neg: neg && mag.0 != 0, mag }
}

/// The sign of a signed value: -1, 0 or 1.
fn signum(neg: bool, m: Me) -> i8 {
    if m.0 == 0 {
        0
    } else if neg {
        -1
    } else {
        1
    }
}

/// Signed comparison of two values (rippled's `STAmount` / `Number` ordering).
fn cmp_signed(an: bool, a: Me, bn: bool, b: Me) -> Ordering {
    let (sa, sb) = (signum(an, a), signum(bn, b));
    if sa != sb || sa == 0 {
        return sa.cmp(&sb);
    }
    let mag = sw::n_cmp(a, b);
    if sa < 0 {
        mag.reverse()
    } else {
        mag
    }
}

/// `STAmount operator==` (STAmount.cpp): comparable issues, same sign, same canonical mantissa and exponent.
fn amt_eq(a: &Amt, b: &Amt) -> bool {
    a.cur == b.cur && a.issuer == b.issuer && a.neg == b.neg && a.mag == b.mag
}

/// `std::optional<STAmount>` equality: both absent, or both present and equal.
fn opt_amt_eq(a: &Option<Amt>, b: &Option<Amt>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => amt_eq(a, b),
        _ => false,
    }
}

fn show(a: &Option<Amt>) -> String {
    match a {
        None => "0".to_string(),
        Some(a) => format!("{}{}", if a.neg { "-" } else { "" }, ox::me_to_value_string(a.mag)),
    }
}

/// One side of an AMM pool: rippled's `Asset` (an `Issue` or an `MPTIssue`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PoolAsset {
    Xrp,
    Iou { cur: [u8; 20], issuer: [u8; 20] },
    Mpt([u8; 24]),
}

/// The asset of an amount (`tx[sfAmount].asset()`: a drops string, `{currency, issuer, value}` or
/// `{mpt_issuance_id, value}`) or of an issue field (`tx[sfAsset]`: `{"currency": "XRP"}`, `{currency, issuer}` or
/// `{mpt_issuance_id}`). None when the field is absent or unreadable.
fn pool_asset(v: Option<&Value>) -> Option<PoolAsset> {
    let v = v?;
    if v.is_string() {
        return Some(PoolAsset::Xrp);
    }
    if let Some(id) = v.get("mpt_issuance_id").and_then(Value::as_str) {
        let b = hex::decode(id).ok()?;
        return <[u8; 24]>::try_from(b.as_slice()).ok().map(PoolAsset::Mpt);
    }
    let cur = v.get("currency")?.as_str()?;
    if cur == "XRP" && v.get("issuer").is_none() {
        return Some(PoolAsset::Xrp);
    }
    Some(PoolAsset::Iou { cur: ox::amount_currency20(v)?, issuer: ox::amount_issuer20(v)? })
}

/// rippled `accountHolds(view, ammAccount, asset, IgnoreFreeze, IgnoreAuth)` as `ammPoolHolds` calls it
/// (AMMHelpers.cpp:421-435, TokenHelpers.cpp:366-496), as a signed value:
/// - XRP: `xrpLiquid`, the full balance (an AMM account is a pseudo-account, which has no reserve), clamped at zero;
/// - an IOU: the pool's trust line balance in the AMM account's terms (negated when the AMM account is the line's high
///   side), zero without a line; freeze ignored;
/// - an MPT: the AMM account's MPToken `MPTAmount`, zero without one; freeze and auth ignored.
///
/// XRP counts in drops and an MPT in units, as `Number(STAmount)` reads them.
fn pool_holds(cx: &Ctx<'_>, amm: &[u8; 20], asset: &PoolAsset) -> (bool, Me) {
    match asset {
        PoolAsset::Xrp => {
            let bal = cx.view.read(&keylet::account_root_key(amm)).and_then(|r| drops(&r, "Balance")).unwrap_or(0);
            if bal <= 0 {
                (false, (0, 0))
            } else {
                (false, (bal as u128, 0))
            }
        }
        PoolAsset::Iou { cur, issuer } => {
            let Some(line) = cx.view.read(&keylet::ripple_state_key(amm, issuer, cur)) else { return (false, (0, 0)) };
            let (neg, m) = ox::signed_value(&line["Balance"]);
            if m.0 == 0 {
                return (false, (0, 0));
            }
            // getTrustLineBalance: `if (account > issuer) amount.negate();`
            (if amm > issuer { !neg } else { neg }, m)
        }
        PoolAsset::Mpt(id) => {
            let key = keylet::mptoken_key(&keylet::mpt_issuance_key(id), amm);
            let v = cx.view.read(&key).map(|t| crate::tx::mpt::dec_field(&t, "MPTAmount")).unwrap_or(0);
            (false, (v as u128, 0))
        }
    }
}

/// rippled `validBalances` (AMMInvariant.cpp:68-83).
fn valid_balances(a: (bool, Me), b: (bool, Me), lpt: &Amt, zero_allowed: bool) -> bool {
    let positive = signum(a.0, a.1) > 0 && signum(b.0, b.1) > 0 && signum(lpt.neg, lpt.mag) > 0;
    if zero_allowed {
        positive || (a.1 .0 == 0 && b.1 .0 == 0 && lpt.mag.0 == 0)
    } else {
        positive
    }
}

/// rippled `checkAMMPrecisionLoss(poolProductMean, newLPTokenBalance)` (AMMHelpers.cpp:437-450) is NOT tesSUCCESS:
/// the LP balance is positive, above the mean, and `withinRelativeDistance(mean, lpt, kAMMInvariantRelativeTolerance)`
/// (AMMHelpers.h:54, :160-166: `(max - min) / max < 1e-11`, Number arithmetic at nearest) fails. The same steps as
/// the engine's own `tx::amm::amm_precision_lost`, which is private to that module.
fn precision_lost(mean: Me, lpt: &Amt) -> bool {
    if signum(lpt.neg, lpt.mag) <= 0 || sw::n_cmp(mean, lpt.mag) != Ordering::Less {
        return false;
    }
    let relative = sw::n_div(sw::n_sub(lpt.mag, mean, Rnd::Near), lpt.mag, Rnd::Near);
    sw::n_cmp(relative, (1, -11)) != Ordering::Less
}

/// rippled 3.5.0 `checkLPTokenFloor(view, ammAccount, tx[sfAsset], tx[sfAsset2], lptAMMBalanceAfter_)`
/// (AMMHelpers.cpp:445-467), as ValidAMM's AMMBid arm calls it: the pool's two sides by `ammPoolHolds`
/// (IgnoreFreeze, IgnoreAuth: [`pool_holds`]), then the comparison AMMBid's own burn check (B-P10, `tx::amm`)
/// makes too, the one helper `amm_swap::lp_token_floor_breached`: `amount * amount2 > floorScaled * floorScaled`
/// with `floorScaled = Number{lpt} * 10000` is tecAMM_FAILED, on the post-transaction view. The squared floor is
/// never negative, so a pool product at or below zero always holds.
fn lp_token_floor_holds(cx: &Ctx<'_>, amm: &[u8; 20], lpt: &Amt) -> Found {
    let (Some(a1), Some(a2)) = (pool_asset(cx.tx.fields.get("Asset")), pool_asset(cx.tx.fields.get("Asset2"))) else {
        return Found::Throws(format!("{} without a readable Asset/Asset2", cx.tx.tx_type));
    };
    let _scale = crate::ledger::amendments::number_scale_guard(&crate::ledger::sandbox::Sandbox::new(cx.view.base()));
    let amount = pool_holds(cx, amm, &a1);
    let amount2 = pool_holds(cx, amm, &a2);
    if signum(amount.0, amount.1) * signum(amount2.0, amount2.1) <= 0 {
        return Found::Holds;
    }
    if sw::lp_token_floor_breached(amount.1, amount2.1, lpt.mag) {
        return Found::Fails(format!(
            "AMMBid failed, LPToken balance below the floor: pool {} x {} against LPTokenBalance {} on AMM {}",
            ox::me_to_value_string(norm(amount.1)),
            ox::me_to_value_string(norm(amount2.1)),
            show(&Some(lpt.clone())),
            hex::encode_upper(amm)
        ));
    }
    Found::Holds
}

/// What a sub-check found: it holds, it fails (rippled logs and fails only when `enforce`), or rippled would have
/// thrown (an exception inside an invariant fails the transaction whatever the amendments, InvariantRunner.cpp:82-88).
enum Found {
    Holds,
    Fails(String),
    Throws(String),
}

/// rippled `ValidAMM` (AMMInvariant.cpp:26-395, AMMInvariant.h:16-59): an AMM pool stays backed by its assets.
///
/// - AMMCreate: the AMM object exists, both pool sides and the LP balance are positive, and the LP balance is
///   exactly `ammLPTokens(pool)`.
/// - AMMDeposit / AMMWithdraw / AMMClawback: `sqrt(pool1 × pool2) >= LPTokenBalance` within a relative 1e-11, all
///   positive (all three may be zero after a withdrawal or clawback).
/// - AMMVote: neither the LP balance nor the pool moves. AMMBid: the pool doesn't move, the LP balance only falls and
///   stays positive; under fixCleanup3_5_0 (rippled 3.5.0) it also stays at or above sqrt(pool1 x pool2) / 10000,
///   which fails whatever fixAMMv1_3 is.
/// - AMMDelete: the AMM object is not left modified.
/// - Payment / OfferCreate / CheckCash: the AMM object itself is never changed.
///
/// Gates: all of the above fail only with fixAMMv1_3 (`enforce`; without it rippled only logs). fixCleanup3_3_0 adds
/// the deletion rules: only AMMWithdraw, AMMClawback and AMMDelete may delete an AMM; AMMDelete on tesSUCCESS must
/// delete it with a zero LP balance, and not delete it on tecINCOMPLETE. Checked only on tesSUCCESS or tecINCOMPLETE.
#[derive(Default)]
pub struct ValidAMM {
    amm_account: Option<[u8; 20]>,
    lpt_after: Option<Amt>,
    lpt_before: Option<Amt>,
    lpt_before_deletion: Option<Amt>,
    pool_changed: bool,
    amm_deleted: bool,
    /// The pool as it ends, when it is one of AlphaNet's with another curve (`CurveType`).
    curved: Option<Value>,
    /// AlphaNet's pools of ranges and of bins the transaction reached, with their ticks.
    touched: crate::tx::alphanet::pool_checks::Touched,
}

impl ValidAMM {
    fn curve(&self) -> u64 {
        self.curved.as_ref().and_then(|a| a["CurveType"].as_u64()).unwrap_or(0)
    }

    /// AlphaNet's pools of ranges (1) and bins (3) have no LP tokens; of ranges, no liquidity without a position.
    fn holds_as_curved(&self, amount: (bool, ox::Me), amount2: (bool, ox::Me), lpt: &Amt) -> bool {
        let Some(pool) = self.curved.as_ref() else { return false };
        let (a, b) = (signum(amount.0, amount.1), signum(amount2.0, amount2.1));
        let bare = lpt.mag.0 == 0 && a >= 0 && b >= 0;
        if self.curve() == 3 {
            return bare;
        }
        let positions = pool["PositionCount"].as_u64().unwrap_or(0);
        let active = pool["ActiveLiquidity"].as_str().and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0);
        let tick = pool["CurrentTick"].as_i64().unwrap_or(0);
        bare && (positions == 0 || a > 0 || b > 0) && (positions != 0 || active == 0) && tick.abs() <= 887_272
    }

    /// What the LP tokens of a pool with these sides stand for: AlphaNet's pools of two assets of one worth (2) count otherwise.
    fn mean(&self, a: ox::Me, b: ox::Me) -> ox::Me {
        match self.curved.as_ref().filter(|_| self.curve() == 2) {
            Some(pool) => crate::tx::alphanet::curves::stable_mean(pool, a, b),
            None => sw::n_sqrt(sw::n_mul(a, b, Rnd::Near)),
        }
    }

    /// rippled `generalInvariant` (AMMInvariant.cpp:249-288).
    fn general_invariant(&self, cx: &Ctx<'_>, zero_allowed: bool) -> Found {
        let (Some(amm), Some(lpt)) = (self.amm_account, self.lpt_after.as_ref()) else { return Found::Holds };
        let (Some(a1), Some(a2)) = (pool_asset(cx.tx.fields.get("Asset")), pool_asset(cx.tx.fields.get("Asset2")))
        else {
            return Found::Throws(format!("{} without a readable Asset/Asset2", cx.tx.tx_type));
        };
        let _scale = crate::ledger::amendments::number_scale_guard(&crate::ledger::sandbox::Sandbox::new(
            cx.view.base(),
        ));
        let amount = pool_holds(cx, &amm, &a1);
        let amount2 = pool_holds(cx, &amm, &a2);
        // root2(amount * amount2) at the ambient rounding (nearest); root2 of a negative throws.
        if signum(amount.0, amount.1) * signum(amount2.0, amount2.1) < 0 {
            return Found::Throws(format!(
                "AMM {} pool of {} has a negative side, root2 throws",
                cx.tx.tx_type,
                hex::encode_upper(amm)
            ));
        }
        if matches!(self.curve(), 1 | 3) {
            if self.holds_as_curved(amount, amount2, lpt) {
                return Found::Holds;
            }
            return Found::Fails(format!("AMM {} on pool {} of another curve", cx.tx.tx_type, hex::encode_upper(amm)));
        }
        let mean = self.mean(amount.1, amount2.1);
        let balances_ok = valid_balances(amount, amount2, lpt, zero_allowed);
        if !balances_ok || precision_lost(mean, lpt) {
            return Found::Fails(format!(
                "AMM {} on pool {}: pool {}{} and {}{}, sqrt(product) {} against LPTokenBalance {}",
                cx.tx.tx_type,
                hex::encode_upper(amm),
                if amount.0 { "-" } else { "" },
                ox::me_to_value_string(norm(amount.1)),
                if amount2.0 { "-" } else { "" },
                ox::me_to_value_string(norm(amount2.1)),
                ox::me_to_value_string(norm(mean)),
                show(&self.lpt_after),
            ));
        }
        Found::Holds
    }

    /// rippled `finalizeCreate` (AMMInvariant.cpp:131-173).
    fn finalize_create(&self, cx: &Ctx<'_>) -> Found {
        let (Some(amm), Some(lpt)) = (self.amm_account, self.lpt_after.as_ref()) else {
            return Found::Fails("AMMCreate failed, AMM object is not created".to_string());
        };
        let (Some(a1), Some(a2)) = (pool_asset(cx.tx.fields.get("Amount")), pool_asset(cx.tx.fields.get("Amount2")))
        else {
            return Found::Throws("AMMCreate without a readable Amount/Amount2".to_string());
        };
        let _scale = crate::ledger::amendments::number_scale_guard(&crate::ledger::sandbox::Sandbox::new(
            cx.view.base(),
        ));
        let amount = pool_holds(cx, &amm, &a1);
        let amount2 = pool_holds(cx, &amm, &a2);
        // `!validBalances(...) || ammLPTokens(amount, amount2, lptIssue) != lpt`: the second only when the first holds
        // (both sides positive). ammLPTokens runs Downward under fixAMMv1_3, the only case this verdict counts.
        let bad = match self.curve() {
            1 | 3 => !valid_balances(amount, amount2, lpt, true) || lpt.mag.0 != 0,
            2 => !valid_balances(amount, amount2, lpt, false) || norm(self.mean(amount.1, amount2.1)) != lpt.mag,
            _ => !valid_balances(amount, amount2, lpt, false) || norm(sw::amm_lp_tokens(amount.1, amount2.1)) != lpt.mag,
        };
        if bad {
            return Found::Fails(format!(
                "AMMCreate failed on pool {}: pool {} and {}, LPTokenBalance {}",
                hex::encode_upper(amm),
                ox::me_to_value_string(norm(amount.1)),
                ox::me_to_value_string(norm(amount2.1)),
                show(&self.lpt_after),
            ));
        }
        Found::Holds
    }

    /// rippled `finalizeDelete` (AMMInvariant.cpp:175-232).
    fn finalize_delete(&self, cx: &Ctx<'_>) -> Result<(), String> {
        if self.amm_account.is_some() && cx.view.enabled("fixAMMv1_3") {
            let msg = if cx.is_tes() { "AMM object remained on tesSUCCESS" } else { "AMM object changed on tecINCOMPLETE" };
            return Err(format!("AMMDelete failed, {msg}"));
        }
        if cx.view.enabled("fixCleanup3_3_0") {
            if cx.is_tes() {
                if !self.amm_deleted {
                    return Err("AMMDelete failed, AMM object remained on tesSUCCESS".to_string());
                }
                match &self.lpt_before_deletion {
                    None => return Err("AMMDelete failed, AMM object deleted without LP balance".to_string()),
                    Some(l) if l.mag.0 != 0 => {
                        return Err(format!(
                            "AMMDelete failed, AMM object deleted with non-zero LP balance: {}",
                            show(&self.lpt_before_deletion)
                        ))
                    }
                    Some(_) => {}
                }
            } else if self.amm_deleted {
                return Err("AMMDelete failed, AMM object deleted when result is not tesSUCCESS".to_string());
            }
        }
        Ok(())
    }
}

impl Invariant for ValidAMM {
    const NAME: &'static str = "ValidAMM";
    const ABOUT: &'static str = "AMM pools stay backed by assets for all their LP tokens";

    fn visit(&mut self, c: &Change<'_>) {
        self.touched.visit(c.key, c.before, c.after, c.is_delete);
        if c.is_delete {
            if let Some(b) = c.before {
                if entry_type(b) == Some("AMM") {
                    self.amm_deleted = true;
                    self.lpt_before_deletion = Some(amt_of(b.get("LPTokenBalance")));
                }
            }
            return;
        }
        if let Some(a) = c.after {
            match entry_type(a) {
                Some("AMM") => {
                    self.amm_account = a.get("Account").and_then(Value::as_str).and_then(ox::decode20);
                    self.lpt_after = Some(amt_of(a.get("LPTokenBalance")));
                    self.curved = Some(a.clone()).filter(|a| a.get("CurveType").is_some());
                }
                Some("RippleState") if flags(a) & LSF_AMM_NODE != 0 => self.pool_changed = true,
                Some("AccountRoot") if a.get("AMMID").is_some() => self.pool_changed = true,
                Some("MPToken") if flags(a) & LSF_MPT_AMM != 0 => self.pool_changed = true,
                _ => {}
            }
        }
        if let Some(b) = c.before {
            if entry_type(b) == Some("AMM") {
                self.lpt_before = Some(amt_of(b.get("LPTokenBalance")));
            }
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        // AMMDelete may return tecINCOMPLETE when it has too many trust lines to delete.
        if !cx.is_tes() && cx.result != "tecINCOMPLETE" {
            return Ok(());
        }
        self.finalize_type(cx)?;
        match self.touched.fault(&|k| cx.view.read(k)) {
            Some(why) if cx.view.enabled("fixAMMv1_3") => Err(why),
            _ => Ok(()),
        }
    }
}

impl ValidAMM {
    fn finalize_type(&self, cx: &Ctx<'_>) -> Result<(), String> {
        let tx_type = cx.tx.tx_type.as_str();
        // Only AMMWithdraw, AMMClawback and AMMDelete may delete an AMM (fixCleanup3_3_0).
        if self.amm_deleted
            && !matches!(tx_type, "AMMWithdraw" | "AMMClawback" | "AMMDelete")
            && cx.view.enabled("fixCleanup3_3_0")
        {
            return Err(format!("AMM failed, unexpected AMM deletion by {tx_type}"));
        }
        // `enforce` (fixAMMv1_3) turns a logged failure into a failed check; an exception fails regardless.
        let enforced = |found: Found| match found {
            Found::Holds => Ok(()),
            Found::Throws(why) => Err(format!("exception in the check: {why}")),
            Found::Fails(why) => {
                if cx.view.enabled("fixAMMv1_3") {
                    Err(why)
                } else {
                    Ok(())
                }
            }
        };
        match tx_type {
            "AMMCreate" => enforced(self.finalize_create(cx)),
            "AMMDeposit" => {
                if self.amm_account.is_none() {
                    enforced(Found::Fails("AMMDeposit failed, AMM object is deleted".to_string()))
                } else {
                    enforced(self.general_invariant(cx, false))
                }
            }
            "AMMClawback" | "AMMWithdraw" => {
                // The last withdrawal or clawback may redeem every LP token and delete the AMM.
                if self.amm_deleted && cx.view.enabled("fixCleanup3_3_0") {
                    return Ok(());
                }
                if self.amm_account.is_some() {
                    enforced(self.general_invariant(cx, true))
                } else {
                    Ok(())
                }
            }
            "AMMBid" => {
                if self.pool_changed {
                    return enforced(Found::Fails("AMMBid failed, pool changed".to_string()));
                }
                if let (Some(before), Some(after)) = (&self.lpt_before, &self.lpt_after) {
                    // LP tokens are burnt: fewer after, and still some.
                    if cmp_signed(after.neg, after.mag, before.neg, before.mag) == Ordering::Greater
                        || signum(after.neg, after.mag) <= 0
                    {
                        return enforced(Found::Fails(format!(
                            "AMMBid failed, LPTokenBalance {} -> {}",
                            show(&self.lpt_before),
                            show(&self.lpt_after)
                        )));
                    }
                }
                // fixCleanup3_5_0 (rippled 3.5.0 AMMInvariant.cpp:128-137): the burn can't leave the LP balance below
                // sqrt(pool1 x pool2) / 10000. Reached only when neither arm above fired (rippled's `else if`), and
                // it fails whatever `enforce` (fixAMMv1_3) is.
                if cx.view.enabled("fixCleanup3_5_0") && !cx.view.enabled("VaultContinuousAccrual") {
                    if let (Some(amm), Some(lpt)) = (self.amm_account, self.lpt_after.as_ref()) {
                        match lp_token_floor_holds(cx, &amm, lpt) {
                            Found::Holds => {}
                            Found::Fails(why) | Found::Throws(why) => return Err(why),
                        }
                    }
                }
                Ok(())
            }
            "AMMVote" => {
                if !opt_amt_eq(&self.lpt_after, &self.lpt_before) || self.pool_changed {
                    return enforced(Found::Fails(format!(
                        "AMMVote failed, LPTokenBalance {} -> {}, pool changed: {}",
                        show(&self.lpt_before),
                        show(&self.lpt_after),
                        self.pool_changed
                    )));
                }
                Ok(())
            }
            "AMMDelete" => self.finalize_delete(cx),
            "CheckCash" | "OfferCreate" | "Payment" => {
                // A swap moves the price of AlphaNet's pools of ranges and bins, which the entry keeps.
                let moves = matches!(self.curve(), 1 | 3) && self.lpt_after.as_ref().is_some_and(|l| l.mag.0 == 0);
                if let Some(amm) = self.amm_account.filter(|_| !moves) {
                    return enforced(Found::Fails(format!(
                        "AMM swap failed, AMM object of {} changed by {tx_type}",
                        hex::encode_upper(amm)
                    )));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

// ─── ValidNFTokenPage ────────────────────────────────────────────────────────────────────────────────────────────

/// A 256-bit field (`PreviousPageMin`, `NextPageMin`, `NFTokenID`): 64 hex characters.
fn h256(v: Option<&Value>) -> Option<[u8; 32]> {
    let b = hex::decode(v?.as_str()?).ok()?;
    <[u8; 32]>::try_from(b.as_slice()).ok()
}

/// rippled `nft::compareTokens(a, b)` (NFTokenHelpers.cpp:213-225): `a < b`, ordering by the low 96 bits first and
/// the whole 256-bit ID only when those tie.
fn token_less(a: &[u8; 32], b: &[u8; 32]) -> bool {
    match a[20..].cmp(&b[20..]) {
        Ordering::Equal => a < b,
        o => o == Ordering::Less,
    }
}

/// rippled `ValidNFTokenPage` (NFTInvariant.cpp:27-182, NFTInvariant.h:14-41): every NFToken page touched is linked to
/// pages of the same owner on the correct sides, holds 1 to 32 tokens (0 only at its deletion), keeps its tokens sorted
/// (`compareTokens`) and within its bounds (`PreviousPageMin` low bits ≤ token < the page's own low bits), and no
/// token has a present but empty URI. Under fixNFTokenPageLinks also: the owner's last page (low 96 bits all ones) is
/// not deleted while a page precedes it, and a page other than the last never loses its `NextPageMin`.
#[derive(Default)]
pub struct ValidNFTokenPage {
    bad_entry: bool,
    bad_link: bool,
    bad_sort: bool,
    bad_uri: bool,
    invalid_size: bool,
    deleted_final_page: bool,
    deleted_link: bool,
    /// The first page found wrong, for the message.
    where_: Option<String>,
}

impl ValidNFTokenPage {
    /// The `check` lambda (NFTInvariant.cpp:37-94) over one version of the page at `key`.
    fn check(&mut self, key: &[u8; 32], sle: &Value, is_delete: bool) {
        let (account, hi_limit) = (&key[..20], &key[20..]);
        let before = (self.bad_entry, self.bad_link, self.bad_sort, self.bad_uri, self.invalid_size);
        let prev = h256(sle.get("PreviousPageMin"));
        if let Some(p) = prev {
            if account != &p[..20] || hi_limit <= &p[20..] {
                self.bad_link = true;
            }
        }
        if let Some(n) = h256(sle.get("NextPageMin")) {
            if account != &n[..20] || hi_limit >= &n[20..] {
                self.bad_link = true;
            }
        }
        let empty = Vec::new();
        let tokens = sle.get("NFTokens").and_then(Value::as_array).unwrap_or(&empty);
        if (!is_delete && tokens.is_empty()) || tokens.len() > crate::ledger::nftpage::PAGE_MAX {
            self.invalid_size = true;
        }
        // The lower bound: the previous page's low bits, or zero.
        let mut lo_limit = [0u8; 32];
        if let Some(p) = prev {
            lo_limit[20..].copy_from_slice(&p[20..]);
        }
        let mut lo_cmp = lo_limit;
        for t in tokens {
            let nft = t.get("NFToken").unwrap_or(t);
            let id = h256(nft.get("NFTokenID")).unwrap_or([0u8; 32]);
            if !token_less(&lo_cmp, &id) {
                self.bad_sort = true;
            }
            lo_cmp = id;
            if &id[20..] < &lo_limit[20..] || &id[20..] >= hi_limit {
                self.bad_entry = true;
            }
            if nft.get("URI").and_then(Value::as_str) == Some("") {
                self.bad_uri = true;
            }
        }
        if self.where_.is_none()
            && before != (self.bad_entry, self.bad_link, self.bad_sort, self.bad_uri, self.invalid_size)
        {
            self.where_ = Some(hex::encode_upper(key));
        }
    }
}

impl Invariant for ValidNFTokenPage {
    const NAME: &'static str = "ValidNFTokenPage";
    const ABOUT: &'static str = "NFT pages stay linked, sorted, 1-32 tokens, no empty URI";

    fn visit(&mut self, c: &Change<'_>) {
        if c.before.is_some_and(|b| entry_type(b) != Some("NFTokenPage"))
            || c.after.is_some_and(|a| entry_type(a) != Some("NFTokenPage"))
        {
            return;
        }
        let key = &c.key.0;
        let last_page = key[20..].iter().all(|b| *b == 0xFF);
        if let Some(b) = c.before {
            self.check(key, b, c.is_delete);
            // While the owner holds NFTokens, its last page is never deleted.
            if c.is_delete && last_page && b.get("PreviousPageMin").is_some() {
                self.deleted_final_page = true;
                if self.where_.is_none() {
                    self.where_ = Some(hex::encode_upper(key));
                }
            }
        }
        if let Some(a) = c.after {
            self.check(key, a, c.is_delete);
        }
        if !c.is_delete {
            if let (Some(b), Some(a)) = (c.before, c.after) {
                if !last_page && b.get("NextPageMin").is_some() && a.get("NextPageMin").is_none() {
                    self.deleted_link = true;
                    if self.where_.is_none() {
                        self.where_ = Some(hex::encode_upper(key));
                    }
                }
            }
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let at = self.where_.clone().unwrap_or_default();
        let fail = |what: &str| Err(format!("{what} (page {at})"));
        if self.bad_link {
            return fail("NFT page is improperly linked");
        }
        if self.bad_entry {
            return fail("NFT found in incorrect page");
        }
        if self.bad_sort {
            return fail("NFTs on page are not sorted");
        }
        if self.bad_uri {
            return fail("NFT contains empty URI");
        }
        if self.invalid_size {
            return fail("NFT page has invalid size");
        }
        if (self.deleted_final_page || self.deleted_link) && cx.view.enabled("fixNFTokenPageLinks") {
            if self.deleted_final_page {
                return fail("Last NFT page deleted with non-empty directory");
            }
            return fail("Lost NextMinPage link");
        }
        Ok(())
    }
}

// ─── NFTokenCountTracking ────────────────────────────────────────────────────────────────────────────────────────

/// rippled `NFTokenCountTracking` (NFTInvariant.cpp:184-280, NFTInvariant.h:43-69): the totals of `MintedNFTokens`
/// and `BurnedNFTokens` over every account root touched change only by a transaction with the ChangeNftCounts
/// privilege (NFTokenMint and NFTokenBurn, transactions.macro). A successful mint raises the minted total and leaves
/// the burned one; a failed mint changes neither, and the same for a burn. The totals are 32-bit and wrap, as
/// rippled's `std::uint32_t` sums do. No amendment gate.
#[derive(Default)]
pub struct NFTokenCountTracking {
    before_minted: u32,
    before_burned: u32,
    after_minted: u32,
    after_burned: u32,
}

fn u32_field(v: &Value, f: &str) -> u32 {
    v.get(f).and_then(Value::as_u64).unwrap_or(0) as u32
}

impl Invariant for NFTokenCountTracking {
    const NAME: &'static str = "NFTokenCountTracking";
    const ABOUT: &'static str = "NFT minted/burned counts change only by mint or burn";

    fn visit(&mut self, c: &Change<'_>) {
        if let Some(b) = c.before.filter(|b| entry_type(b) == Some("AccountRoot")) {
            self.before_minted = self.before_minted.wrapping_add(u32_field(b, "MintedNFTokens"));
            self.before_burned = self.before_burned.wrapping_add(u32_field(b, "BurnedNFTokens"));
        }
        if let Some(a) = c.after.filter(|a| entry_type(a) == Some("AccountRoot")) {
            self.after_minted = self.after_minted.wrapping_add(u32_field(a, "MintedNFTokens"));
            self.after_burned = self.after_burned.wrapping_add(u32_field(a, "BurnedNFTokens"));
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let tx_type = cx.tx.tx_type.as_str();
        let counts = format!(
            "minted {} -> {}, burned {} -> {}",
            self.before_minted, self.after_minted, self.before_burned, self.after_burned
        );
        if !matches!(tx_type, "NFTokenMint" | "NFTokenBurn") {
            if self.before_minted != self.after_minted {
                return Err(format!("the number of minted tokens changed without a mint transaction ({tx_type}: {counts})"));
            }
            if self.before_burned != self.after_burned {
                return Err(format!("the number of burned tokens changed without a burn transaction ({tx_type}: {counts})"));
            }
            return Ok(());
        }
        if tx_type == "NFTokenMint" {
            if cx.is_tes() && self.before_minted >= self.after_minted {
                return Err(format!("successful minting didn't increase the number of minted tokens ({counts})"));
            }
            if !cx.is_tes() && self.before_minted != self.after_minted {
                return Err(format!("failed minting changed the number of minted tokens ({counts})"));
            }
            if self.before_burned != self.after_burned {
                return Err(format!("minting changed the number of burned tokens ({counts})"));
            }
        }
        if tx_type == "NFTokenBurn" {
            if cx.is_tes() && self.before_burned >= self.after_burned {
                return Err(format!("successful burning didn't increase the number of burned tokens ({counts})"));
            }
            if !cx.is_tes() && self.before_burned != self.after_burned {
                return Err(format!("failed burning changed the number of burned tokens ({counts})"));
            }
            if self.before_minted != self.after_minted {
                return Err(format!("burning changed the number of minted tokens ({counts})"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{run, state_with, tx, Touch};
    use super::*;
    use serde_json::json;
    use xrpl_core::types::Hash256;

    // ── AMM ──

    const AMM: [u8; 20] = [0x11; 20];
    const GW: [u8; 20] = [0x22; 20];
    const LP: [u8; 20] = [0x33; 20];
    const LPT_CUR: &str = "03930D02208264E2E40EC1B0C09E4DB96EE197B1";

    fn h(a: &[u8; 20]) -> String {
        hex::encode(a)
    }
    fn usd20() -> [u8; 20] {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(b"USD");
        c
    }
    fn amm_key() -> Hash256 {
        Hash256([0xA0; 32])
    }
    fn root_key() -> Hash256 {
        keylet::account_root_key(&AMM)
    }
    fn line_key() -> Hash256 {
        keylet::ripple_state_key(&AMM, &GW, &usd20())
    }
    fn amm_obj(lpt: &str) -> Value {
        json!({
            "LedgerEntryType": "AMM", "Flags": 0, "Account": h(&AMM),
            "Asset": {"currency": "XRP"}, "Asset2": {"currency": "USD", "issuer": h(&GW)},
            "LPTokenBalance": {"currency": LPT_CUR, "issuer": h(&AMM), "value": lpt},
            "TradingFee": 500, "OwnerNode": "0",
        })
    }
    fn with_votes(mut v: Value, n: u64) -> Value {
        v["VoteSlots"] = json!([{"VoteEntry": {"Account": h(&LP), "TradingFee": n, "VoteWeight": 100000}}]);
        v
    }
    fn root(drops: &str) -> Value {
        json!({
            "LedgerEntryType": "AccountRoot", "Flags": 0x0190_0000u32, "Account": h(&AMM), "Balance": drops,
            "AMMID": "A0".repeat(32), "OwnerCount": 1, "Sequence": 0,
        })
    }
    /// The pool's USD line; the AMM account (0x11…) is the low side, so a positive Balance is what the pool holds.
    fn line(v: &str) -> Value {
        json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0101_0000u32,
            "Balance": {"currency": "USD", "issuer": "0000000000000000000000000000000000000001", "value": v},
            "LowLimit": {"currency": "USD", "issuer": h(&AMM), "value": "0"},
            "HighLimit": {"currency": "USD", "issuer": h(&GW), "value": "0"},
        })
    }
    fn amm_tx(ty: &str) -> crate::ledger::transactor::TxFields {
        tx(json!({
            "TransactionType": ty, "Account": h(&LP), "Fee": "10", "Sequence": 5,
            "Asset": {"currency": "XRP"}, "Asset2": {"currency": "USD", "issuer": h(&GW)},
        }))
    }
    fn create_tx(xrp: &str, usd: &str) -> crate::ledger::transactor::TxFields {
        tx(json!({
            "TransactionType": "AMMCreate", "Account": h(&LP), "Fee": "2000000", "Sequence": 5,
            "Amount": xrp, "Amount2": {"currency": "USD", "issuer": h(&GW), "value": usd}, "TradingFee": 500,
        }))
    }
    fn modified(k: Hash256, b: Value, a: Value) -> Touch {
        (k, Some(b), Some(a), false)
    }
    fn created(k: Hash256, a: Value) -> Touch {
        (k, None, Some(a), false)
    }
    fn deleted(k: Hash256, b: Value) -> Touch {
        (k, Some(b.clone()), Some(b), true)
    }
    /// A deposit of both sides: the pool goes from (x0, u0, lpt0) to (x1, u1, lpt1).
    fn deposit(x0: &str, u0: &str, lpt0: &str, x1: &str, u1: &str, lpt1: &str) -> Vec<Touch> {
        vec![
            modified(amm_key(), amm_obj(lpt0), amm_obj(lpt1)),
            modified(root_key(), root(x0), root(x1)),
            modified(line_key(), line(u0), line(u1)),
        ]
    }
    const V13: &[&str] = &["fixAMMv1_3"];

    #[test]
    fn amm_create_with_mainnets_mint_passes() {
        // #105666951: 10 XRP and 100 XRC minted sqrt(1e9) = 31622.77660168379 LP tokens (XRP counted in drops).
        let touches = vec![
            created(amm_key(), amm_obj("31622.77660168379")),
            created(root_key(), root("10000000")),
            created(line_key(), line("100")),
        ];
        let t = create_tx("10000000", "100");
        assert_eq!(run::<ValidAMM>(&state_with(V13), &touches, &t, "tesSUCCESS", 2_000_000), Ok(()));
        assert_eq!(run::<ValidAMM>(&state_with(&["fixAMMv1_3", "SingleAssetVault"]), &touches, &t, "tesSUCCESS", 2_000_000), Ok(()));
    }

    #[test]
    fn amm_create_with_the_wrong_lp_balance_fails_only_under_fix_amm_v1_3() {
        for lpt in ["31622.7766016838", "31622.77660168378", "-1", "200000000"] {
            let touches = vec![
                created(amm_key(), amm_obj(lpt)),
                created(root_key(), root("10000000")),
                created(line_key(), line("100")),
            ];
            let t = create_tx("10000000", "100");
            assert!(run::<ValidAMM>(&state_with(V13), &touches, &t, "tesSUCCESS", 10).is_err(), "{lpt}");
            assert_eq!(run::<ValidAMM>(&state_with(&[]), &touches, &t, "tesSUCCESS", 10), Ok(()), "{lpt}");
        }
    }

    #[test]
    fn amm_create_without_the_amm_object_or_a_pool_side_fails() {
        let t = create_tx("10000000", "100");
        let no_amm = vec![created(root_key(), root("10000000")), created(line_key(), line("100"))];
        assert!(run::<ValidAMM>(&state_with(V13), &no_amm, &t, "tesSUCCESS", 10).unwrap_err().contains("not created"));
        assert_eq!(run::<ValidAMM>(&state_with(&[]), &no_amm, &t, "tesSUCCESS", 10), Ok(()));
        let no_line = vec![created(amm_key(), amm_obj("31622.77660168379")), created(root_key(), root("10000000"))];
        assert!(run::<ValidAMM>(&state_with(V13), &no_line, &t, "tesSUCCESS", 10).is_err());
    }

    #[test]
    fn amm_deposit_tolerates_one_part_in_1e11_and_no_more() {
        // 1,000,000 XRP and 1,000,000 USD: sqrt(1e12 drops * 1e6) = 1e9 exactly.
        let st = state_with(V13);
        let t = amm_tx("AMMDeposit");
        let x0 = ("900000000000", "900000", "900000000");
        let case = |lpt1: &str, s: &crate::ledger::state::LedgerState| {
            run::<ValidAMM>(s, &deposit(x0.0, x0.1, x0.2, "1000000000000", "1000000", lpt1), &t, "tesSUCCESS", 10)
        };
        assert_eq!(case("1000000000", &st), Ok(()));
        assert_eq!(case("999999999.9", &st), Ok(()), "fewer LP tokens than the pool backs");
        assert_eq!(case("1000000000.001", &st), Ok(()), "1e-12 over: within the tolerance");
        assert_eq!(case("1000000000.009", &st), Ok(()), "9e-12 over: within the tolerance");
        assert!(case("1000000000.011", &st).is_err(), "1.1e-11 over: beyond it");
        assert!(case("1000000001", &st).is_err());
        assert!(case("0", &st).is_err(), "a deposit may not leave the LP balance at zero");
        // Large330 (SingleAssetVault on): the same verdicts.
        let large = state_with(&["fixAMMv1_3", "SingleAssetVault"]);
        assert_eq!(case("1000000000.009", &large), Ok(()));
        assert!(case("1000000000.011", &large).is_err());
        // Without fixAMMv1_3 rippled only logs.
        assert_eq!(case("1000000001", &state_with(&[])), Ok(()));
    }

    #[test]
    fn amm_deposit_on_a_mainnet_sized_pool_at_the_minted_balance_passes() {
        // 4,872,163.215431 XRP against 11,234,567.89012345 USD, LP balance = ammLPTokens of the pool (Downward).
        for amendments in [&["fixAMMv1_3"][..], &["fixAMMv1_3", "SingleAssetVault"][..]] {
            let st = state_with(amendments);
            let _g = crate::ledger::amendments::number_scale_guard(&crate::ledger::sandbox::Sandbox::new(&st));
            let lpt = sw::amm_lp_tokens((4_872_163_215_431, 0), (1_123_456_789_012_345, -8));
            let at = |f: Me| ox::me_to_value_string(sw::n_mul(lpt, f, Rnd::Near));
            let t = amm_tx("AMMDeposit");
            let case = |l: &str| {
                run::<ValidAMM>(&st, &deposit("4000000000000", "10000000", "5000000", "4872163215431", "11234567.89012345", l), &t, "tesSUCCESS", 10)
            };
            assert_eq!(case(&ox::me_to_value_string(lpt)), Ok(()));
            assert_eq!(case(&at((1_000_000_000_005_000, -15))), Ok(()), "5e-12 over");
            assert!(case(&at((1_000_000_000_020_000, -15))).is_err(), "2e-11 over");
        }
    }

    #[test]
    fn amm_deposit_that_deletes_the_amm_fails() {
        let t = amm_tx("AMMDeposit");
        let touches = vec![modified(root_key(), root("1"), root("2"))];
        assert!(run::<ValidAMM>(&state_with(V13), &touches, &t, "tesSUCCESS", 10).unwrap_err().contains("deleted"));
        assert_eq!(run::<ValidAMM>(&state_with(&[]), &touches, &t, "tesSUCCESS", 10), Ok(()));
    }

    #[test]
    fn amm_withdraw_may_empty_the_pool_but_not_leave_it_half_empty() {
        let st = state_with(V13);
        for ty in ["AMMWithdraw", "AMMClawback"] {
            let t = amm_tx(ty);
            let empty = deposit("1000000000000", "1000000", "1000000000", "0", "0", "0");
            assert_eq!(run::<ValidAMM>(&st, &empty, &t, "tesSUCCESS", 10), Ok(()), "{ty}");
            let half = deposit("1000000000000", "1000000", "1000000000", "0", "1000000", "0");
            assert!(run::<ValidAMM>(&st, &half, &t, "tesSUCCESS", 10).is_err(), "{ty}");
            let over = deposit("1000000000000", "1000000", "1000000000", "100000000000", "100000", "100000001");
            assert!(run::<ValidAMM>(&st, &over, &t, "tesSUCCESS", 10).is_err(), "{ty}");
            let fine = deposit("1000000000000", "1000000", "1000000000", "100000000000", "100000", "100000000");
            assert_eq!(run::<ValidAMM>(&st, &fine, &t, "tesSUCCESS", 10), Ok(()), "{ty}");
            // The same empty-pool state is a failure on a deposit.
            assert!(run::<ValidAMM>(&st, &empty, &amm_tx("AMMDeposit"), "tesSUCCESS", 10).is_err());
        }
    }

    #[test]
    fn amm_withdraw_without_the_amm_object_touched_passes() {
        // rippled's testAMM deletes the AMM account alone: ValidAMM has no AMM object to check.
        let touches = vec![deleted(root_key(), root("100000000"))];
        assert_eq!(run::<ValidAMM>(&state_with(V13), &touches, &amm_tx("AMMWithdraw"), "tesSUCCESS", 10), Ok(()));
    }

    #[test]
    fn a_negative_pool_side_throws_whatever_the_amendments() {
        // A pool line whose balance runs the AMM account's way: root2 of a negative product throws in rippled.
        let touches = deposit("1000000000000", "1000000", "1000000000", "1000000000000", "-5", "1000000000");
        for st in [state_with(V13), state_with(&[])] {
            let r = run::<ValidAMM>(&st, &touches, &amm_tx("AMMDeposit"), "tesSUCCESS", 10);
            assert!(r.unwrap_err().contains("exception"));
        }
    }

    #[test]
    fn amm_vote_leaves_the_pool_and_lp_balance_alone() {
        let st = state_with(V13);
        let t = amm_tx("AMMVote");
        let vote = vec![modified(amm_key(), amm_obj("1000000000"), with_votes(amm_obj("1000000000"), 600))];
        assert_eq!(run::<ValidAMM>(&st, &vote, &t, "tesSUCCESS", 10), Ok(()));
        // "1000000000" and "1e9" are the same STAmount.
        let same = vec![modified(amm_key(), amm_obj("1000000000"), with_votes(amm_obj("1e9"), 600))];
        assert_eq!(run::<ValidAMM>(&st, &same, &t, "tesSUCCESS", 10), Ok(()));
        for lpt in ["-1", "200000000", "1000000000.000001"] {
            let bad = vec![modified(amm_key(), amm_obj("1000000000"), amm_obj(lpt))];
            assert!(run::<ValidAMM>(&st, &bad, &t, "tesSUCCESS", 10).is_err(), "{lpt}");
            assert_eq!(run::<ValidAMM>(&state_with(&[]), &bad, &t, "tesSUCCESS", 10), Ok(()));
        }
        let mut pool = vote.clone();
        pool.push(modified(root_key(), root("1000000000000"), root("1000000")));
        assert!(run::<ValidAMM>(&st, &pool, &t, "tesSUCCESS", 10).unwrap_err().contains("pool changed: true"));
    }

    #[test]
    fn amm_bid_burns_lp_tokens_and_leaves_the_pool() {
        let st = state_with(V13);
        let t = amm_tx("AMMBid");
        let bid = |after: &str| vec![modified(amm_key(), amm_obj("100000"), amm_obj(after))];
        assert_eq!(run::<ValidAMM>(&st, &bid("99987.65432109876"), &t, "tesSUCCESS", 10), Ok(()));
        assert_eq!(run::<ValidAMM>(&st, &bid("100000"), &t, "tesSUCCESS", 10), Ok(()), "a bid of nothing burns nothing");
        assert!(run::<ValidAMM>(&st, &bid("200000000"), &t, "tesSUCCESS", 10).is_err());
        assert!(run::<ValidAMM>(&st, &bid("-1"), &t, "tesSUCCESS", 10).is_err());
        assert!(run::<ValidAMM>(&st, &bid("0"), &t, "tesSUCCESS", 10).is_err());
        assert_eq!(run::<ValidAMM>(&state_with(&[]), &bid("200000000"), &t, "tesSUCCESS", 10), Ok(()));
        // An MPT pool side changed by a bid.
        let mut mpt = bid("99999");
        let mpt_key = Hash256([0xB0; 32]);
        let tok = |n: &str| json!({"LedgerEntryType": "MPToken", "Flags": 4, "Account": h(&AMM), "MPTAmount": n});
        mpt.push(modified(mpt_key, tok("100"), tok("1")));
        assert!(run::<ValidAMM>(&st, &mpt, &t, "tesSUCCESS", 10).unwrap_err().contains("pool changed"));
    }

    /// rippled 3.5.0 InvariantsAMM_test.cpp:234-287 (testAMMBidLPTokenFloor): an XRP(100)/USD(100) pool backs
    /// sqrt(1e8 drops x 100) = 100,000 LP tokens, so the floor is 10. A bid leaving 10 passes; 9 fails with
    /// fixCleanup3_5_0 and passes without. The pool stays in the ledger (a bid doesn't move it).
    fn bid_floor_state(amendments: &[&str], xrp: &str, usd: &str) -> crate::ledger::state::LedgerState {
        let mut st = state_with(amendments);
        super::super::testkit::put(&mut st, root_key(), &root(xrp));
        super::super::testkit::put(&mut st, line_key(), &line(usd));
        st
    }

    #[test]
    fn amm_bid_lp_token_floor_under_fix_cleanup_3_5_0() {
        let t = amm_tx("AMMBid");
        let bid = |after: &str| vec![modified(amm_key(), amm_obj("100000"), amm_obj(after))];
        for (amendments, enforce_floor) in [
            (&["fixAMMv1_3", "fixCleanup3_5_0"][..], true),
            (&["fixCleanup3_5_0"][..], true),
            (&["fixAMMv1_3"][..], false),
            (&[][..], false),
        ] {
            let st = bid_floor_state(amendments, "100000000", "100");
            assert_eq!(run::<ValidAMM>(&st, &bid("10"), &t, "tesSUCCESS", 10), Ok(()), "at the floor {amendments:?}");
            let below = run::<ValidAMM>(&st, &bid("9"), &t, "tesSUCCESS", 10);
            if enforce_floor {
                assert!(below.unwrap_err().contains("below the floor"), "{amendments:?}");
            } else {
                assert_eq!(below, Ok(()), "{amendments:?}");
            }
            // Just under the floor: 9.999999999999999 x 1e4 squared is below 1e10.
            let just = run::<ValidAMM>(&st, &bid("9.999999999999999"), &t, "tesSUCCESS", 10);
            assert_eq!(just.is_err(), enforce_floor, "{amendments:?}: {just:?}");
            // The check runs only on tesSUCCESS / tecINCOMPLETE (rippled's second pass after tecINVARIANT_FAILED
            // passes, so the result stays tecINVARIANT_FAILED).
            assert_eq!(run::<ValidAMM>(&st, &bid("9"), &t, "tecINVARIANT_FAILED", 10), Ok(()));
        }
    }

    /// The floor arm is rippled's last `else if`: a bid already failed by an earlier arm under fixAMMv1_3 reports
    /// that arm, and without fixAMMv1_3 a bid that grew the LP balance (logged only) is not floor-checked at all.
    #[test]
    fn amm_bid_floor_is_the_last_arm() {
        let t = amm_tx("AMMBid");
        let st = bid_floor_state(&["fixAMMv1_3", "fixCleanup3_5_0"], "100000000", "100");
        let e = run::<ValidAMM>(&st, &[modified(amm_key(), amm_obj("5"), amm_obj("9"))], &t, "tesSUCCESS", 10).unwrap_err();
        assert!(e.contains("LPTokenBalance") && !e.contains("floor"), "{e}");
        let st = bid_floor_state(&["fixCleanup3_5_0"], "100000000", "100");
        assert_eq!(run::<ValidAMM>(&st, &[modified(amm_key(), amm_obj("5"), amm_obj("9"))], &t, "tesSUCCESS", 10), Ok(()));
        // Without fixAMMv1_3 a changed pool is only logged, and the floor is not reached.
        let mut changed = vec![modified(amm_key(), amm_obj("100000"), amm_obj("9"))];
        changed.push(modified(line_key(), line("100"), line("100")));
        assert_eq!(run::<ValidAMM>(&st, &changed, &t, "tesSUCCESS", 10), Ok(()));
        // An empty pool side: the product is zero, never above the squared floor.
        let st = bid_floor_state(&["fixCleanup3_5_0"], "100000000", "0");
        assert_eq!(run::<ValidAMM>(&st, &[modified(amm_key(), amm_obj("100000"), amm_obj("1"))], &t, "tesSUCCESS", 10), Ok(()));
    }

    #[test]
    fn a_swap_never_changes_the_amm_object() {
        let st = state_with(V13);
        let pool_only = vec![
            modified(root_key(), root("1000000000000"), root("1000100000000")),
            modified(line_key(), line("1000000"), line("999900.0099990001")),
        ];
        let amm_too = vec![modified(amm_key(), amm_obj("1000000000"), amm_obj("10"))];
        for ty in ["Payment", "OfferCreate", "CheckCash"] {
            let t = tx(json!({"TransactionType": ty, "Account": h(&LP), "Fee": "12", "Sequence": 9}));
            assert_eq!(run::<ValidAMM>(&st, &pool_only, &t, "tesSUCCESS", 12), Ok(()), "{ty}");
            assert!(run::<ValidAMM>(&st, &amm_too, &t, "tesSUCCESS", 12).is_err(), "{ty}");
            assert_eq!(run::<ValidAMM>(&state_with(&[]), &amm_too, &t, "tesSUCCESS", 12), Ok(()), "{ty}");
            assert_eq!(run::<ValidAMM>(&st, &amm_too, &t, "tecPATH_DRY", 12), Ok(()), "{ty}: a tec is not checked");
        }
        // AMMDelete leaving the AMM object modified.
        let t = amm_tx("AMMDelete");
        assert!(run::<ValidAMM>(&st, &amm_too, &t, "tecINCOMPLETE", 10).unwrap_err().contains("tecINCOMPLETE"));
    }

    /// rippled's testAMMDeleteInvariants (InvariantsAMM_test.cpp:44-123), with fixCleanup3_3_0 on and off.
    #[test]
    fn amm_deletion_rules_follow_fix_cleanup_3_3_0() {
        for fix in [true, false] {
            let st = state_with(if fix { &["fixAMMv1_3", "fixCleanup3_3_0"][..] } else { &["fixAMMv1_3"][..] });
            let check = |ty: &str, result: &str, deleted_lp: Option<&str>| {
                let t = tx(json!({"TransactionType": ty, "Account": h(&LP), "Fee": "10", "Sequence": 1}));
                let touches: Vec<Touch> = deleted_lp.map(|l| vec![deleted(amm_key(), amm_obj(l))]).unwrap_or_default();
                run::<ValidAMM>(&st, &touches, &t, result, 10)
            };
            let expect_fail = |r: Result<(), String>, msg: &str| {
                if fix {
                    assert!(r.as_ref().unwrap_err().contains(msg), "{msg}: {r:?}");
                } else {
                    assert_eq!(r, Ok(()), "{msg}");
                }
            };
            expect_fail(check("Payment", "tesSUCCESS", Some("1")), "unexpected AMM deletion by Payment");
            expect_fail(check("AMMDelete", "tesSUCCESS", None), "AMM object remained on tesSUCCESS");
            expect_fail(check("AMMDelete", "tesSUCCESS", Some("1")), "deleted with non-zero LP balance");
            expect_fail(check("AMMDelete", "tecINCOMPLETE", Some("0")), "deleted when result is not tesSUCCESS");
            assert_eq!(check("AMMWithdraw", "tesSUCCESS", Some("1")), Ok(()));
            assert_eq!(check("AMMClawback", "tesSUCCESS", Some("1")), Ok(()));
            assert_eq!(check("AMMDelete", "tesSUCCESS", Some("0")), Ok(()));
            assert_eq!(check("AMMWithdraw", "tesSUCCESS", Some("0")), Ok(()));
            assert_eq!(check("AMMClawback", "tesSUCCESS", Some("0")), Ok(()));
            assert_eq!(check("AMMDelete", "tecINCOMPLETE", None), Ok(()), "a partial delete touching no AMM object");
        }
    }

    #[test]
    fn transactions_that_touch_no_amm_pass() {
        let t = tx(json!({"TransactionType": "AccountSet", "Account": h(&LP), "Fee": "10", "Sequence": 1}));
        assert_eq!(run::<ValidAMM>(&state_with(V13), &[], &t, "tesSUCCESS", 10), Ok(()));
        let fee = tx(json!({"TransactionType": "SetFee", "Account": "", "Fee": "0", "Sequence": 0}));
        assert_eq!(run::<ValidAMM>(&state_with(V13), &[], &fee, "tesSUCCESS", 0), Ok(()));
    }

    // ── The AMM account as the HIGH side of its pool line, and an MPT pool side ──

    /// An AMM account that sorts ABOVE the issuer GW (0x22…), so it is the high side of the pool's trust line.
    const AMM_HI: [u8; 20] = [0x44; 20];
    const MPT_ID: &str = "0000000700000000000000000000000000000000000000AB";

    fn hi_amm_obj(lpt: &str) -> Value {
        let mut v = amm_obj(lpt);
        v["Account"] = json!(h(&AMM_HI));
        v["LPTokenBalance"]["issuer"] = json!(h(&AMM_HI));
        v
    }
    fn hi_root(drops: &str) -> Value {
        let mut v = root(drops);
        v["Account"] = json!(h(&AMM_HI));
        v
    }
    /// The pool's USD line with the AMM account high: the line's Balance is in the LOW side's (GW's) terms, so the
    /// pool holding `held` USD is a Balance of `-held`.
    fn hi_line(balance: &str) -> Value {
        json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0101_0000u32,
            "Balance": {"currency": "USD", "issuer": "0000000000000000000000000000000000000001", "value": balance},
            "LowLimit": {"currency": "USD", "issuer": h(&GW), "value": "0"},
            "HighLimit": {"currency": "USD", "issuer": h(&AMM_HI), "value": "0"},
        })
    }
    fn hi_deposit(x0: &str, b0: &str, lpt0: &str, x1: &str, b1: &str, lpt1: &str) -> Vec<Touch> {
        assert!(AMM_HI > GW);
        vec![
            modified(amm_key(), hi_amm_obj(lpt0), hi_amm_obj(lpt1)),
            modified(keylet::account_root_key(&AMM_HI), hi_root(x0), hi_root(x1)),
            modified(keylet::ripple_state_key(&AMM_HI, &GW, &usd20()), hi_line(b0), hi_line(b1)),
        ]
    }

    #[test]
    fn a_pool_line_with_the_amm_account_high_reads_its_negative_balance_as_the_pool() {
        // 1,000,000 XRP and 1,000,000 USD held, the line's Balance -1000000: sqrt(1e12 * 1e6) = 1e9.
        let st = state_with(V13);
        for ty in ["AMMDeposit", "AMMWithdraw"] {
            let t = amm_tx(ty);
            let case = |lpt: &str| {
                run::<ValidAMM>(&st, &hi_deposit("900000000000", "-900000", "900000000", "1000000000000", "-1000000", lpt), &t, "tesSUCCESS", 10)
            };
            assert_eq!(case("1000000000"), Ok(()), "{ty}");
            assert_eq!(case("1000000000.009"), Ok(()), "{ty}: within the tolerance");
            assert!(case("1000000000.011").unwrap_err().contains("against LPTokenBalance"), "{ty}: beyond it");
            assert!(case("1000000001").is_err(), "{ty}");
            // Read without the flip, the pool would be -1000000 USD: a negative side, which throws.
            let wrong_way = hi_deposit("900000000000", "-900000", "900000000", "1000000000000", "1000000", "1000000000");
            assert!(run::<ValidAMM>(&st, &wrong_way, &t, "tesSUCCESS", 10).unwrap_err().contains("exception"), "{ty}");
        }
        // A withdrawal emptying the pool: Balance 0 on the line.
        let empty = hi_deposit("1000000000000", "-1000000", "1000000000", "0", "0", "0");
        assert_eq!(run::<ValidAMM>(&st, &empty, &amm_tx("AMMWithdraw"), "tesSUCCESS", 10), Ok(()));
        // Large330: the same verdicts.
        let large = state_with(&["fixAMMv1_3", "SingleAssetVault"]);
        let t = amm_tx("AMMDeposit");
        let case = |lpt: &str| {
            run::<ValidAMM>(&large, &hi_deposit("900000000000", "-900000", "900000000", "1000000000000", "-1000000", lpt), &t, "tesSUCCESS", 10)
        };
        assert_eq!(case("1000000000.009"), Ok(()));
        assert!(case("1000000000.011").is_err());
    }

    fn mpt_tx(ty: &str) -> crate::ledger::transactor::TxFields {
        tx(json!({
            "TransactionType": ty, "Account": h(&LP), "Fee": "10", "Sequence": 5,
            "Asset": {"currency": "XRP"}, "Asset2": {"mpt_issuance_id": MPT_ID},
        }))
    }
    fn mpt_token(amount: Option<&str>) -> Value {
        let mut v = json!({"LedgerEntryType": "MPToken", "Flags": 4, "Account": h(&AMM), "MPTokenIssuanceID": MPT_ID});
        if let Some(a) = amount {
            v["MPTAmount"] = json!(a);
        }
        v
    }
    fn mpt_key() -> Hash256 {
        let id = <[u8; 24]>::try_from(hex::decode(MPT_ID).unwrap().as_slice()).unwrap();
        keylet::mptoken_key(&keylet::mpt_issuance_key(&id), &AMM)
    }
    fn mpt_pool(x0: &str, m0: Option<&str>, lpt0: &str, x1: &str, m1: Option<&str>, lpt1: &str) -> Vec<Touch> {
        vec![
            modified(amm_key(), amm_obj(lpt0), amm_obj(lpt1)),
            modified(root_key(), root(x0), root(x1)),
            modified(mpt_key(), mpt_token(m0), mpt_token(m1)),
        ]
    }

    #[test]
    fn an_mpt_pool_side_is_read_from_the_amm_accounts_mptoken() {
        // 1,000,000 XRP and 1,000,000 MPT units: sqrt(1e12 * 1e6) = 1e9.
        let st = state_with(V13);
        for ty in ["AMMDeposit", "AMMWithdraw"] {
            let t = mpt_tx(ty);
            let case = |lpt: &str| {
                run::<ValidAMM>(&st, &mpt_pool("900000000000", Some("900000"), "900000000", "1000000000000", Some("1000000"), lpt), &t, "tesSUCCESS", 10)
            };
            assert_eq!(case("1000000000"), Ok(()), "{ty}");
            assert_eq!(case("1000000000.009"), Ok(()), "{ty}");
            assert!(case("1000000000.011").is_err(), "{ty}");
            assert!(case("1000000001").is_err(), "{ty}");
        }
        // An emptied MPToken (MPTAmount omitted at zero) beside a full XRP side: not a valid pool for either.
        let half = mpt_pool("1000000000000", Some("1000000"), "1000000000", "1000000000000", None, "0");
        assert!(run::<ValidAMM>(&st, &half, &mpt_tx("AMMWithdraw"), "tesSUCCESS", 10).is_err());
        let empty = mpt_pool("1000000000000", Some("1000000"), "1000000000", "0", None, "0");
        assert_eq!(run::<ValidAMM>(&st, &empty, &mpt_tx("AMMWithdraw"), "tesSUCCESS", 10), Ok(()));
        // No MPToken at all reads as zero: a deposit leaving it so fails.
        let no_token = vec![
            modified(amm_key(), amm_obj("900000000"), amm_obj("1000000000")),
            modified(root_key(), root("900000000000"), root("1000000000000")),
        ];
        assert!(run::<ValidAMM>(&st, &no_token, &mpt_tx("AMMDeposit"), "tesSUCCESS", 10).is_err());
    }

    #[test]
    fn an_unreadable_asset_field_is_rippleds_exception_and_fails_whatever_the_amendments() {
        let touches = deposit("900000000000", "900000", "900000000", "1000000000000", "1000000", "1000000000");
        let no_asset2 = tx(json!({
            "TransactionType": "AMMDeposit", "Account": h(&LP), "Fee": "10", "Sequence": 5,
            "Asset": {"currency": "XRP"},
        }));
        let garbled = tx(json!({
            "TransactionType": "AMMWithdraw", "Account": h(&LP), "Fee": "10", "Sequence": 5,
            "Asset": 5, "Asset2": {"currency": "USD", "issuer": h(&GW)},
        }));
        for st in [state_with(V13), state_with(&[])] {
            for t in [&no_asset2, &garbled] {
                let r = run::<ValidAMM>(&st, &touches, t, "tesSUCCESS", 10);
                assert!(r.as_ref().unwrap_err().contains("exception") && r.as_ref().unwrap_err().contains("Asset"), "{r:?}");
            }
        }
        // AMMCreate without a readable Amount2.
        let create = tx(json!({"TransactionType": "AMMCreate", "Account": h(&LP), "Fee": "10", "Sequence": 5, "Amount": "10000000"}));
        let made = vec![created(amm_key(), amm_obj("31622.77660168379")), created(root_key(), root("10000000"))];
        assert!(run::<ValidAMM>(&state_with(&[]), &made, &create, "tesSUCCESS", 10).unwrap_err().contains("exception"));
    }

    // ── NFToken pages ──

    fn a(n: u8) -> [u8; 20] {
        [n; 20]
    }
    fn first_id() -> [u8; 32] {
        let b = hex::decode("0000000000000000000000000000000000000001FFFFFFFFFFFFFFFF00000000").unwrap();
        <[u8; 32]>::try_from(b.as_slice()).unwrap()
    }
    fn inc(mut id: [u8; 32]) -> [u8; 32] {
        for b in id.iter_mut().rev() {
            let (v, carry) = b.overflowing_add(1);
            *b = v;
            if !carry {
                break;
            }
        }
        id
    }
    fn ids(n: usize) -> Vec<[u8; 32]> {
        let mut out = Vec::new();
        let mut id = first_id();
        for _ in 0..n {
            out.push(id);
            id = inc(id);
        }
        out
    }
    fn page(tokens: &[[u8; 32]]) -> Value {
        let arr: Vec<Value> =
            tokens.iter().map(|t| json!({"NFToken": {"NFTokenID": hex::encode_upper(t), "URI": "68747470"}})).collect();
        json!({"LedgerEntryType": "NFTokenPage", "Flags": 0, "NFTokens": arr})
    }
    fn max_page(owner: &[u8; 20]) -> Hash256 {
        crate::ledger::nftpage::max_page_key(owner)
    }
    fn min_page(owner: &[u8; 20]) -> Hash256 {
        crate::ledger::nftpage::page_key(owner, &[0; 12])
    }
    /// `keylet::nftokenPage(base, token)`: the base's owner bits with the token's low 96 bits.
    fn page_for(owner: &[u8; 20], token: &[u8; 32]) -> Hash256 {
        let mut low = [0u8; 12];
        low.copy_from_slice(&token[20..]);
        crate::ledger::nftpage::page_key(owner, &low)
    }
    fn mint_tx() -> crate::ledger::transactor::TxFields {
        tx(json!({"TransactionType": "NFTokenMint", "Account": h(&a(1)), "Fee": "10", "Sequence": 1, "NFTokenTaxon": 0}))
    }
    fn nft_run(touches: &[Touch], fix: bool) -> Result<(), String> {
        let st = state_with(if fix { &["fixNFTokenPageLinks"][..] } else { &[][..] });
        run::<ValidNFTokenPage>(&st, touches, &mint_tx(), "tesSUCCESS", 10)
    }

    #[test]
    fn a_well_formed_page_passes() {
        assert_eq!(nft_run(&[created(max_page(&a(1)), page(&ids(32)))], true), Ok(()));
        let before = page(&ids(3));
        let after = page(&ids(4));
        assert_eq!(nft_run(&[modified(max_page(&a(1)), before, after)], true), Ok(()));
        // Linked pages: a lower page whose bound is above its tokens, pointing up to the max page.
        let low = page_for(&a(1), &inc(ids(2)[1]));
        let mut lower = page(&ids(2));
        lower["NextPageMin"] = json!(hex::encode_upper(max_page(&a(1)).0));
        let mut upper = page(&[inc(inc(ids(2)[1]))]);
        upper["PreviousPageMin"] = json!(hex::encode_upper(low.0));
        assert_eq!(nft_run(&[created(low, lower), created(max_page(&a(1)), upper)], true), Ok(()));
    }

    /// rippled's testNFTokenPageInvariants (InvariantsEscrowNFT_test.cpp:211-340).
    #[test]
    fn rippleds_nftoken_page_cases_fail() {
        let k = max_page(&a(1));
        let cases: Vec<(&str, Vec<Touch>)> = vec![
            ("invalid size", vec![created(k, page(&[]))]),
            ("invalid size", vec![created(k, page(&ids(33)))]),
            ("not sorted", vec![created(k, page(&[ids(2)[1], ids(2)[0]]))]),
            ("empty URI", {
                let mut p = page(&ids(1));
                p["NFTokens"][0]["NFToken"]["URI"] = json!("");
                vec![created(k, p)]
            }),
            ("improperly linked", {
                let mut p = page(&ids(1));
                p["PreviousPageMin"] = json!(hex::encode_upper(k.0));
                vec![created(k, p)]
            }),
            ("improperly linked", {
                let mut p = page(&ids(1));
                p["PreviousPageMin"] = json!(hex::encode_upper(min_page(&a(2)).0));
                vec![created(k, p)]
            }),
            ("improperly linked", {
                let mut p = page(&ids(1));
                p["NextPageMin"] = json!(hex::encode_upper(k.0));
                vec![created(k, p)]
            }),
            ("improperly linked", {
                let mut p = page(&ids(1));
                p["NextPageMin"] = json!(hex::encode_upper(max_page(&a(2)).0));
                vec![created(page_for(&a(1), &inc(ids(1)[0])), p)]
            }),
            ("incorrect page", vec![created(page_for(&a(1), &ids(2)[1]), page(&ids(2)))]),
        ];
        for (want, touches) in cases {
            let r = nft_run(&touches, true);
            assert!(r.as_ref().is_err_and(|e| e.contains(want)), "{want}: {r:?}");
            // These hold with or without fixNFTokenPageLinks.
            assert!(nft_run(&touches, false).is_err(), "{want}");
        }
    }

    #[test]
    fn a_deleted_page_may_be_empty_and_a_token_below_the_previous_page_is_misplaced() {
        // A middle page deleted: its content at deletion is empty, which is fine.
        let low = page_for(&a(1), &inc(ids(2)[1]));
        assert_eq!(nft_run(&[deleted(low, page(&[]))], true), Ok(()));
        let touches = vec![(low, Some(page(&ids(2))), Some(page(&[])), true)];
        assert_eq!(nft_run(&touches, true), Ok(()));
        // A token below the previous page's bound: misplaced (and out of order against that bound; misplaced is
        // reported first).
        let mut p = page(&ids(1));
        p["PreviousPageMin"] = json!(hex::encode_upper(page_for(&a(1), &inc(ids(1)[0])).0));
        assert!(nft_run(&[created(max_page(&a(1)), p)], true).unwrap_err().contains("incorrect page"));
    }

    #[test]
    fn deleting_the_last_page_or_losing_a_link_fails_only_under_fix_nftoken_page_links() {
        // The max page deleted while a page precedes it.
        let mut last = page(&ids(1));
        last["PreviousPageMin"] = json!(hex::encode_upper(min_page(&a(1)).0));
        let mut gone = last.clone();
        gone["NFTokens"] = json!([]);
        let touches = vec![(max_page(&a(1)), Some(last), Some(gone), true)];
        assert!(nft_run(&touches, true).unwrap_err().contains("Last NFT page deleted"));
        assert_eq!(nft_run(&touches, false), Ok(()));
        // The last page alone (no PreviousPageMin) may go.
        assert_eq!(nft_run(&[deleted(max_page(&a(1)), page(&ids(1)))], true), Ok(()));

        // A lower page losing its NextPageMin.
        let k = page_for(&a(1), &inc(ids(2)[1]));
        let mut before = page(&ids(1));
        before["NextPageMin"] = json!(hex::encode_upper(max_page(&a(1)).0));
        let after = page(&ids(2));
        let touches = vec![modified(k, before.clone(), after.clone())];
        assert!(nft_run(&touches, true).unwrap_err().contains("Lost NextMinPage link"));
        assert_eq!(nft_run(&touches, false), Ok(()));
        // A change to the max page (which never has a NextPageMin) passes.
        let touches = vec![modified(max_page(&a(1)), page(&ids(1)), page(&ids(2)))];
        assert_eq!(nft_run(&touches, true), Ok(()));
        // Keeping the link passes.
        let mut kept = after;
        kept["NextPageMin"] = before["NextPageMin"].clone();
        assert_eq!(nft_run(&[modified(k, before, kept)], true), Ok(()));
    }

    #[test]
    fn objects_other_than_nft_pages_are_ignored() {
        let touches = vec![modified(root_key(), root("1"), root("2")), created(line_key(), line("0"))];
        assert_eq!(nft_run(&touches, true), Ok(()));
    }

    // ── NFT counts ──

    fn acct_root(id: &[u8; 20], minted: Option<u64>, burned: Option<u64>) -> Value {
        let mut v = json!({"LedgerEntryType": "AccountRoot", "Flags": 0, "Account": h(id), "Balance": "100000000", "OwnerCount": 1, "Sequence": 7});
        if let Some(m) = minted {
            v["MintedNFTokens"] = json!(m);
        }
        if let Some(b) = burned {
            v["BurnedNFTokens"] = json!(b);
        }
        v
    }
    fn count_run(ty: &str, result: &str, touches: &[Touch]) -> Result<(), String> {
        let t = tx(json!({"TransactionType": ty, "Account": h(&a(1)), "Fee": "10", "Sequence": 7}));
        run::<NFTokenCountTracking>(&state_with(&[]), touches, &t, result, 10)
    }
    fn root_touch(n: u8, b: (Option<u64>, Option<u64>), af: (Option<u64>, Option<u64>)) -> Touch {
        modified(keylet::account_root_key(&a(n)), acct_root(&a(n), b.0, b.1), acct_root(&a(n), af.0, af.1))
    }

    #[test]
    fn a_mint_raises_minted_and_nothing_else() {
        assert_eq!(count_run("NFTokenMint", "tesSUCCESS", &[root_touch(1, (None, None), (Some(1), None))]), Ok(()));
        assert_eq!(count_run("NFTokenMint", "tesSUCCESS", &[root_touch(1, (Some(41), Some(3)), (Some(42), Some(3)))]), Ok(()));
        assert!(count_run("NFTokenMint", "tesSUCCESS", &[root_touch(1, (Some(4), None), (Some(4), None))])
            .unwrap_err()
            .contains("didn't increase"));
        assert!(count_run("NFTokenMint", "tecNO_ISSUER", &[root_touch(1, (Some(4), None), (Some(5), None))])
            .unwrap_err()
            .contains("failed minting"));
        assert_eq!(count_run("NFTokenMint", "tecNO_ISSUER", &[root_touch(1, (Some(4), None), (Some(4), None))]), Ok(()));
        assert!(count_run("NFTokenMint", "tesSUCCESS", &[root_touch(1, (Some(4), Some(1)), (Some(5), Some(2)))])
            .unwrap_err()
            .contains("minting changed the number of burned"));
    }

    #[test]
    fn a_burn_raises_burned_and_nothing_else() {
        // The issuer's root carries the counts; the owner burning is another root.
        let touches = vec![
            root_touch(2, (Some(10), Some(2)), (Some(10), Some(3))),
            root_touch(1, (None, None), (None, None)),
        ];
        assert_eq!(count_run("NFTokenBurn", "tesSUCCESS", &touches), Ok(()));
        assert!(count_run("NFTokenBurn", "tesSUCCESS", &[root_touch(2, (Some(10), Some(2)), (Some(10), Some(2)))])
            .unwrap_err()
            .contains("didn't increase"));
        assert!(count_run("NFTokenBurn", "tecNO_ENTRY", &touches).unwrap_err().contains("failed burning"));
        assert!(count_run("NFTokenBurn", "tesSUCCESS", &[root_touch(2, (Some(10), Some(2)), (Some(11), Some(3)))])
            .unwrap_err()
            .contains("burning changed the number of minted"));
    }

    #[test]
    fn other_transactions_never_move_the_counts() {
        // An offer acceptance touching both roots, counts unchanged.
        let accept = vec![root_touch(1, (Some(5), Some(1)), (Some(5), Some(1))), root_touch(3, (None, None), (None, None))];
        assert_eq!(count_run("NFTokenAcceptOffer", "tesSUCCESS", &accept), Ok(()));
        // An account deleted with its counts: before and the deleted object carry the same.
        let gone = vec![deleted(keylet::account_root_key(&a(1)), acct_root(&a(1), Some(9), Some(4)))];
        assert_eq!(count_run("AccountDelete", "tesSUCCESS", &gone), Ok(()));
        // A fee-only tec, and a pseudo-transaction touching nothing.
        assert_eq!(count_run("Payment", "tecPATH_DRY", &[root_touch(1, (Some(5), None), (Some(5), None))]), Ok(()));
        let fee = tx(json!({"TransactionType": "SetFee", "Account": "", "Fee": "0", "Sequence": 0}));
        assert_eq!(run::<NFTokenCountTracking>(&state_with(&[]), &[], &fee, "tesSUCCESS", 0), Ok(()));
        assert!(count_run("Payment", "tesSUCCESS", &[root_touch(1, (Some(5), None), (Some(6), None))])
            .unwrap_err()
            .contains("minted tokens changed without a mint"));
        assert!(count_run("AccountSet", "tesSUCCESS", &[root_touch(1, (None, None), (None, Some(1)))])
            .unwrap_err()
            .contains("burned tokens changed without a burn"));
        // A created root with counts (none exist on mainnet, but the sums say so).
        let born = vec![created(keylet::account_root_key(&a(4)), acct_root(&a(4), Some(1), None))];
        assert!(count_run("Payment", "tesSUCCESS", &born).is_err());
    }

    #[test]
    fn the_totals_wrap_at_32_bits_as_rippleds_do() {
        // Two roots summing past u32::MAX before and after, by the same amount: equal after wrapping.
        let touches = vec![
            root_touch(1, (Some(u32::MAX as u64), None), (Some(u32::MAX as u64), None)),
            root_touch(2, (Some(5), None), (Some(5), None)),
        ];
        assert_eq!(count_run("Payment", "tesSUCCESS", &touches), Ok(()));
    }
}
