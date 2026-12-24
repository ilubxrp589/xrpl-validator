//! Invariant checks ported from rippled 3.4.1 FreezeInvariant.cpp, DirectoryInvariant.cpp,
//! PermissionedDEXInvariant.cpp and PermissionedDomainInvariant.cpp (src/libxrpl/tx/invariants/).
//! rippled 3.5.0-rc changes none of the four beyond renames (`SLE::ConstRef`, `HashSet<UInt256>`).

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use xrpl_core::types::Hash256;

#[allow(unused_imports)]
use super::util::*;
use super::{Change, Ctx, Invariant};
use crate::ledger::keylet;
use crate::tx::offer::{amount_currency20, amount_issuer20, decode20};

// ---------------------------------------------------------------------------
// Small readers of engine JSON for this file
// ---------------------------------------------------------------------------

/// A 256-bit field (hex string, either case); None when absent or malformed.
fn h256(v: &Value, field: &str) -> Option<Hash256> {
    let b = hex::decode(v.get(field)?.as_str()?).ok()?;
    Some(Hash256(b.as_slice().try_into().ok()?))
}

/// `getFieldH256` of a field rippled always has: the zero hash when absent (an STObject's default).
fn h256_or_zero(v: &Value, field: &str) -> Hash256 {
    h256(v, field).unwrap_or(Hash256([0; 32]))
}

/// An AccountID field (40-char hex or an r-address).
fn account(v: &Value, field: &str) -> Option<[u8; 20]> {
    decode20(v.get(field)?.as_str()?)
}

fn short(k: &Hash256) -> String {
    hex::encode_upper(k.0)
}

fn acct_hex(a: &[u8; 20]) -> String {
    hex::encode_upper(a)
}

/// An IOU value as an exact decimal: sign, significant digits with no leading or trailing zeros (empty = zero)
/// and the power of ten of the last digit. Compared exactly; rippled's `STAmount` subtraction of two
/// normalized amounts has the sign of the exact difference, which is all `TransfersNotFrozen` uses.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Dec {
    neg: bool,
    digits: Vec<u8>,
    exp: i64,
}

impl Dec {
    fn zero() -> Dec {
        Dec { neg: false, digits: Vec::new(), exp: 0 }
    }

    /// "-12.5e-3", "1000", "0.000"; None when the text is not a decimal number.
    fn parse(s: &str) -> Option<Dec> {
        let (neg, body) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s.strip_prefix('+').unwrap_or(s)),
        };
        let (mant, e) = match body.find(['e', 'E']) {
            Some(i) => (&body[..i], body[i + 1..].parse::<i64>().ok()?),
            None => (body, 0),
        };
        let (int, frac) = match mant.find('.') {
            Some(i) => (&mant[..i], &mant[i + 1..]),
            None => (mant, ""),
        };
        if int.is_empty() && frac.is_empty() {
            return None;
        }
        let mut digits = Vec::with_capacity(int.len() + frac.len());
        for c in int.chars().chain(frac.chars()) {
            digits.push(c.to_digit(10)? as u8);
        }
        let mut exp = e - frac.len() as i64;
        let lead = digits.iter().take_while(|d| **d == 0).count();
        digits.drain(..lead);
        while digits.last() == Some(&0) {
            digits.pop();
            exp += 1;
        }
        if digits.is_empty() {
            return Some(Dec::zero());
        }
        Some(Dec { neg, digits, exp })
    }

    /// The `value` of an amount object.
    fn of_amount(v: &Value) -> Option<Dec> {
        Dec::parse(v.get("value")?.as_str()?)
    }

    fn signum(&self) -> i8 {
        if self.digits.is_empty() {
            0
        } else if self.neg {
            -1
        } else {
            1
        }
    }

    /// Exact `self - other`; None when the two are absurdly far apart (more than 2000 digits of alignment, never a
    /// real STAmount pair), where the caller falls back to the comparison.
    fn sub(&self, other: &Dec) -> Option<Dec> {
        if other.digits.is_empty() {
            return Some(self.clone());
        }
        if self.digits.is_empty() {
            return Some(Dec { neg: !other.neg, ..other.clone() });
        }
        let e = self.exp.min(other.exp);
        let top = (self.digits.len() as i64 + self.exp).max(other.digits.len() as i64 + other.exp);
        let span = top - e;
        if span > 2000 {
            return None;
        }
        // Little-endian digits: index i is the 10^(e + i) place.
        let le = |d: &Dec| -> Vec<u8> {
            let mut v = vec![0u8; span as usize + 1];
            let shift = (d.exp - e) as usize;
            for (i, digit) in d.digits.iter().rev().enumerate() {
                v[shift + i] = *digit;
            }
            v
        };
        let (a, b) = (le(self), le(other));
        let b_neg = !other.neg; // self + (-other)
        let (neg, out) = if self.neg == b_neg {
            let mut out = vec![0u8; a.len() + 1];
            let mut carry = 0u8;
            for i in 0..a.len() {
                let t = a[i] + b[i] + carry;
                out[i] = t % 10;
                carry = t / 10;
            }
            out[a.len()] = carry;
            (self.neg, out)
        } else {
            // Subtract the smaller magnitude from the larger; the result takes the larger one's sign.
            let a_bigger = a.iter().rev().cmp(b.iter().rev()).is_ge();
            let (big, small, neg) = if a_bigger { (&a, &b, self.neg) } else { (&b, &a, b_neg) };
            let mut out = vec![0u8; big.len()];
            let mut borrow = 0i8;
            for i in 0..big.len() {
                let mut t = big[i] as i8 - small[i] as i8 - borrow;
                borrow = 0;
                if t < 0 {
                    t += 10;
                    borrow = 1;
                }
                out[i] = t as u8;
            }
            (neg, out)
        };
        let mut digits: Vec<u8> = out.into_iter().rev().collect();
        let mut exp = e;
        let lead = digits.iter().take_while(|d| **d == 0).count();
        digits.drain(..lead);
        while digits.last() == Some(&0) {
            digits.pop();
            exp += 1;
        }
        if digits.is_empty() {
            return Some(Dec::zero());
        }
        Some(Dec { neg, digits, exp })
    }

    /// `10^(digits + exp)`: the power of ten just above the magnitude (|x| < 10^this).
    fn magnitude_ceiling(&self) -> i64 {
        self.digits.len() as i64 + self.exp
    }

    /// Exact signed comparison.
    fn cmp(&self, other: &Dec) -> std::cmp::Ordering {
        use std::cmp::Ordering::*;
        let (a, b) = (self.signum(), other.signum());
        if a != b {
            return a.cmp(&b);
        }
        if a == 0 {
            return Equal;
        }
        // Same sign: compare magnitudes (order of magnitude first, then the digits).
        let mag_a = self.digits.len() as i64 + self.exp;
        let mag_b = other.digits.len() as i64 + other.exp;
        let mag = mag_a.cmp(&mag_b).then_with(|| self.digits.cmp(&other.digits));
        if a < 0 {
            mag.reverse()
        } else {
            mag
        }
    }
}

// ---------------------------------------------------------------------------
// TransfersNotFrozen
// ---------------------------------------------------------------------------

const LSF_GLOBAL_FREEZE: u32 = 0x0040_0000;
const LSF_LOW_FREEZE: u32 = 0x0040_0000;
const LSF_HIGH_FREEZE: u32 = 0x0080_0000;
const LSF_AMM_NODE: u32 = 0x0100_0000;
const LSF_LOW_DEEP_FREEZE: u32 = 0x0200_0000;
const LSF_HIGH_DEEP_FREEZE: u32 = 0x0400_0000;
/// A balance difference with |d| < 10^this is zero to rippled: IOUAmount's smallest nonzero magnitude is
/// kMinValue (1e15) x 10^kMinOffset (-96) = 1e-81.
const IOU_DIFF_ZERO_CEILING: i64 = -81;
/// `tfLoanDefault` (TxFlags.h).
const TF_LOAN_DEFAULT: u32 = 0x0001_0000;

/// The parts of a changed trust line (the `after` SLE) the verdict reads.
#[derive(Clone)]
struct Line {
    key: Hash256,
    flags: u32,
    currency: [u8; 20],
    low: [u8; 20],
    high: [u8; 20],
}

#[derive(Clone)]
struct BalanceChange {
    line: Line,
    sign: i8,
}

#[derive(Default)]
struct IssuerChanges {
    senders: Vec<BalanceChange>,
    receivers: Vec<BalanceChange>,
    /// rippled 3.5.0 `IssuerChanges::hasIssuerLeg` (FreezeInvariant.h:38-51): some line in the group has this
    /// account as its issuer side (its own balance below zero before or after). Recorded whatever the rules; read
    /// only under fixCleanup3_5_0.
    has_issuer_leg: bool,
}

/// `LoanDefaultFreezeExemptAccounts` (LendingHelpers.h:76), with the asset reduced to what the check uses: the
/// vault asset's currency when it is an `Issue` (None for an MPT).
struct LoanDefaultExempt {
    issuer: [u8; 20],
    broker: [u8; 20],
    vault: [u8; 20],
    issue_currency: Option<[u8; 20]>,
}

/// `getLoanDefaultFreezeExemptAccounts` (LendingHelpers.cpp:84-116): for a LoanManage with tfLoanDefault under
/// fixCleanup3_4_0, the vault asset's issuer, the broker and vault pseudo-accounts, from Loan -> LoanBroker -> Vault.
fn loan_default_exempt(cx: &Ctx<'_>) -> Option<LoanDefaultExempt> {
    if cx.tx.tx_type != "LoanManage" || flags(&cx.tx.fields) & TF_LOAN_DEFAULT == 0 || !cx.view.enabled("fixCleanup3_4_0") {
        return None;
    }
    let typed = |key: Hash256, ty: &str| cx.view.read(&key).filter(|v| entry_type(v) == Some(ty));
    let loan = typed(h256(&cx.tx.fields, "LoanID")?, "Loan")?;
    let broker = typed(h256(&loan, "LoanBrokerID")?, "LoanBroker")?;
    let vault = typed(h256(&broker, "VaultID")?, "Vault")?;
    let asset = vault.get("Asset")?;
    let (issuer, issue_currency) = if let Some(id) = asset.get("mpt_issuance_id").and_then(|v| v.as_str()) {
        // MPTID = sequence (4 bytes) || issuer (20 bytes).
        let b = hex::decode(id).ok()?;
        (<[u8; 20]>::try_from(b.get(4..24)?).ok()?, None)
    } else {
        let cur = amount_currency20(asset)?;
        let issuer = if cur == [0; 20] { [0; 20] } else { amount_issuer20(asset)? };
        (issuer, Some(cur))
    };
    Some(LoanDefaultExempt {
        issuer,
        broker: account(&broker, "Account")?,
        vault: account(&vault, "Account")?,
        issue_currency,
    })
}

/// rippled `TransfersNotFrozen` (FreezeInvariant.cpp:27-337): a trust-line balance may not move out of a frozen
/// line, nor into or out of a deep-frozen line or a line under the issuer's global freeze, unless the issuer
/// itself is the other party. Changes are grouped per (currency, issuer) and judged only when that issuer has both
/// a sender and a receiver. Enforced (Err) under DeepFreeze; without it rippled only logs and passes, as here.
/// Under fixCleanup3_5_0 (rippled 3.5.0) a group whose account is only a holder on every one of its lines is not
/// judged at all.
#[derive(Default)]
pub struct TransfersNotFrozen {
    /// rippled's `std::map<Issue, IssuerChanges>`: ordered by (currency, account).
    balance_changes: BTreeMap<([u8; 20], [u8; 20]), IssuerChanges>,
    /// AccountRoots the transaction touched, by account (their `after`).
    possible_issuers: HashMap<[u8; 20], Value>,
}

impl TransfersNotFrozen {
    /// `recordBalance` (3.5.0 FreezeInvariant.cpp:178-196: the record also tags the group's issuer leg).
    fn record(&mut self, issue: ([u8; 20], [u8; 20]), change: BalanceChange, is_issuer_leg: bool) {
        let changes = self.balance_changes.entry(issue).or_default();
        changes.has_issuer_leg |= is_issuer_leg;
        if change.sign < 0 {
            changes.senders.push(change);
        } else {
            changes.receivers.push(change);
        }
    }

    /// `findIssuer`: a touched AccountRoot first, else the view.
    fn find_issuer(&self, issuer: &[u8; 20], cx: &Ctx<'_>) -> Option<Value> {
        if let Some(v) = self.possible_issuers.get(issuer) {
            return Some(v.clone());
        }
        cx.view
            .read(&keylet::account_root_key(issuer))
            .filter(|v| entry_type(v) == Some("AccountRoot"))
    }
}

/// `validateFrozenState` (FreezeInvariant.cpp:266-337). Ok(true) passes, Ok(false) is rippled's logged-but-not-
/// enforced pass, Err is a failure.
#[allow(clippy::too_many_arguments)]
fn validate_frozen_state(
    change: &BalanceChange,
    high: bool,
    issuer: &[u8; 20],
    cx: &Ctx<'_>,
    enforce: bool,
    global_freeze: bool,
    fix_override_freeze: bool,
    loan: Option<&LoanDefaultExempt>,
) -> Result<(), String> {
    let line = &change.line;
    let freeze = change.sign < 0 && line.flags & (if high { LSF_LOW_FREEZE } else { LSF_HIGH_FREEZE }) != 0;
    let deep_freeze = line.flags & (if high { LSF_LOW_DEEP_FREEZE } else { LSF_HIGH_DEEP_FREEZE }) != 0;
    if !(global_freeze || deep_freeze || freeze) {
        return Ok(());
    }

    // hasPrivilege(tx, OverrideFreeze): AMMClawback is the only transaction type with it (transactions.macro).
    let is_amm_line = line.flags & LSF_AMM_NODE != 0;
    if (fix_override_freeze || !is_amm_line || global_freeze) && cx.tx.tx_type == "AMMClawback" {
        return Ok(());
    }

    // XLS-0066: LoanManage's default moves the vault asset issuer/broker and issuer/vault, exempt from freeze.
    if let Some(l) = loan {
        if l.issue_currency == Some(line.currency) {
            let is_pair = |a: &[u8; 20], b: &[u8; 20]| (line.low == *a && line.high == *b) || (line.low == *b && line.high == *a);
            if is_pair(&l.issuer, &l.broker) || is_pair(&l.issuer, &l.vault) {
                return Ok(());
            }
        }
    }

    if !enforce {
        // rippled logs fatal and returns !enforce (true): not enforced before DeepFreeze.
        return Ok(());
    }
    let why = if global_freeze {
        "the issuer's global freeze"
    } else if deep_freeze {
        "a deep freeze"
    } else {
        "a freeze"
    };
    Err(format!(
        "frozen funds moved: trust line {} (currency {}, low {}, high {}) {} funds under {}, issuer {}",
        short(&line.key),
        acct_hex(&line.currency),
        acct_hex(&line.low),
        acct_hex(&line.high),
        if change.sign > 0 { "received" } else { "sent" },
        why,
        acct_hex(issuer),
    ))
}

impl Invariant for TransfersNotFrozen {
    const NAME: &'static str = "TransfersNotFrozen";
    const ABOUT: &'static str = "frozen trust-line tokens do not move";

    fn visit(&mut self, c: &Change<'_>) {
        // isValidEntry (FreezeInvariant.cpp:116-139).
        let Some(after) = c.after else { return };
        let ty = entry_type(after);
        if ty == Some("AccountRoot") {
            if let Some(a) = account(after, "Account") {
                self.possible_issuers.entry(a).or_insert_with(|| after.clone());
            }
            return;
        }
        if ty != Some("RippleState") || c.before.is_some_and(|b| entry_type(b) != Some("RippleState")) {
            return;
        }

        // calculateBalanceChange (:141-167): a created line starts at zero, a deleted one ends at zero.
        let Some(balance) = after.get("Balance") else { return };
        let before = match c.before {
            Some(b) => match b.get("Balance").and_then(Dec::of_amount) {
                Some(d) => d,
                None => return,
            },
            None => Dec::zero(),
        };
        let after_bal = if c.is_delete {
            Dec::zero()
        } else {
            match Dec::of_amount(balance) {
                Some(d) => d,
                None => return,
            }
        };
        // rippled's `balanceAfter - balanceBefore` is STAmount + STAmount = `IOUAmount{Number + Number}`
        // (STAmount.cpp:372-400), and IOUAmount (IOUAmount.cpp:58-68) normalizes to a 16-digit mantissa in
        // [1e15, 1e16) and turns an exponent below kMinOffset (-96) into zero. A nonzero difference therefore
        // survives only when |d| >= 1e15 x 10^-96 = 1e-81; anything smaller is NO change. (Every valid nonzero
        // balance is itself >= 1e-81, so the paths where one side is zero, which skip IOUAmount, agree.)
        let sign = match after_bal.sub(&before) {
            Some(d) => {
                if d.digits.is_empty() || d.magnitude_ceiling() <= IOU_DIFF_ZERO_CEILING {
                    return;
                }
                d.signum()
            }
            None => match after_bal.cmp(&before) {
                std::cmp::Ordering::Equal => return,
                std::cmp::Ordering::Greater => 1i8,
                std::cmp::Ordering::Less => -1i8,
            },
        };

        // recordBalanceChanges (:187-202).
        let (Some(currency), Some(low), Some(high)) = (
            amount_currency20(balance),
            after.get("LowLimit").and_then(amount_issuer20),
            after.get("HighLimit").and_then(amount_issuer20),
        ) else {
            return;
        };
        let line = Line { key: *c.key, flags: flags(after), currency, low, high };
        // rippled 3.5.0 recordBalanceChanges (FreezeInvariant.cpp:221-226): the balance is the low account's, so
        // the low side is ever an issuer iff a balance (before or after, zero for a created / deleted line) is
        // below zero, the high side iff one is above zero. Collected whatever the rules (data only).
        let low_is_issuer = before.signum() < 0 || after_bal.signum() < 0;
        let high_is_issuer = before.signum() > 0 || after_bal.signum() > 0;
        // From the low account's view (the line's default): the issuer is the high side.
        self.record((currency, high), BalanceChange { line: line.clone(), sign }, high_is_issuer);
        // From the high account's view, which reverses the sign.
        self.record((currency, low), BalanceChange { line, sign: -sign }, low_is_issuer);
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let enforce = cx.view.enabled("DeepFreeze");
        let fix_override_freeze = cx.view.enabled("fixCleanup3_4_0");
        // rippled 3.5.0 FreezeInvariant.cpp:81.
        let fix_issuer_grouping = cx.view.enabled("fixCleanup3_5_0") && !cx.view.enabled("VaultContinuousAccrual");
        let loan = if self.balance_changes.is_empty() { None } else { loan_default_exempt(cx) };

        for ((currency, issuer_id), changes) in &self.balance_changes {
            let Some(issuer) = self.find_issuer(issuer_id, cx) else {
                if enforce {
                    return Err(format!(
                        "issuer account {} of a changed {} trust line not found",
                        acct_hex(issuer_id),
                        acct_hex(currency)
                    ));
                }
                continue;
            };

            // validateIssuerChanges (:215-264).
            // fixCleanup3_5_0 (3.5.0 FreezeInvariant.cpp:267-273): an account that is only a holder on every line
            // of its group issues nothing here, so its own freeze flags (GlobalFreeze included) don't restrict the
            // movements. Checked after the issuer lookup, as rippled's finalize finds the issuer first.
            if fix_issuer_grouping && !changes.has_issuer_leg {
                continue;
            }
            let global_freeze = flags(&issuer) & LSF_GLOBAL_FREEZE != 0;
            if changes.receivers.is_empty() || changes.senders.is_empty() {
                // Only issuing, or only returning to the issuer: allowed whatever the freezes.
                continue;
            }
            let issuer_account = account(&issuer, "Account").unwrap_or(*issuer_id);
            for change in changes.senders.iter().chain(changes.receivers.iter()) {
                let high = change.line.low == issuer_account;
                validate_frozen_state(
                    change,
                    high,
                    issuer_id,
                    cx,
                    enforce,
                    global_freeze,
                    fix_override_freeze,
                    loan.as_ref(),
                )?;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ValidBookDirectory
// ---------------------------------------------------------------------------

/// `getQuality(key)`: a book directory key's low 64 bits, big-endian.
fn key_quality(key: &Hash256) -> u64 {
    let mut q = [0u8; 8];
    q.copy_from_slice(&key.0[24..]);
    u64::from_be_bytes(q)
}

/// A UInt64 field: hex string (rippled's JSON) or a number.
fn u64_field(v: &Value, field: &str) -> Option<u64> {
    let f = v.get(field)?;
    f.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()).or_else(|| f.as_u64())
}

/// `badExchangeRate` (DirectoryInvariant.cpp:23-39): a book root (any book field present) whose ExchangeRate is
/// absent or differs from the quality its key encodes.
fn bad_exchange_rate(dir: &Value, key: &Hash256) -> bool {
    const BOOK_FIELDS: &[&str] = &[
        "ExchangeRate",
        "TakerPaysCurrency",
        "TakerPaysIssuer",
        "TakerPaysMPT",
        "TakerGetsCurrency",
        "TakerGetsIssuer",
        "TakerGetsMPT",
        "DomainID",
    ];
    let is_root_book = BOOK_FIELDS.iter().any(|f| dir.get(*f).is_some());
    is_root_book && u64_field(dir, "ExchangeRate") != Some(key_quality(key))
}

/// rippled `ValidBookDirectory` (DirectoryInvariant.cpp:43-102): a directory root page created (or a page moved to
/// a new root) must, if it is an order-book page, carry the ExchangeRate its key encodes; a new child page (or one
/// whose RootIndex changed) must point at a root that exists. Ordinary edits and deletions are not checked, so
/// legacy bad rates on mainnet pass. Gated by fixCleanup3_2_0.
#[derive(Default)]
pub struct ValidBookDirectory {
    bad_book_directory: Option<Hash256>,
    /// rippled's `hash_set<uint256>`; kept in visit order so the first missing root reported is stable.
    root_indexes: Vec<Hash256>,
}

impl Invariant for ValidBookDirectory {
    const NAME: &'static str = "ValidBookDirectory";
    const ABOUT: &'static str = "new order-book pages have right rate and root";

    fn visit(&mut self, c: &Change<'_>) {
        if self.bad_book_directory.is_some() || c.is_delete {
            return;
        }
        let Some(after) = c.after else { return };
        if entry_type(after) != Some("DirectoryNode") {
            return;
        }
        let root_index = h256_or_zero(after, "RootIndex");
        if c.before.is_some_and(|b| h256_or_zero(b, "RootIndex") == root_index) {
            return;
        }
        if *c.key == root_index {
            if bad_exchange_rate(after, c.key) {
                self.bad_book_directory = Some(*c.key);
            }
            return;
        }
        if !self.root_indexes.contains(&root_index) {
            self.root_indexes.push(root_index);
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        if !cx.view.enabled("fixCleanup3_2_0") {
            return Ok(());
        }
        if let Some(k) = self.bad_book_directory {
            return Err(format!("book directory {} exchange rate does not match directory quality", short(&k)));
        }
        for root in &self.root_indexes {
            // view.read(Keylet(ltDIR_NODE, rootIndex)): a typed read.
            if !cx.view.read(root).is_some_and(|v| entry_type(&v) == Some("DirectoryNode")) {
                return Err(format!("book directory root {} missing", short(root)));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ValidPermissionedDEX
// ---------------------------------------------------------------------------

/// `lsfHybrid` on an Offer.
const LSF_HYBRID: u32 = 0x0004_0000;

/// rippled `ValidPermissionedDEX` (PermissionedDEXInvariant.cpp:21-124): after a successful Payment or OfferCreate,
/// a hybrid offer the OfferCreate touched has a DomainID and exactly one AdditionalBooks entry; a domain
/// transaction's domain exists, and it touched no other domain's offers or book pages and no open-book offer.
/// fixCleanup3_1_3 adds the empty-AdditionalBooks case; fixCleanup3_2_0 stops counting deleted open-book offers;
/// fixCleanup3_4_0 stops counting deleted objects of other domains.
#[derive(Default)]
pub struct ValidPermissionedDEX {
    regular_offers_old: bool,
    regular_offers: bool,
    bad_hybrids_old: bool,
    bad_hybrids: bool,
    domains_old: Vec<Hash256>,
    domains: Vec<Hash256>,
}

impl ValidPermissionedDEX {
    fn track_domain(&mut self, domain: Hash256, is_delete: bool) {
        if !self.domains_old.contains(&domain) {
            self.domains_old.push(domain);
        }
        if !is_delete && !self.domains.contains(&domain) {
            self.domains.push(domain);
        }
    }
}

impl Invariant for ValidPermissionedDEX {
    const NAME: &'static str = "ValidPermissionedDEX";
    const ABOUT: &'static str = "domain trades stay inside their own domain";

    fn visit(&mut self, c: &Change<'_>) {
        // rippled returns early on a null `after` post-fixCleanup3_4_0; before it every branch needs `after`
        // too, so the two are the same here (and the runner always passes an `after`).
        let Some(after) = c.after else { return };
        match entry_type(after) {
            Some("DirectoryNode") => {
                if after.get("DomainID").is_some() {
                    self.track_domain(h256_or_zero(after, "DomainID"), c.is_delete);
                }
            }
            Some("Offer") => {
                let domain = after.get("DomainID").is_some();
                if domain {
                    self.track_domain(h256_or_zero(after, "DomainID"), c.is_delete);
                } else {
                    self.regular_offers_old = true;
                    if !c.is_delete {
                        self.regular_offers = true;
                    }
                }
                if flags(after) & LSF_HYBRID != 0 {
                    let books = after.get("AdditionalBooks").map(|b| b.as_array().map_or(0, |a| a.len()));
                    // pre-fixCleanup3_1_3: no domain, no AdditionalBooks, or more than one entry.
                    if !domain || books.is_none_or(|n| n > 1) {
                        self.bad_hybrids_old = true;
                    }
                    // post-fixCleanup3_1_3: also an empty AdditionalBooks.
                    if !domain || books != Some(1) {
                        self.bad_hybrids = true;
                    }
                }
            }
            _ => {}
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let ty = cx.tx.tx_type.as_str();
        if (ty != "Payment" && ty != "OfferCreate") || !cx.is_tes() {
            return Ok(());
        }
        let malformed = if cx.view.enabled("fixCleanup3_1_3") { self.bad_hybrids } else { self.bad_hybrids_old };
        if ty == "OfferCreate" && malformed {
            return Err("hybrid offer is malformed: needs a DomainID and exactly one AdditionalBooks entry".into());
        }

        if cx.tx.fields.get("DomainID").is_none() {
            return Ok(());
        }
        let domain = h256_or_zero(&cx.tx.fields, "DomainID");
        // view.exists(keylet::permissionedDomain(domain)): presence of the key.
        if cx.view.read(&domain).is_none() {
            return Err(format!("domain {} doesn't exist", short(&domain)));
        }

        let domains = if cx.view.enabled("fixCleanup3_4_0") { &self.domains } else { &self.domains_old };
        if let Some(d) = domains.iter().find(|d| **d != domain) {
            return Err(format!("transaction in domain {} consumed wrong domain {}", short(&domain), short(d)));
        }

        let regular = if cx.view.enabled("fixCleanup3_2_0") { self.regular_offers } else { self.regular_offers_old };
        if regular {
            return Err(format!("domain {} transaction affected regular offers", short(&domain)));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ValidPermissionedDomain
// ---------------------------------------------------------------------------

/// `kMaxPermissionedDomainCredentialsArraySize` (Protocol.h:286).
const MAX_DOMAIN_CREDENTIALS: usize = 10;

#[derive(Debug, Clone, Copy)]
struct SleStatus {
    credentials_size: usize,
    is_sorted: bool,
    is_unique: bool,
    is_delete: bool,
}

/// One AcceptedCredentials entry's (Issuer, CredentialType bytes); None parts read as empty, as an absent field.
fn credential_of(entry: &Value) -> ([u8; 20], Vec<u8>) {
    let inner = entry.get("Credential").unwrap_or(entry);
    let issuer = account(inner, "Issuer").unwrap_or([0; 20]);
    let ctype = inner
        .get("CredentialType")
        .and_then(|v| v.as_str())
        .and_then(|s| hex::decode(s).ok())
        .unwrap_or_default();
    (issuer, ctype)
}

/// rippled `ValidPermissionedDomain` (PermissionedDomainInvariant.cpp:23-174): a domain a transaction leaves holds
/// 1-10 accepted credentials, unique and sorted. Under fixCleanup3_1_3 also: only a successful
/// PermissionedDomainSet (one domain, not deleted) or PermissionedDomainDelete (one domain, deleted) may touch one.
#[derive(Default)]
pub struct ValidPermissionedDomain {
    sle_status: Vec<SleStatus>,
}

/// The finalize `check` lambda (:69-100).
fn check_domain(s: &SleStatus) -> Result<(), String> {
    if s.credentials_size == 0 {
        return Err("permissioned domain with no rules (no accepted credentials)".into());
    }
    if s.credentials_size > MAX_DOMAIN_CREDENTIALS {
        return Err(format!("permissioned domain bad credentials size {}", s.credentials_size));
    }
    if !s.is_unique {
        return Err("permissioned domain credentials aren't unique".into());
    }
    if !s.is_sorted {
        return Err("permissioned domain credentials aren't sorted".into());
    }
    Ok(())
}

impl Invariant for ValidPermissionedDomain {
    const NAME: &'static str = "ValidPermissionedDomain";
    const ABOUT: &'static str = "permissioned domains keep a valid credential list";

    fn visit(&mut self, c: &Change<'_>) {
        if c.before.is_some_and(|b| entry_type(b) != Some("PermissionedDomain")) {
            return;
        }
        if c.after.is_some_and(|a| entry_type(a) != Some("PermissionedDomain")) {
            return;
        }
        let Some(after) = c.after else { return };
        let creds: Vec<([u8; 20], Vec<u8>)> = after
            .get("AcceptedCredentials")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().map(credential_of).collect())
            .unwrap_or_default();

        // credentials::makeSorted: a std::set of (issuer, type); empty when there is a duplicate.
        let mut sorted = creds.clone();
        sorted.sort();
        let has_dup = sorted.windows(2).any(|w| w[0] == w[1]);
        let is_unique = !sorted.is_empty() && !has_dup;
        let is_sorted = is_unique && sorted == creds;
        self.sle_status.push(SleStatus { credentials_size: creds.len(), is_sorted, is_unique, is_delete: c.is_delete });
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let ty = cx.tx.tx_type.as_str();
        if !cx.view.enabled("fixCleanup3_1_3") {
            if ty != "PermissionedDomainSet" || !cx.is_tes() || self.sle_status.is_empty() {
                return Ok(());
            }
            return check_domain(&self.sle_status[0]);
        }

        if !cx.is_tes() {
            if self.sle_status.is_empty() {
                return Ok(());
            }
            return Err(format!(
                "{} permissioned domain object(s) changed by a failed transaction ({})",
                self.sle_status.len(),
                cx.result
            ));
        }
        if self.sle_status.len() > 1 {
            return Err(format!(
                "transaction affected more than 1 permissioned domain entry ({})",
                self.sle_status.len()
            ));
        }
        match ty {
            "PermissionedDomainSet" => {
                let Some(s) = self.sle_status.first() else {
                    return Err("no domain objects affected by PermissionedDomainSet".into());
                };
                if s.is_delete {
                    return Err("domain object deleted by PermissionedDomainSet".into());
                }
                check_domain(s)
            }
            "PermissionedDomainDelete" => {
                let Some(s) = self.sle_status.first() else {
                    return Err("no domain objects affected by PermissionedDomainDelete".into());
                };
                if !s.is_delete {
                    return Err("domain object modified, but not deleted by PermissionedDomainDelete".into());
                }
                Ok(())
            }
            _ => {
                if self.sle_status.is_empty() {
                    Ok(())
                } else {
                    Err(format!(
                        "{} domain object(s) affected by an unauthorized transaction {}",
                        self.sle_status.len(),
                        ty
                    ))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{put, run, state_with, tx, Touch};
    use super::*;
    use serde_json::json;

    // -- shared fixtures ---------------------------------------------------------------------------------------

    const G: [u8; 20] = [0x10; 20]; // issuer, the LOW side of its lines with A1/A2
    const A1: [u8; 20] = [0x20; 20];
    const A2: [u8; 20] = [0x30; 20];
    const GH: [u8; 20] = [0xF0; 20]; // an issuer on the HIGH side of its lines

    fn usd() -> [u8; 20] {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(b"USD");
        c
    }

    fn root(a: &[u8; 20], flags: u32) -> Value {
        json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(a), "Balance": "1000000000",
               "Flags": flags, "OwnerCount": 1, "Sequence": 5})
    }

    fn line_cur(x: &[u8; 20], y: &[u8; 20], cur: &str, balance: &str, flags: u32) -> Value {
        let (lo, hi) = if x < y { (x, y) } else { (y, x) };
        json!({
            "LedgerEntryType": "RippleState", "Flags": flags,
            "Balance": {"currency": cur, "issuer": "0000000000000000000000000000000000000001", "value": balance},
            "LowLimit": {"currency": cur, "issuer": hex::encode(lo), "value": "0"},
            "HighLimit": {"currency": cur, "issuer": hex::encode(hi), "value": "10000"},
            "LowNode": "0", "HighNode": "0",
            "PreviousTxnID": "AA".repeat(32), "PreviousTxnLgrSeq": 99
        })
    }

    fn line(x: &[u8; 20], y: &[u8; 20], balance: &str, flags: u32) -> Value {
        line_cur(x, y, "USD", balance, flags)
    }

    fn lkey(x: &[u8; 20], y: &[u8; 20]) -> Hash256 {
        keylet::ripple_state_key(x, y, &usd())
    }

    fn modify(k: Hash256, before: Value, after: Value) -> Touch {
        (k, Some(before), Some(after), false)
    }

    fn create(k: Hash256, after: Value) -> Touch {
        (k, None, Some(after), false)
    }

    fn delete(k: Hash256, v: Value) -> Touch {
        (k, Some(v.clone()), Some(v), true)
    }

    fn txn(ty: &str) -> crate::ledger::transactor::TxFields {
        tx(json!({"TransactionType": ty, "Account": hex::encode(A1), "Fee": "12", "Sequence": 5}))
    }

    /// A ledger with DeepFreeze (and the named extras) and G's root (with `g_flags`).
    fn freeze_state(extra: &[&str], g_flags: u32) -> crate::ledger::state::LedgerState {
        let mut names = vec!["DeepFreeze"];
        names.extend_from_slice(extra);
        let mut s = state_with(&names);
        put(&mut s, keylet::account_root_key(&G), &root(&G, g_flags));
        put(&mut s, keylet::account_root_key(&GH), &root(&GH, g_flags));
        put(&mut s, keylet::account_root_key(&A1), &root(&A1, 0));
        put(&mut s, keylet::account_root_key(&A2), &root(&A2, 0));
        s
    }

    /// G is low on A1's and A2's lines, so a holder's balance is negative. A1 pays `amt` to A2 through G.
    fn a1_pays_a2(a1_flags: u32, a2_flags: u32) -> Vec<Touch> {
        vec![
            modify(lkey(&G, &A1), line(&G, &A1, "-1000", a1_flags), line(&G, &A1, "-900", a1_flags)),
            modify(lkey(&G, &A2), line(&G, &A2, "-1000", a2_flags), line(&G, &A2, "-1100", a2_flags)),
        ]
    }

    fn a2_pays_a1(a1_flags: u32, a2_flags: u32) -> Vec<Touch> {
        vec![
            modify(lkey(&G, &A1), line(&G, &A1, "-1000", a1_flags), line(&G, &A1, "-1100", a1_flags)),
            modify(lkey(&G, &A2), line(&G, &A2, "-1000", a2_flags), line(&G, &A2, "-900", a2_flags)),
        ]
    }

    // G (low) freezing a high holder sets lsfLowFreeze / lsfLowDeepFreeze.
    const G_FROZE: u32 = LSF_LOW_FREEZE;
    const G_DEEP: u32 = LSF_LOW_FREEZE | LSF_LOW_DEEP_FREEZE;

    // -- TransfersNotFrozen ------------------------------------------------------------------------------------

    #[test]
    fn decimal_compare_is_exact() {
        let d = |s: &str| Dec::parse(s).unwrap();
        assert_eq!(d("1000").cmp(&d("1e3")), std::cmp::Ordering::Equal);
        assert_eq!(d("0.000").signum(), 0);
        assert_eq!(d("-0").signum(), 0);
        assert!(d("-900").cmp(&d("-1000")).is_gt());
        assert!(d("1234567890123456e80").cmp(&d("1234567890123457e79")).is_gt());
        assert!(d("1.000000000000001").cmp(&d("1")).is_gt());
        assert!(d("-1e-96").cmp(&d("0")).is_lt());
        assert!(Dec::parse("abc").is_none());
    }

    #[test]
    fn decimal_subtraction_is_exact() {
        let d = |s: &str| Dec::parse(s).unwrap();
        assert_eq!(d("-900").sub(&d("-1000")), Some(d("100")));
        assert_eq!(d("1").sub(&d("1.5")), Some(d("-0.5")));
        assert_eq!(d("-2e-80").sub(&d("3e-81")), Some(d("-2.3e-80")));
        assert_eq!(d("0").sub(&d("7")), Some(d("-7")));
        assert_eq!(d("1234567890123456e-96").sub(&d("1234567890123455e-96")), Some(d("1e-96")));
    }

    /// A1 (frozen) sends a dust amount `delta` to A2: A1's line goes from -b1 to -(b1 - delta) etc.
    fn dust_transfer(a1_before: &str, a1_after: &str, a2_before: &str, a2_after: &str) -> Vec<Touch> {
        vec![
            modify(lkey(&G, &A1), line(&G, &A1, a1_before, G_FROZE), line(&G, &A1, a1_after, G_FROZE)),
            modify(lkey(&G, &A2), line(&G, &A2, a2_before, 0), line(&G, &A2, a2_after, 0)),
        ]
    }

    #[test]
    fn a_difference_below_iou_amounts_minimum_is_no_change() {
        let s = freeze_state(&[], 0);
        // Just under: |d| = 999999999999999e-96 (< 1e-81): IOUAmount's exponent would be -97, so zero.
        let under = dust_transfer(
            "-1999999999999999e-96",
            "-1000000000000000e-96",
            "-1000000000000000e-96",
            "-1999999999999999e-96",
        );
        assert_eq!(run::<TransfersNotFrozen>(&s, &under, &txn("Payment"), "tesSUCCESS", 12), Ok(()));
        // The smallest step between two dust balances, 1e-96: no change.
        let tiny = dust_transfer(
            "-1234567890123456e-96",
            "-1234567890123455e-96",
            "-1234567890123455e-96",
            "-1234567890123456e-96",
        );
        assert_eq!(run::<TransfersNotFrozen>(&s, &tiny, &txn("Payment"), "tesSUCCESS", 12), Ok(()));
        // Exactly at the minimum, |d| = 1e-81 = 1000000000000000e-96: a change, and A1 is frozen.
        let at = dust_transfer(
            "-2000000000000000e-96",
            "-1000000000000000e-96",
            "-1000000000000000e-96",
            "-2000000000000000e-96",
        );
        assert!(run::<TransfersNotFrozen>(&s, &at, &txn("Payment"), "tesSUCCESS", 12).is_err());
        // Just over: |d| = 1000000000000001e-96.
        let over = dust_transfer(
            "-2000000000000001e-96",
            "-1000000000000000e-96",
            "-1000000000000000e-96",
            "-2000000000000001e-96",
        );
        assert!(run::<TransfersNotFrozen>(&s, &over, &txn("Payment"), "tesSUCCESS", 12).is_err());
    }

    #[test]
    fn a_payment_through_unfrozen_lines_passes() {
        let s = freeze_state(&[], 0);
        assert_eq!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(0, 0), &txn("Payment"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn an_offer_crossing_with_a_new_line_passes() {
        // GH is HIGH on its lines, so holders' balances are positive. A1 sells 50 USD to A2, whose line is new.
        let s = freeze_state(&[], 0);
        let touches = vec![
            modify(lkey(&GH, &A1), line(&GH, &A1, "200", 0), line(&GH, &A1, "150", 0)),
            create(lkey(&GH, &A2), line(&GH, &A2, "50", 0)),
            modify(keylet::account_root_key(&A1), root(&A1, 0), root(&A1, 0)),
        ];
        assert_eq!(run::<TransfersNotFrozen>(&s, &touches, &txn("OfferCreate"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_frozen_holder_cannot_send() {
        let s = freeze_state(&[], 0);
        let e = run::<TransfersNotFrozen>(&s, &a1_pays_a2(G_FROZE, 0), &txn("Payment"), "tesSUCCESS", 12).unwrap_err();
        assert!(e.contains("frozen funds moved"), "{e}");
    }

    #[test]
    fn a_frozen_holder_with_g_high_cannot_send() {
        // The mirror orientation: GH high, freeze flag lsfHighFreeze.
        let s = freeze_state(&[], 0);
        let touches = vec![
            modify(lkey(&GH, &A1), line(&GH, &A1, "200", LSF_HIGH_FREEZE), line(&GH, &A1, "150", LSF_HIGH_FREEZE)),
            modify(lkey(&GH, &A2), line(&GH, &A2, "0", 0), line(&GH, &A2, "50", 0)),
        ];
        assert!(run::<TransfersNotFrozen>(&s, &touches, &txn("Payment"), "tesSUCCESS", 12).is_err());
        // The holder's own freeze of the issuer (the holder side's flag) doesn't stop sending.
        let touches = vec![
            modify(lkey(&GH, &A1), line(&GH, &A1, "200", LSF_LOW_FREEZE), line(&GH, &A1, "150", LSF_LOW_FREEZE)),
            modify(lkey(&GH, &A2), line(&GH, &A2, "0", 0), line(&GH, &A2, "50", 0)),
        ];
        assert_eq!(run::<TransfersNotFrozen>(&s, &touches, &txn("Payment"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_deep_frozen_receiver_with_the_issuer_high_fails() {
        // GH is HIGH on its lines; GH deep-froze A1 (lsfHighFreeze | lsfHighDeepFreeze). A2 pays A1.
        let s = freeze_state(&[], 0);
        let deep = LSF_HIGH_FREEZE | LSF_HIGH_DEEP_FREEZE;
        let touches = vec![
            modify(lkey(&GH, &A2), line(&GH, &A2, "200", 0), line(&GH, &A2, "150", 0)),
            modify(lkey(&GH, &A1), line(&GH, &A1, "100", deep), line(&GH, &A1, "150", deep)),
        ];
        let e = run::<TransfersNotFrozen>(&s, &touches, &txn("Payment"), "tesSUCCESS", 12).unwrap_err();
        assert!(e.contains("deep freeze") && e.contains("received"), "{e}");
        // Only a plain freeze by GH: receiving is allowed.
        let touches = vec![
            modify(lkey(&GH, &A2), line(&GH, &A2, "200", 0), line(&GH, &A2, "150", 0)),
            modify(lkey(&GH, &A1), line(&GH, &A1, "100", LSF_HIGH_FREEZE), line(&GH, &A1, "150", LSF_HIGH_FREEZE)),
        ];
        assert_eq!(run::<TransfersNotFrozen>(&s, &touches, &txn("Payment"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_frozen_holder_can_still_receive() {
        let s = freeze_state(&[], 0);
        assert_eq!(run::<TransfersNotFrozen>(&s, &a2_pays_a1(G_FROZE, 0), &txn("Payment"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_deep_frozen_holder_can_neither_send_nor_receive() {
        let s = freeze_state(&[], 0);
        assert!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(G_DEEP, 0), &txn("Payment"), "tesSUCCESS", 12).is_err());
        assert!(run::<TransfersNotFrozen>(&s, &a2_pays_a1(G_DEEP, 0), &txn("Payment"), "tesSUCCESS", 12).is_err());
    }

    #[test]
    fn without_deep_freeze_a_frozen_transfer_is_not_enforced() {
        let s = state_with(&[]);
        assert_eq!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(G_DEEP, 0), &txn("Payment"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn the_issuer_may_issue_to_and_redeem_from_a_frozen_holder() {
        let s = freeze_state(&[], LSF_GLOBAL_FREEZE);
        let issue = vec![modify(lkey(&G, &A1), line(&G, &A1, "-1000", G_DEEP), line(&G, &A1, "-1100", G_DEEP))];
        assert_eq!(run::<TransfersNotFrozen>(&s, &issue, &txn("Payment"), "tesSUCCESS", 12), Ok(()));
        let redeem = vec![modify(lkey(&G, &A1), line(&G, &A1, "-1000", G_DEEP), line(&G, &A1, "-900", G_DEEP))];
        assert_eq!(run::<TransfersNotFrozen>(&s, &redeem, &txn("Payment"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_global_freeze_stops_holder_to_holder_transfers() {
        // The issuer's root read from the ledger.
        let s = freeze_state(&[], LSF_GLOBAL_FREEZE);
        let e = run::<TransfersNotFrozen>(&s, &a1_pays_a2(0, 0), &txn("Payment"), "tesSUCCESS", 12).unwrap_err();
        assert!(e.contains("global freeze"), "{e}");
        // The issuer's root touched by the transaction is the one read (findIssuer's possibleIssuers_).
        let s = freeze_state(&[], 0);
        let mut touches = a1_pays_a2(0, 0);
        touches.push(modify(keylet::account_root_key(&G), root(&G, 0), root(&G, LSF_GLOBAL_FREEZE)));
        assert!(run::<TransfersNotFrozen>(&s, &touches, &txn("Payment"), "tesSUCCESS", 12).is_err());
    }

    #[test]
    fn a_deleted_frozen_line_counts_as_emptied() {
        // A1's frozen line is deleted: its end balance counts as zero even though `after` still shows -1000.
        let s = freeze_state(&[], 0);
        let touches = vec![
            delete(lkey(&G, &A1), line(&G, &A1, "-1000", G_FROZE)),
            modify(lkey(&G, &A2), line(&G, &A2, "-1000", 0), line(&G, &A2, "-2000", 0)),
        ];
        assert!(run::<TransfersNotFrozen>(&s, &touches, &txn("Payment"), "tesSUCCESS", 12).is_err());
    }

    #[test]
    fn a_line_touched_without_a_balance_change_is_ignored() {
        let s = freeze_state(&[], LSF_GLOBAL_FREEZE);
        let touches = vec![
            modify(lkey(&G, &A1), line(&G, &A1, "-1000", G_DEEP), line(&G, &A1, "-1e3", G_DEEP)),
            modify(lkey(&G, &A2), line(&G, &A2, "-1000", 0), line(&G, &A2, "-1000.0", 0)),
        ];
        assert_eq!(run::<TransfersNotFrozen>(&s, &touches, &txn("TrustSet"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_missing_issuer_fails_only_when_enforced() {
        let mut s = state_with(&["DeepFreeze"]);
        put(&mut s, keylet::account_root_key(&A1), &root(&A1, 0));
        put(&mut s, keylet::account_root_key(&A2), &root(&A2, 0));
        let e = run::<TransfersNotFrozen>(&s, &a1_pays_a2(0, 0), &txn("Payment"), "tesSUCCESS", 12).unwrap_err();
        assert!(e.contains("not found"), "{e}");
        let s = state_with(&[]);
        assert_eq!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(0, 0), &txn("Payment"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn amm_clawback_overrides_freezes() {
        let s = freeze_state(&[], 0);
        assert_eq!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(G_DEEP, 0), &txn("AMMClawback"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn amm_clawback_on_a_frozen_amm_line_needs_fix_cleanup_3_4_0() {
        let amm = G_DEEP | LSF_AMM_NODE;
        let s = freeze_state(&[], 0);
        assert!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(amm, 0), &txn("AMMClawback"), "tesSUCCESS", 12).is_err());
        let s = freeze_state(&["fixCleanup3_4_0"], 0);
        assert_eq!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(amm, 0), &txn("AMMClawback"), "tesSUCCESS", 12), Ok(()));
        // Before the fix, a global freeze still lets AMMClawback through an AMM line.
        let s = freeze_state(&[], LSF_GLOBAL_FREEZE);
        assert_eq!(
            run::<TransfersNotFrozen>(&s, &a1_pays_a2(LSF_AMM_NODE, 0), &txn("AMMClawback"), "tesSUCCESS", 12),
            Ok(())
        );
    }

    /// G3 (~/xrpl-ops/port350/final-vs-rc1.md A-iv): A1, only a HOLDER of USD from G (G low, balance below zero)
    /// and from GH (GH high, balance above zero), has lsfGlobalFreeze on its own root. An offer crossing swaps its
    /// G.USD for GH.USD with A2. Grouped under A1, G receives and GH sends, so before rippled 3.5.0's
    /// fixCleanup3_5_0 A1's own global freeze fails the transaction (DeepFreeze enforces: tecINVARIANT_FAILED on
    /// mainnet today); with the fix A1 has no issuer leg in its group and is not judged (FreezeInvariant.cpp:221-226,
    /// :267-273).
    fn holder_only_swap() -> Vec<Touch> {
        vec![
            modify(lkey(&G, &A1), line(&G, &A1, "-1000", 0), line(&G, &A1, "-900", 0)),
            modify(lkey(&G, &A2), line(&G, &A2, "0", 0), line(&G, &A2, "-100", 0)),
            modify(lkey(&GH, &A1), line(&GH, &A1, "0", 0), line(&GH, &A1, "100", 0)),
            modify(lkey(&GH, &A2), line(&GH, &A2, "200", 0), line(&GH, &A2, "100", 0)),
        ]
    }

    #[test]
    fn g3_a_holder_only_account_with_global_freeze_fails_until_fix_cleanup_3_5_0() {
        for fix in [false, true] {
            let mut s = freeze_state(if fix { &["fixCleanup3_5_0"][..] } else { &[][..] }, 0);
            put(&mut s, keylet::account_root_key(&A1), &root(&A1, LSF_GLOBAL_FREEZE));
            let r = run::<TransfersNotFrozen>(&s, &holder_only_swap(), &txn("OfferCreate"), "tesSUCCESS", 12);
            if fix {
                assert_eq!(r, Ok(()), "fixCleanup3_5_0: a holder-only group is not judged");
            } else {
                let e = r.unwrap_err();
                assert!(e.contains("global freeze") && e.contains(&hex::encode_upper(A1)), "{e}");
            }
        }
        // Without DeepFreeze rippled only logs, with or without the fix.
        let mut s = state_with(&[]);
        for a in [G, GH, A2] {
            put(&mut s, keylet::account_root_key(&a), &root(&a, 0));
        }
        put(&mut s, keylet::account_root_key(&A1), &root(&A1, LSF_GLOBAL_FREEZE));
        assert_eq!(run::<TransfersNotFrozen>(&s, &holder_only_swap(), &txn("OfferCreate"), "tesSUCCESS", 12), Ok(()));
    }

    /// The holder-only account's touched root is the one read (possibleIssuers_), as before the fix.
    #[test]
    fn g3_the_holder_setting_global_freeze_in_the_same_transaction_counts() {
        let s = freeze_state(&[], 0);
        let mut touches = holder_only_swap();
        touches.push(modify(keylet::account_root_key(&A1), root(&A1, 0), root(&A1, LSF_GLOBAL_FREEZE)));
        assert!(run::<TransfersNotFrozen>(&s, &touches, &txn("OfferCreate"), "tesSUCCESS", 12).is_err());
        let s = freeze_state(&["fixCleanup3_5_0"], 0);
        assert_eq!(run::<TransfersNotFrozen>(&s, &touches, &txn("OfferCreate"), "tesSUCCESS", 12), Ok(()));
    }

    /// A group with one issuer leg keeps its holder lines (FreezeInvariant.cpp:203-212): A1 redeems 100 USD to G
    /// (G issues to A1) while G pays A2 100 out of its holding of A2's USD (G is a holder there). Under G both lines
    /// count, so G's global freeze still fails the transaction with the fix on.
    #[test]
    fn an_issuer_group_keeps_its_holder_lines_under_fix_cleanup_3_5_0() {
        let touches = vec![
            modify(lkey(&G, &A1), line(&G, &A1, "-1000", 0), line(&G, &A1, "-900", 0)),
            modify(lkey(&G, &A2), line(&G, &A2, "500", 0), line(&G, &A2, "400", 0)),
        ];
        for fix in [false, true] {
            let s = freeze_state(if fix { &["fixCleanup3_5_0"][..] } else { &[][..] }, LSF_GLOBAL_FREEZE);
            let e = run::<TransfersNotFrozen>(&s, &touches, &txn("Payment"), "tesSUCCESS", 12).unwrap_err();
            assert!(e.contains("global freeze"), "{e}");
        }
    }

    /// The ordinary holder-to-holder cases are issuer groups (G is below zero on both lines): unchanged by the fix.
    #[test]
    fn fix_cleanup_3_5_0_leaves_issuer_groups_judged() {
        let s = freeze_state(&["fixCleanup3_5_0"], LSF_GLOBAL_FREEZE);
        assert!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(0, 0), &txn("Payment"), "tesSUCCESS", 12).is_err());
        let s = freeze_state(&["fixCleanup3_5_0"], 0);
        assert!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(G_FROZE, 0), &txn("Payment"), "tesSUCCESS", 12).is_err());
        assert!(run::<TransfersNotFrozen>(&s, &a2_pays_a1(G_DEEP, 0), &txn("Payment"), "tesSUCCESS", 12).is_err());
        assert_eq!(run::<TransfersNotFrozen>(&s, &a2_pays_a1(G_FROZE, 0), &txn("Payment"), "tesSUCCESS", 12), Ok(()));
        // A line created (balance zero before) and one deleted (zero after) still tag their issuer side: G is below
        // zero on the other side of each.
        let touches = vec![
            delete(lkey(&G, &A1), line(&G, &A1, "-1000", G_FROZE)),
            create(lkey(&G, &A2), line(&G, &A2, "-1000", 0)),
        ];
        assert!(run::<TransfersNotFrozen>(&s, &touches, &txn("Payment"), "tesSUCCESS", 12).is_err());
    }

    /// A Loan -> LoanBroker -> Vault chain whose vault holds `asset`; broker pseudo-account A1, vault A2.
    fn loan_state(extra: &[&str], asset: Value) -> (crate::ledger::state::LedgerState, Hash256) {
        let mut s = freeze_state(extra, LSF_GLOBAL_FREEZE);
        let (loan, broker, vault) = (Hash256([0x41; 32]), Hash256([0x42; 32]), Hash256([0x43; 32]));
        put(&mut s, loan, &json!({"LedgerEntryType": "Loan", "LoanBrokerID": hex::encode(broker.0)}));
        put(&mut s, broker, &json!({"LedgerEntryType": "LoanBroker", "Account": hex::encode(A1), "VaultID": hex::encode(vault.0)}));
        put(&mut s, vault, &json!({"LedgerEntryType": "Vault", "Account": hex::encode(A2), "Asset": asset}));
        (s, loan)
    }

    fn loan_default(loan: &Hash256, flags: u32) -> crate::ledger::transactor::TxFields {
        tx(json!({"TransactionType": "LoanManage", "Account": hex::encode(A1), "Fee": "12", "Sequence": 5,
                  "Flags": flags, "LoanID": hex::encode(loan.0)}))
    }

    #[test]
    fn a_loan_default_moves_the_vault_asset_through_a_frozen_issuer_under_fix_cleanup_3_4_0() {
        let usd_g = json!({"currency": "USD", "issuer": hex::encode(G)});
        let (s, loan) = loan_state(&["fixCleanup3_4_0"], usd_g.clone());
        assert_eq!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(0, 0), &loan_default(&loan, TF_LOAN_DEFAULT), "tesSUCCESS", 12), Ok(()));
        // Not a default (no tfLoanDefault): blocked.
        assert!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(0, 0), &loan_default(&loan, 0x0002_0000), "tesSUCCESS", 12).is_err());
        // Without the fix: blocked.
        let (s, loan) = loan_state(&[], usd_g);
        assert!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(0, 0), &loan_default(&loan, TF_LOAN_DEFAULT), "tesSUCCESS", 12).is_err());
        // A vault holding an MPT: no issue currency, so no trust-line exemption.
        let mut mptid = vec![0u8, 0, 0, 7];
        mptid.extend_from_slice(&G);
        let (s, loan) = loan_state(&["fixCleanup3_4_0"], json!({"mpt_issuance_id": hex::encode_upper(&mptid)}));
        assert!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(0, 0), &loan_default(&loan, TF_LOAN_DEFAULT), "tesSUCCESS", 12).is_err());
        // A different currency from the vault's: blocked.
        let (s, loan) = loan_state(&["fixCleanup3_4_0"], json!({"currency": "EUR", "issuer": hex::encode(G)}));
        assert!(run::<TransfersNotFrozen>(&s, &a1_pays_a2(0, 0), &loan_default(&loan, TF_LOAN_DEFAULT), "tesSUCCESS", 12).is_err());
    }

    // -- ValidBookDirectory ------------------------------------------------------------------------------------

    const RATE_ONE: u64 = 0x5510_38D7_EA4C_6800; // STAmount::kURateOne (1e15 x 10^-15)

    fn book_root_key(quality: u64) -> Hash256 {
        let base = keylet::book_base(&[0; 20], &usd(), &[0; 20], &A1);
        keylet::book_dir_key(&base, quality)
    }

    fn root_page(k: &Hash256, rate: Option<u64>) -> Value {
        let mut v = json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "RootIndex": hex::encode_upper(k.0),
                           "Indexes": ["01".repeat(32)],
                           "TakerPaysCurrency": "00".repeat(20), "TakerPaysIssuer": "00".repeat(20),
                           "TakerGetsCurrency": hex::encode(usd()), "TakerGetsIssuer": hex::encode(A1)});
        if let Some(r) = rate {
            v["ExchangeRate"] = json!(format!("{r:016x}"));
        }
        v
    }

    fn child_page(root: &Hash256) -> (Hash256, Value) {
        (
            keylet::dir_page_key(root, 1),
            json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "RootIndex": hex::encode(root.0),
                   "Indexes": ["02".repeat(32)]}),
        )
    }

    fn offer_create() -> crate::ledger::transactor::TxFields {
        txn("OfferCreate")
    }

    #[test]
    fn a_new_book_root_with_its_rate_passes() {
        let s = state_with(&["fixCleanup3_2_0"]);
        let k = book_root_key(RATE_ONE);
        let touches = vec![create(k, root_page(&k, Some(RATE_ONE)))];
        assert_eq!(run::<ValidBookDirectory>(&s, &touches, &offer_create(), "tesSUCCESS", 12), Ok(()));
        // The rate spelled upper-case, as the binary codec writes it, or as a number.
        let mut p = root_page(&k, None);
        p["ExchangeRate"] = json!(format!("{RATE_ONE:016X}"));
        assert_eq!(run::<ValidBookDirectory>(&s, &[create(k, p.clone())], &offer_create(), "tesSUCCESS", 12), Ok(()));
        p["ExchangeRate"] = json!(RATE_ONE);
        assert_eq!(run::<ValidBookDirectory>(&s, &[create(k, p)], &offer_create(), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_new_book_root_with_a_wrong_or_missing_rate_fails() {
        let s = state_with(&["fixCleanup3_2_0"]);
        let k = book_root_key(RATE_ONE);
        let e = run::<ValidBookDirectory>(&s, &[create(k, root_page(&k, Some(RATE_ONE + 1)))], &offer_create(), "tesSUCCESS", 12)
            .unwrap_err();
        assert!(e.contains("exchange rate does not match"), "{e}");
        assert!(run::<ValidBookDirectory>(&s, &[create(k, root_page(&k, None))], &offer_create(), "tesSUCCESS", 12).is_err());
    }

    #[test]
    fn without_fix_cleanup_3_2_0_book_directories_are_not_checked() {
        let s = state_with(&[]);
        let k = book_root_key(RATE_ONE);
        assert_eq!(run::<ValidBookDirectory>(&s, &[create(k, root_page(&k, Some(RATE_ONE + 1)))], &offer_create(), "tesSUCCESS", 12), Ok(()));
        let (ck, cp) = child_page(&k);
        assert_eq!(run::<ValidBookDirectory>(&s, &[create(ck, cp)], &offer_create(), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_new_owner_directory_passes() {
        let s = state_with(&["fixCleanup3_2_0"]);
        let k = keylet::owner_dir_key(&A1);
        let page = json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "RootIndex": hex::encode(k.0),
                          "Owner": hex::encode(A1), "Indexes": ["03".repeat(32)]});
        assert_eq!(run::<ValidBookDirectory>(&s, &[create(k, page)], &txn("TrustSet"), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_new_child_page_needs_its_root() {
        let k = book_root_key(RATE_ONE);
        let (ck, cp) = child_page(&k);
        // Root missing.
        let s = state_with(&["fixCleanup3_2_0"]);
        let e = run::<ValidBookDirectory>(&s, &[create(ck, cp.clone())], &offer_create(), "tesSUCCESS", 12).unwrap_err();
        assert!(e.contains("root") && e.contains("missing"), "{e}");
        // Root in the ledger, even with a legacy bad rate: passes.
        let mut s = state_with(&["fixCleanup3_2_0"]);
        put(&mut s, k, &root_page(&k, Some(RATE_ONE + 1)));
        assert_eq!(run::<ValidBookDirectory>(&s, &[create(ck, cp.clone())], &offer_create(), "tesSUCCESS", 12), Ok(()));
        // Root modified (an overflow appends a page and updates the root's links) in the same transaction.
        let mut s = state_with(&["fixCleanup3_2_0"]);
        put(&mut s, k, &root_page(&k, Some(RATE_ONE)));
        let mut r2 = root_page(&k, Some(RATE_ONE));
        r2["IndexNext"] = json!(1);
        r2["IndexPrevious"] = json!(1);
        let touches = vec![modify(k, root_page(&k, Some(RATE_ONE)), r2), create(ck, cp.clone())];
        assert_eq!(run::<ValidBookDirectory>(&s, &touches, &offer_create(), "tesSUCCESS", 12), Ok(()));
        // The root key holds something other than a directory: the typed read misses.
        let mut s = state_with(&["fixCleanup3_2_0"]);
        put(&mut s, k, &json!({"LedgerEntryType": "Offer"}));
        assert!(run::<ValidBookDirectory>(&s, &[create(ck, cp)], &offer_create(), "tesSUCCESS", 12).is_err());
    }

    #[test]
    fn a_legacy_bad_root_is_ignored_when_modified_or_deleted() {
        let k = book_root_key(RATE_ONE);
        let bad = root_page(&k, Some(RATE_ONE + 1));
        let mut s = state_with(&["fixCleanup3_2_0"]);
        put(&mut s, k, &bad);
        let mut bad2 = bad.clone();
        bad2["Indexes"] = json!(["01".repeat(32), "04".repeat(32)]);
        assert_eq!(run::<ValidBookDirectory>(&s, &[modify(k, bad.clone(), bad2)], &offer_create(), "tesSUCCESS", 12), Ok(()));
        // RootIndex spelled in another case is the same root.
        let mut bad_lc = bad.clone();
        bad_lc["RootIndex"] = json!(hex::encode(k.0));
        assert_eq!(run::<ValidBookDirectory>(&s, &[modify(k, bad.clone(), bad_lc)], &offer_create(), "tesSUCCESS", 12), Ok(()));
        assert_eq!(run::<ValidBookDirectory>(&s, &[delete(k, bad)], &offer_create(), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_page_moved_to_a_missing_root_fails() {
        let k = book_root_key(RATE_ONE);
        let missing = book_root_key(RATE_ONE + 1);
        let (ck, cp) = child_page(&k);
        let mut moved = cp.clone();
        moved["RootIndex"] = json!(hex::encode(missing.0));
        let mut s = state_with(&["fixCleanup3_2_0"]);
        put(&mut s, k, &root_page(&k, Some(RATE_ONE)));
        let e = run::<ValidBookDirectory>(&s, &[modify(ck, cp, moved)], &offer_create(), "tesSUCCESS", 12).unwrap_err();
        assert!(e.contains("missing"), "{e}");
    }

    // -- ValidPermissionedDEX ----------------------------------------------------------------------------------

    fn pd_key(seq: u32) -> Hash256 {
        keylet::permissioned_domain_key(&A1, seq)
    }

    fn domain_obj(creds: Value) -> Value {
        json!({"LedgerEntryType": "PermissionedDomain", "Flags": 0, "Owner": hex::encode(A1), "Sequence": 3,
               "AcceptedCredentials": creds})
    }

    fn cred(issuer: &[u8; 20], ctype: &str) -> Value {
        json!({"Credential": {"Issuer": hex::encode(issuer), "CredentialType": ctype}})
    }

    fn good_creds() -> Value {
        json!([cred(&A1, "AB"), cred(&A1, "ABCD"), cred(&A2, "01")])
    }

    fn dex_state(extra: &[&str], domains: &[u32]) -> crate::ledger::state::LedgerState {
        let mut s = state_with(extra);
        for d in domains {
            put(&mut s, pd_key(*d), &domain_obj(good_creds()));
        }
        s
    }

    fn offer(domain: Option<&Hash256>, flags: u32, books: Option<usize>) -> Value {
        let mut v = json!({"LedgerEntryType": "Offer", "Account": hex::encode(A2), "Sequence": 10, "Flags": flags,
                           "TakerPays": {"currency": "USD", "issuer": hex::encode(A1), "value": "10"},
                           "TakerGets": "1000000", "BookDirectory": "00".repeat(32), "BookNode": "0", "OwnerNode": "0"});
        if let Some(d) = domain {
            v["DomainID"] = json!(hex::encode_upper(d.0));
        }
        if let Some(n) = books {
            let book = json!({"Book": {"BookDirectory": "00".repeat(32), "BookNode": "0"}});
            v["AdditionalBooks"] = Value::Array(vec![book; n]);
        }
        v
    }

    fn okey() -> Hash256 {
        keylet::offer_key(&A2, 10)
    }

    fn dex_tx(ty: &str, domain: Option<&Hash256>) -> crate::ledger::transactor::TxFields {
        let mut v = json!({"TransactionType": ty, "Account": hex::encode(A2), "Fee": "12", "Sequence": 10});
        if let Some(d) = domain {
            v["DomainID"] = json!(hex::encode_upper(d.0));
        }
        tx(v)
    }

    const ALL_DEX: &[&str] = &["fixCleanup3_1_3", "fixCleanup3_2_0", "fixCleanup3_4_0"];

    #[test]
    fn a_domain_offer_in_its_domain_passes() {
        let d = pd_key(1);
        for amend in [ALL_DEX, &[][..]] {
            let s = dex_state(amend, &[1]);
            let touches = vec![create(okey(), offer(Some(&d), 0, None))];
            assert_eq!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", Some(&d)), "tesSUCCESS", 12), Ok(()));
            let touches = vec![create(okey(), offer(Some(&d), LSF_HYBRID, Some(1)))];
            assert_eq!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", Some(&d)), "tesSUCCESS", 12), Ok(()));
        }
    }

    #[test]
    fn an_open_book_offer_create_passes() {
        let s = dex_state(ALL_DEX, &[]);
        let touches = vec![create(okey(), offer(None, 0, None))];
        assert_eq!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", None), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_domain_that_does_not_exist_fails() {
        let s = dex_state(ALL_DEX, &[]);
        let d = pd_key(1);
        let touches = vec![create(okey(), offer(None, 0, None))];
        let e = run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", Some(&d)), "tesSUCCESS", 12).unwrap_err();
        assert!(e.contains("doesn't exist"), "{e}");
    }

    #[test]
    fn only_successful_payments_and_offer_creates_are_checked() {
        let s = dex_state(ALL_DEX, &[]);
        let d = pd_key(1);
        let touches = vec![create(okey(), offer(None, LSF_HYBRID, None))];
        assert_eq!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", Some(&d)), "tecKILLED", 12), Ok(()));
        assert_eq!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCancel", Some(&d)), "tesSUCCESS", 12), Ok(()));
        // A malformed hybrid only fails an OfferCreate.
        assert_eq!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("Payment", None), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_malformed_hybrid_offer_fails() {
        let d = pd_key(1);
        for amend in [ALL_DEX, &[][..]] {
            let s = dex_state(amend, &[1]);
            for o in [offer(None, LSF_HYBRID, Some(1)), offer(Some(&d), LSF_HYBRID, Some(2)), offer(Some(&d), LSF_HYBRID, None)] {
                let e = run::<ValidPermissionedDEX>(&s, &[create(okey(), o)], &dex_tx("OfferCreate", None), "tesSUCCESS", 12)
                    .unwrap_err();
                assert!(e.contains("hybrid offer is malformed"), "{e}");
            }
        }
    }

    #[test]
    fn an_empty_additional_books_fails_only_under_fix_cleanup_3_1_3() {
        let d = pd_key(1);
        let touches = vec![create(okey(), offer(Some(&d), LSF_HYBRID, Some(0)))];
        let s = dex_state(&["fixCleanup3_1_3"], &[1]);
        assert!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", None), "tesSUCCESS", 12).is_err());
        let s = dex_state(&[], &[1]);
        assert_eq!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", None), "tesSUCCESS", 12), Ok(()));
    }

    #[test]
    fn a_domain_transaction_consuming_another_domain_fails() {
        let (d1, d2) = (pd_key(1), pd_key(2));
        let s = dex_state(ALL_DEX, &[1, 2]);
        let touches = vec![create(okey(), offer(Some(&d1), 0, None))];
        let e = run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", Some(&d2)), "tesSUCCESS", 12).unwrap_err();
        assert!(e.contains("consumed wrong domain"), "{e}");
        // Through a book page of the other domain.
        let page = json!({"LedgerEntryType": "DirectoryNode", "RootIndex": "00".repeat(32), "DomainID": hex::encode(d1.0)});
        let touches = vec![create(Hash256([9; 32]), page)];
        assert!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("Payment", Some(&d2)), "tesSUCCESS", 12).is_err());
    }

    #[test]
    fn a_deleted_offer_of_another_domain_counts_only_before_fix_cleanup_3_4_0() {
        // testPermissionedDEXDeletedOfferFallback.
        let (d1, d2) = (pd_key(1), pd_key(2));
        let touches = vec![delete(okey(), offer(Some(&d1), 0, None))];
        let s = dex_state(&["fixCleanup3_1_3", "fixCleanup3_2_0"], &[1, 2]);
        assert!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", Some(&d2)), "tesSUCCESS", 12).is_err());
        let s = dex_state(ALL_DEX, &[1, 2]);
        assert_eq!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", Some(&d2)), "tesSUCCESS", 12), Ok(()));
        let touches = vec![create(okey(), offer(Some(&d1), 0, None))];
        assert!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", Some(&d2)), "tesSUCCESS", 12).is_err());
    }

    #[test]
    fn a_domain_transaction_touching_open_book_offers_fails() {
        let d = pd_key(1);
        let s = dex_state(ALL_DEX, &[1]);
        let touches = vec![create(okey(), offer(None, 0, None))];
        let e = run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("OfferCreate", Some(&d)), "tesSUCCESS", 12).unwrap_err();
        assert!(e.contains("regular offers"), "{e}");
    }

    #[test]
    fn a_deleted_open_book_offer_counts_only_before_fix_cleanup_3_2_0() {
        let d = pd_key(1);
        let touches = vec![delete(okey(), offer(None, 0, None))];
        let s = dex_state(&["fixCleanup3_1_3"], &[1]);
        assert!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("Payment", Some(&d)), "tesSUCCESS", 12).is_err());
        let s = dex_state(&["fixCleanup3_1_3", "fixCleanup3_2_0"], &[1]);
        assert_eq!(run::<ValidPermissionedDEX>(&s, &touches, &dex_tx("Payment", Some(&d)), "tesSUCCESS", 12), Ok(()));
    }

    // -- ValidPermissionedDomain -------------------------------------------------------------------------------

    fn pd_run(amend: &[&str], touches: &[Touch], ty: &str, result: &str) -> Result<(), String> {
        let s = state_with(amend);
        run::<ValidPermissionedDomain>(&s, touches, &txn(ty), result, 12)
    }

    const FIX: &[&str] = &["fixCleanup3_1_3"];

    #[test]
    fn a_good_domain_set_and_delete_pass() {
        for amend in [FIX, &[][..]] {
            let k = pd_key(1);
            assert_eq!(pd_run(amend, &[create(k, domain_obj(good_creds()))], "PermissionedDomainSet", "tesSUCCESS"), Ok(()));
            assert_eq!(
                pd_run(amend, &[modify(k, domain_obj(good_creds()), domain_obj(json!([cred(&A2, "01")])))], "PermissionedDomainSet", "tesSUCCESS"),
                Ok(())
            );
            assert_eq!(pd_run(amend, &[delete(k, domain_obj(good_creds()))], "PermissionedDomainDelete", "tesSUCCESS"), Ok(()));
            // Ordinary traffic touching no domain.
            assert_eq!(pd_run(amend, &[create(okey(), offer(None, 0, None))], "OfferCreate", "tesSUCCESS"), Ok(()));
            assert_eq!(pd_run(amend, &[], "Payment", "tecPATH_DRY"), Ok(()));
        }
    }

    #[test]
    fn a_bad_credential_list_fails_a_domain_set() {
        let k = pd_key(1);
        let too_many: Vec<Value> = (0..11).map(|i| cred(&A1, &format!("{i:02X}"))).collect();
        let cases = [
            (json!([]), "no rules"),
            (Value::Array(too_many), "bad credentials size 11"),
            (json!([cred(&A2, "01"), cred(&A1, "AB")]), "aren't sorted"),
            (json!([cred(&A1, "ABCD"), cred(&A1, "AB")]), "aren't sorted"),
            (json!([cred(&A1, "AB"), cred(&A1, "ab")]), "aren't unique"),
        ];
        for amend in [FIX, &[][..]] {
            for (creds, msg) in &cases {
                let e = pd_run(amend, &[create(k, domain_obj(creds.clone()))], "PermissionedDomainSet", "tesSUCCESS").unwrap_err();
                assert!(e.contains(*msg), "{e} (wanted {msg})");
            }
        }
    }

    #[test]
    fn domain_set_and_delete_must_touch_exactly_one_domain_under_the_fix() {
        let (k1, k2) = (pd_key(1), pd_key(2));
        let two = [create(k1, domain_obj(good_creds())), create(k2, domain_obj(good_creds()))];
        assert!(pd_run(FIX, &two, "PermissionedDomainSet", "tesSUCCESS").unwrap_err().contains("more than 1"));
        assert_eq!(pd_run(&[], &two, "PermissionedDomainSet", "tesSUCCESS"), Ok(()));
        let two_del = [delete(k1, domain_obj(good_creds())), delete(k2, domain_obj(good_creds()))];
        assert!(pd_run(FIX, &two_del, "PermissionedDomainDelete", "tesSUCCESS").is_err());
        assert_eq!(pd_run(&[], &two_del, "PermissionedDomainDelete", "tesSUCCESS"), Ok(()));

        assert!(pd_run(FIX, &[], "PermissionedDomainSet", "tesSUCCESS").unwrap_err().contains("no domain objects"));
        assert_eq!(pd_run(&[], &[], "PermissionedDomainSet", "tesSUCCESS"), Ok(()));
        assert!(pd_run(FIX, &[], "PermissionedDomainDelete", "tesSUCCESS").unwrap_err().contains("no domain objects"));
        assert_eq!(pd_run(&[], &[], "PermissionedDomainDelete", "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn set_must_not_delete_and_delete_must_delete_under_the_fix() {
        let k = pd_key(1);
        let del = [delete(k, domain_obj(good_creds()))];
        assert!(pd_run(FIX, &del, "PermissionedDomainSet", "tesSUCCESS").unwrap_err().contains("deleted by PermissionedDomainSet"));
        assert_eq!(pd_run(&[], &del, "PermissionedDomainSet", "tesSUCCESS"), Ok(()));
        let made = [create(k, domain_obj(good_creds()))];
        assert!(pd_run(FIX, &made, "PermissionedDomainDelete", "tesSUCCESS").unwrap_err().contains("not deleted"));
        assert_eq!(pd_run(&[], &made, "PermissionedDomainDelete", "tesSUCCESS"), Ok(()));
        // A delete doesn't judge the credential list.
        assert_eq!(pd_run(FIX, &[delete(k, domain_obj(json!([])))], "PermissionedDomainDelete", "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn other_transactions_and_failures_must_not_touch_a_domain_under_the_fix() {
        let made = [create(pd_key(1), domain_obj(good_creds()))];
        assert!(pd_run(FIX, &made, "Payment", "tesSUCCESS").unwrap_err().contains("unauthorized"));
        assert_eq!(pd_run(&[], &made, "Payment", "tesSUCCESS"), Ok(()));
        assert!(pd_run(FIX, &made, "PermissionedDomainSet", "tecNO_ENTRY").unwrap_err().contains("failed transaction"));
        assert_eq!(pd_run(&[], &made, "PermissionedDomainSet", "tecNO_ENTRY"), Ok(()));
        assert_eq!(pd_run(FIX, &[], "PermissionedDomainSet", "tecNO_ENTRY"), Ok(()));
    }
}
