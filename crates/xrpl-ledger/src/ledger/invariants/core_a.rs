//! Invariant checks ported from rippled 3.4.1 `src/libxrpl/tx/invariants/InvariantCheck.cpp` (first half):
//! TransactionFeeCheck, XRPNotCreated, XRPBalanceChecks, NoBadOffers, NoZeroEscrow, AccountRootsNotDeleted,
//! AccountRootsDeletedClean, LedgerEntryTypesMatch.
//!
//! Amount JSON as the engine writes it: XRP is a drops string, an IOU is `{currency, issuer, value}`, an MPT is
//! `{mpt_issuance_id, value}`. A required amount that is absent reads as rippled's default STAmount, XRP zero.
//! UInt64 MPT amounts (OutstandingAmount, LockedAmount, MPTAmount) are decimal strings, absent = 0.
//!
//! rippled's ApplyStateTable drops an object the transaction both created and erased, so `visitEntry` never sees
//! it; every check here skips such a change (`is_delete` with no `before`) the same way.

use std::cmp::Ordering;

use serde_json::Value;
use xrpl_core::types::Hash256;

#[allow(unused_imports)]
use super::util::*;
use super::{Change, Ctx, Invariant, View};
use crate::ledger::keylet;

/// `INITIAL_XRP` (SystemParameters.h): 100 billion XRP in drops.
const INITIAL_XRP: i128 = 100_000_000_000_000_000;
/// `kMaxMpTokenAmount` (Protocol.h).
const MAX_MPTOKEN_AMOUNT: i128 = 0x7FFF_FFFF_FFFF_FFFF;
/// `badCurrency()` (UintTypes.cpp): the ISO code "XRP" as a non-native currency, as rippled prints it.
const BAD_CURRENCY_HEX: &str = "0000000000000000000000005852500000000000";

/// Whether rippled's ApplyStateTable would visit this change: an object created and erased by the same
/// transaction is removed from the table (`ApplyStateTable::erase`, `Action::insert` case) and never visited.
fn visited(c: &Change<'_>) -> bool {
    !(c.is_delete && c.before.is_none())
}

fn key_hex(k: &Hash256) -> String {
    hex::encode_upper(k.0)
}

/// The sign of a decimal number string ("-1.5e3", "0.000", "12"). None when it is not a number.
fn decimal_sign(s: &str) -> Option<Ordering> {
    let s = s.trim();
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let mantissa = rest.split(|ch: char| ch == 'e' || ch == 'E').next().unwrap_or("");
    if mantissa.is_empty() || !mantissa.chars().all(|ch| ch.is_ascii_digit() || ch == '.') {
        return None;
    }
    if !mantissa.chars().any(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let nonzero = mantissa.chars().any(|ch| ('1'..='9').contains(&ch));
    Some(match (nonzero, neg) {
        (false, _) => Ordering::Equal,
        (true, true) => Ordering::Less,
        (true, false) => Ordering::Greater,
    })
}

/// An amount field as the checks need it.
#[derive(Debug, Clone, PartialEq)]
enum Amt {
    /// XRP, in drops.
    Xrp(i128),
    /// An issued currency: its currency code as written, and the value's sign.
    Iou { currency: String, sign: Ordering },
    /// An MPT amount (a signed integer here, so a corrupt negative shows).
    Mpt(i128),
    /// Something no amount parser reads; the checks treat it as rippled can't see it.
    Unreadable,
}

impl Amt {
    fn native(&self) -> bool {
        matches!(self, Amt::Xrp(_))
    }

    /// The amount's sign; None when unreadable.
    fn sign(&self) -> Option<Ordering> {
        match self {
            Amt::Xrp(d) | Amt::Mpt(d) => Some(d.cmp(&0)),
            Amt::Iou { sign, .. } => Some(*sign),
            Amt::Unreadable => None,
        }
    }
}

fn int_of(v: &Value) -> Option<i128> {
    match v {
        Value::String(s) => s.trim().parse::<i128>().ok(),
        Value::Number(n) => n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from)),
        _ => None,
    }
}

/// Read an STAmount field. Absent reads as rippled's default STAmount: XRP zero.
fn amount(obj: &Value, field: &str) -> Amt {
    let Some(v) = obj.get(field) else { return Amt::Xrp(0) };
    match v {
        Value::String(_) | Value::Number(_) => int_of(v).map(Amt::Xrp).unwrap_or(Amt::Unreadable),
        Value::Object(o) => {
            if o.contains_key("mpt_issuance_id") {
                return o.get("value").and_then(int_of).map(Amt::Mpt).unwrap_or(Amt::Unreadable);
            }
            let Some(currency) = o.get("currency").and_then(|c| c.as_str()) else { return Amt::Unreadable };
            let sign = match o.get("value") {
                Some(Value::String(s)) => decimal_sign(s),
                Some(Value::Number(n)) => n.as_f64().map(|f| f.partial_cmp(&0.0).unwrap_or(Ordering::Equal)),
                None => Some(Ordering::Equal),
                _ => None,
            };
            match sign {
                Some(sign) => Amt::Iou { currency: currency.to_string(), sign },
                None => Amt::Unreadable,
            }
        }
        _ => Amt::Unreadable,
    }
}

/// rippled `(*sle)[sfX].xrp().drops()`: the drops of an XRP amount field (absent = 0). Err when the field holds
/// something that is not XRP, where rippled's `STAmount::xrp()` throws ("Cannot return non-native STAmount as
/// XRPAmount") and the invariant run fails.
fn xrp_drops(obj: &Value, field: &str) -> Result<i128, ()> {
    match amount(obj, field) {
        Amt::Xrp(d) => Ok(d),
        _ => Err(()),
    }
}

/// A UInt64 MPT amount field (decimal string; absent = 0). A value that is no number reads as 0, as the
/// engine's own `dec_field` reads it.
fn u64_amount(obj: &Value, field: &str) -> i128 {
    obj.get(field).and_then(int_of).unwrap_or(0)
}

fn opt_u64_amount(obj: &Value, field: &str) -> Option<i128> {
    obj.get(field).map(|v| int_of(v).unwrap_or(0))
}

fn account_of(obj: &Value) -> Option<[u8; 20]> {
    crate::tx::offer::decode20(obj.get("Account")?.as_str()?)
}

/// rippled `view.read(keylet)` for a typed keylet: the object at `key` after the transaction, but only when it
/// is of `ty` (`Keylet::check`); `ty` None is `ltANY` (`keylet::unchecked`).
fn read_typed(view: &View<'_>, key: &Hash256, ty: Option<&str>) -> Option<Value> {
    let v = view.read(key)?;
    match ty {
        None => Some(v),
        Some(t) => (entry_type(&v) == Some(t)).then_some(v),
    }
}

/// rippled `view.succ(nftokenPageMin(acct).key, nftokenPageMax(acct).key.next())`: the first key after the
/// account's lowest possible NFT page, up to and including its highest. Every key in that range starts with the
/// 20 account bytes.
fn nft_page_succ(view: &View<'_>, acct: &[u8; 20]) -> Option<Hash256> {
    let min = keylet::nftoken_page_key(acct);
    let mut keys = view.base.state_map.keys_with_prefix(&acct[..]);
    for (k, v) in view.overlay.iter() {
        if k.0[..20] == acct[..] && v.is_some() {
            keys.push(*k);
        }
    }
    keys.retain(|k| !matches!(view.overlay.get(k), Some(None)));
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    keys.into_iter().find(|k| k.0 > min.0)
}

// ---------------------------------------------------------------------------------------------------------------

/// rippled `TransactionFeeCheck` (InvariantCheck.cpp:90-129): the fee charged is not negative, is below the whole
/// XRP supply, and is no more than the transaction's own `Fee` field.
#[derive(Default)]
pub struct TransactionFeeCheck;

impl Invariant for TransactionFeeCheck {
    const NAME: &'static str = "TransactionFeeCheck";
    const ABOUT: &'static str = "the fee charged is valid and no more than the tx offered";

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let fee = i128::from(cx.fee_drops);
        // fee.drops() < 0 cannot happen: the engine's fee is unsigned.
        if fee >= INITIAL_XRP {
            return Err(format!("fee paid exceeds system limit: {fee}"));
        }
        // tx.getFieldAmount(sfFee).xrp(): the engine reads Fee as a drops string; a numeric Fee is read too.
        let declared = match cx.tx.fields.get("Fee") {
            Some(Value::Number(n)) => n.as_u64().map(i128::from).unwrap_or(0),
            _ => i128::from(cx.tx.fee),
        };
        if fee > declared {
            return Err(format!("fee paid is {fee} exceeds fee specified in transaction ({declared})."));
        }
        Ok(())
    }
}

/// rippled `XRPNotCreated` (InvariantCheck.cpp:133-233): the XRP held by account roots, payment channels
/// (Amount - Balance), XRP escrows and sponsorships (FeeAmount) falls by exactly the fee charged. A deleted
/// channel, escrow or sponsorship counts only its `before`; a deleted account root counts its final Balance.
#[derive(Default)]
pub struct XRPNotCreated {
    drops: i128,
    /// Where rippled's `xrp()` would throw on a non-XRP amount, the first such field.
    not_xrp: Option<String>,
}

impl XRPNotCreated {
    fn take(&mut self, obj: &Value, field: &str, key: &Hash256) -> i128 {
        match xrp_drops(obj, field) {
            Ok(d) => d,
            Err(()) => {
                if self.not_xrp.is_none() {
                    self.not_xrp = Some(format!("{} {field} at {}", entry_type(obj).unwrap_or("?"), key_hex(key)));
                }
                0
            }
        }
    }
}

/// The XRP that one of AlphaNet's entries keeps for somebody, in no account: a repo's security until its price is there, a
/// bond's coupons, what a written option would be exercised for.
fn xrp_kept_by(e: &Value) -> i128 {
    let field = match entry_type(e) {
        Some("Repo") if e.get("Amount").is_none() => "CollateralAmount",
        Some("CouponSchedule") => "PoolAmount",
        Some("OptionOffer") => "Amount",
        _ => return 0,
    };
    if let Amt::Xrp(d) = amount(e, field) { d } else { 0 }
}

impl Invariant for XRPNotCreated {
    const NAME: &'static str = "XRPNotCreated";
    const ABOUT: &'static str = "XRP is never created; total XRP falls by exactly the fee";

    fn visit(&mut self, c: &Change<'_>) {
        if !visited(c) {
            return;
        }
        self.drops -= c.before.map_or(0, xrp_kept_by);
        self.drops += c.after.filter(|_| !c.is_delete).map_or(0, xrp_kept_by);
        if let Some(b) = c.before {
            match entry_type(b) {
                Some("AccountRoot") => {
                    let d = self.take(b, "Balance", c.key);
                    self.drops -= d;
                }
                Some("PayChannel") => {
                    let net = self.take(b, "Amount", c.key) - self.take(b, "Balance", c.key);
                    self.drops -= net;
                }
                Some("Escrow") => {
                    if let Amt::Xrp(d) = amount(b, "Amount") {
                        self.drops -= d;
                    }
                }
                Some("Sponsorship") => {
                    if b.get("FeeAmount").is_some() {
                        let d = self.take(b, "FeeAmount", c.key);
                        self.drops -= d;
                    }
                }
                _ => {}
            }
        }
        // rippled: UNREACHABLE when `after` is null.
        let Some(a) = c.after else { return };
        match entry_type(a) {
            Some("AccountRoot") => {
                let d = self.take(a, "Balance", c.key);
                self.drops += d;
            }
            Some("PayChannel") if !c.is_delete => {
                let net = self.take(a, "Amount", c.key) - self.take(a, "Balance", c.key);
                self.drops += net;
            }
            Some("Escrow") if !c.is_delete => {
                if let Amt::Xrp(d) = amount(a, "Amount") {
                    self.drops += d;
                }
            }
            Some("Sponsorship") if !c.is_delete && a.get("FeeAmount").is_some() => {
                let d = self.take(a, "FeeAmount", c.key);
                self.drops += d;
            }
            _ => {}
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        // AlphaNet's channels may hold tokens, which are no XRP (`take` counted none).
        let tokens = |at: &String| at.starts_with("PayChannel ") && cx.view.enabled("TokenPaychan");
        if let Some(at) = self.not_xrp.as_ref().filter(|at| !tokens(at)) {
            return Err(format!("Cannot return non-native STAmount as XRPAmount: {at}"));
        }
        if self.drops > 0 {
            return Err(format!("XRP net change was positive: {}", self.drops));
        }
        if -self.drops != i128::from(cx.fee_drops) {
            return Err(format!("XRP net change of {} doesn't match fee {}", self.drops, cx.fee_drops));
        }
        Ok(())
    }
}

/// rippled `XRPBalanceChecks` (InvariantCheck.cpp:237-280): every account root the transaction touched, before
/// and after, holds an XRP balance between 0 and the whole XRP supply.
#[derive(Default)]
pub struct XRPBalanceChecks {
    bad: Option<String>,
}

impl Invariant for XRPBalanceChecks {
    const NAME: &'static str = "XRPBalanceChecks";
    const ABOUT: &'static str = "account balances are XRP, never negative or over 100B";

    fn visit(&mut self, c: &Change<'_>) {
        if !visited(c) {
            return;
        }
        for obj in [c.before, c.after].into_iter().flatten() {
            if entry_type(obj) != Some("AccountRoot") {
                continue;
            }
            let bad = match amount(obj, "Balance") {
                Amt::Xrp(d) => d > INITIAL_XRP || d < 0,
                _ => true,
            };
            if bad && self.bad.is_none() {
                self.bad = Some(format!("{} (Balance {})", key_hex(c.key), obj.get("Balance").cloned().unwrap_or(Value::Null)));
            }
        }
    }

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        match &self.bad {
            Some(at) => Err(format!("incorrect account XRP balance: {at}")),
            None => Ok(()),
        }
    }
}

/// rippled `NoBadOffers` (InvariantCheck.cpp:284-321): no offer, before or after, has a negative TakerPays or
/// TakerGets, or trades XRP for XRP.
#[derive(Default)]
pub struct NoBadOffers {
    bad: Option<String>,
}

impl Invariant for NoBadOffers {
    const NAME: &'static str = "NoBadOffers";
    const ABOUT: &'static str = "offers are never negative and never trade XRP for XRP";

    fn visit(&mut self, c: &Change<'_>) {
        if !visited(c) {
            return;
        }
        for obj in [c.before, c.after].into_iter().flatten() {
            if entry_type(obj) != Some("Offer") {
                continue;
            }
            let pays = amount(obj, "TakerPays");
            let gets = amount(obj, "TakerGets");
            let bad = pays.sign() == Some(Ordering::Less)
                || gets.sign() == Some(Ordering::Less)
                || (pays.native() && gets.native());
            if bad && self.bad.is_none() {
                self.bad = Some(key_hex(c.key));
            }
        }
    }

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        match &self.bad {
            Some(at) => Err(format!("offer with a bad amount: {at}")),
            None => Ok(()),
        }
    }
}

/// One step of `NoZeroEscrow::visitEntry`'s effect on `bad_`, replayed in `finalize` once the rules are known
/// (rippled reads `fixCleanup3_1_3` from the transaction's rules inside `visitEntry`; `visit` has no view).
#[derive(Debug, Clone)]
enum EscrowStep {
    /// `bad_ |= b`, with where.
    Or(bool, String),
    /// The MPTokenIssuance `outstanding < locked` result: `bad_ |= b` with fixCleanup3_1_3, else `bad_ = b`.
    Locked(bool, String),
}

/// rippled `NoZeroEscrow` (InvariantCheck.cpp:325-425): every escrow holds a positive, in-range amount (XRP below
/// the whole supply, an IOU not in the "XRP" currency, an MPT within its maximum); MPT issuances and holdings keep
/// their amounts in range and an issuance never locks more than is outstanding. Gate: `fixCleanup3_1_3` (without
/// it, the issuance locked-vs-outstanding result overwrites the verdict so far, rippled's old bug).
#[derive(Default)]
pub struct NoZeroEscrow {
    steps: Vec<EscrowStep>,
}

impl NoZeroEscrow {
    fn escrow_amount_bad(a: &Amt) -> bool {
        match a {
            Amt::Xrp(d) => *d <= 0 || *d >= INITIAL_XRP,
            Amt::Iou { currency, sign } => {
                *sign != Ordering::Greater
                    || currency.eq_ignore_ascii_case(BAD_CURRENCY_HEX)
                    // An issued "XRP" printed as its ISO code rather than rippled's hex: the same bad currency.
                    || currency == "XRP"
            }
            Amt::Mpt(v) => *v <= 0 || *v > MAX_MPTOKEN_AMOUNT,
            Amt::Unreadable => false,
        }
    }

    /// `checkAmount(std::int64_t)`: a UInt64 above INT64_MAX is negative as int64; both are bad.
    fn check_amount(&mut self, v: i128, what: String) {
        if !(0..=MAX_MPTOKEN_AMOUNT).contains(&v) {
            self.steps.push(EscrowStep::Or(true, what));
        }
    }
}

impl Invariant for NoZeroEscrow {
    const NAME: &'static str = "NoZeroEscrow";
    const ABOUT: &'static str = "escrows hold positive amounts; MPT amounts stay in range";

    fn visit(&mut self, c: &Change<'_>) {
        if !visited(c) {
            return;
        }
        let k = key_hex(c.key);
        for obj in [c.before, c.after].into_iter().flatten() {
            if entry_type(obj) == Some("Escrow") && Self::escrow_amount_bad(&amount(obj, "Amount")) {
                self.steps.push(EscrowStep::Or(true, format!("Escrow {k} Amount {}", obj.get("Amount").cloned().unwrap_or(Value::Null))));
            }
        }
        let Some(a) = c.after else { return };
        match entry_type(a) {
            Some("MPTokenIssuance") => {
                let outstanding = u64_amount(a, "OutstandingAmount");
                self.check_amount(outstanding, format!("MPTokenIssuance {k} OutstandingAmount {outstanding}"));
                if let Some(locked) = opt_u64_amount(a, "LockedAmount") {
                    self.check_amount(locked, format!("MPTokenIssuance {k} LockedAmount {locked}"));
                    // Both are uint64 in rippled: compare unsigned.
                    let is_bad = (outstanding as u64) < (locked as u64);
                    self.steps.push(EscrowStep::Locked(
                        is_bad,
                        format!("MPTokenIssuance {k} OutstandingAmount {outstanding} < LockedAmount {locked}"),
                    ));
                }
            }
            Some("MPToken") => {
                let held = u64_amount(a, "MPTAmount");
                self.check_amount(held, format!("MPToken {k} MPTAmount {held}"));
                if let Some(locked) = opt_u64_amount(a, "LockedAmount") {
                    self.check_amount(locked, format!("MPToken {k} LockedAmount {locked}"));
                }
            }
            _ => {}
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let fix = cx.view.enabled("fixCleanup3_1_3");
        let mut bad: Option<&str> = None;
        for s in &self.steps {
            match s {
                EscrowStep::Or(b, why) | EscrowStep::Locked(b, why) if *b => {
                    if bad.is_none() {
                        bad = Some(why.as_str());
                    }
                }
                EscrowStep::Locked(false, _) if !fix => bad = None,
                _ => {}
            }
        }
        match bad {
            Some(why) => Err(format!("escrow specifies invalid amount: {why}")),
            None => Ok(()),
        }
    }
}

/// rippled `Privilege::MustDeleteAcct` (transactions.macro): a successful one deletes exactly one account root.
/// The last three are AlphaNet's.
const MUST_DELETE_ACCT: &[&str] =
    &["AccountDelete", "AMMDelete", "VaultDelete", "LoanBrokerDelete", "ContractDelete", "PerpExchangeDelete", "VaultManagerDelete"];
/// rippled `Privilege::MayDeleteAcct`: a successful one may delete one.
const MAY_DELETE_ACCT: &[&str] = &["AMMClawback", "AMMWithdraw"];

/// rippled `AccountRootsNotDeleted` (InvariantCheck.cpp:429-477): only a successful AccountDelete, AMMDelete,
/// VaultDelete or LoanBrokerDelete deletes an account root, exactly one; a successful AMMWithdraw or AMMClawback
/// may delete one; nothing else deletes any.
#[derive(Default)]
pub struct AccountRootsNotDeleted {
    deleted: u32,
}

impl Invariant for AccountRootsNotDeleted {
    const NAME: &'static str = "AccountRootsNotDeleted";
    const ABOUT: &'static str = "accounts are deleted only by the txs allowed to";

    fn visit(&mut self, c: &Change<'_>) {
        if c.is_delete && c.before.is_some_and(|b| entry_type(b) == Some("AccountRoot")) {
            self.deleted += 1;
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let ty = cx.tx.tx_type.as_str();
        if MUST_DELETE_ACCT.contains(&ty) && cx.is_tes() {
            return match self.deleted {
                1 => Ok(()),
                0 => Err(format!("account deletion succeeded without deleting an account ({ty})")),
                n => Err(format!("account deletion succeeded but deleted multiple accounts! ({ty}, {n})")),
            };
        }
        // AlphaNet: a loan's own account goes with it, and a sponsor takes back an account that has nothing.
        let leasing = matches!(ty, "LoanDelete" | "SponsorshipTransfer") && cx.view.enabled("AccountLeasing");
        if (leasing || MAY_DELETE_ACCT.contains(&ty)) && cx.is_tes() && self.deleted == 1 {
            return Ok(());
        }
        if self.deleted == 0 {
            return Ok(());
        }
        Err(format!("an account root was deleted ({ty} {}, {} deleted)", cx.result, self.deleted))
    }
}

/// rippled `AccountRootsDeletedClean` (InvariantCheck.cpp:481-600): a deleted account root leaves a zero balance,
/// a zero owner count and no sponsorship fields, and nothing it could own survives it: its owner directory, signer
/// list, DID, any NFT page, and the object its pseudo-account field names (AMMID, VaultID, LoanBrokerID). rippled
/// always looks but fails only when one of fixCleanup3_2_0, Sponsor, SingleAssetVault or LendingProtocol is
/// enabled (`enforce`); without them it only logs, and this check passes.
#[derive(Default)]
pub struct AccountRootsDeletedClean {
    deleted: Vec<(Hash256, Value, Value)>,
}

/// `kDirectAccountKeylets` (Indexes.cpp:39): the keylets taking one AccountID, with the type `view.read` demands.
fn direct_account_keylets(acct: &[u8; 20]) -> [(Hash256, &'static str); 6] {
    let page_min = keylet::nftoken_page_key(acct);
    let mut page_max = page_min;
    page_max.0[20..].fill(0xFF);
    [
        (keylet::account_root_key(acct), "AccountRoot"),
        (keylet::owner_dir_key(acct), "DirectoryNode"),
        (keylet::signers_key(acct), "SignerList"),
        (page_min, "NFTokenPage"),
        (page_max, "NFTokenPage"),
        (keylet::did_key(acct), "DID"),
    ]
}

/// `getPseudoAccountFields()`: the AccountRoot fields flagged kSmdPseudoAccount, in template order.
const PSEUDO_ACCOUNT_FIELDS: &[&str] = &crate::tx::misc::PSEUDO_FIELDS;

/// The fields whose presence on a deleted account rippled refuses (InvariantCheck.cpp:550-552), with whether the
/// field is SoeDefault: the three counts are SoeDefault in AccountRoot (ledger_entries.macro:150-152), so at 0
/// rippled holds them absent; `Sponsor` is a common SoeOptional field (LedgerFormats.cpp:18), present whenever set.
const SPONSORSHIP_FIELDS: &[(&str, bool)] = &[
    ("SponsoredOwnerCount", true),
    ("SponsoringOwnerCount", true),
    ("SponsoringAccountCount", true),
    ("Sponsor", false),
];

/// rippled `isFieldPresent` for a field of the engine JSON: a SoeDefault UInt32 at 0 is absent.
fn field_present(obj: &Value, field: &str, soe_default: bool) -> bool {
    match obj.get(field) {
        None | Some(Value::Null) => false,
        Some(v) if soe_default => int_of(v) != Some(0),
        Some(_) => true,
    }
}

impl AccountRootsDeletedClean {
    /// The first thing the deleted account left behind, as rippled checks them in order.
    fn left_behind(view: &View<'_>, before: &Value, after: &Value) -> Option<String> {
        let who = before.get("Account").and_then(|a| a.as_str()).unwrap_or("?");
        if amount(after, "Balance").sign() != Some(Ordering::Equal) {
            return Some(format!("account deletion left behind a non-zero balance ({who})"));
        }
        if after.get("OwnerCount").and_then(|v| v.as_u64()).unwrap_or(0) != 0 {
            return Some(format!("account deletion left behind a non-zero owner count ({who})"));
        }
        if let Some((f, _)) = SPONSORSHIP_FIELDS.iter().find(|(f, d)| field_present(after, f, *d)) {
            return Some(format!("account deletion left behind a sponsorship field ({who}, {f})"));
        }
        if let Some(acct) = account_of(before) {
            for (key, ty) in direct_account_keylets(&acct) {
                if read_typed(view, &key, Some(ty)).is_some() {
                    return Some(format!("account deletion left behind a {ty} object ({who}, {})", key_hex(&key)));
                }
            }
            if let Some(key) = nft_page_succ(view, &acct) {
                if read_typed(view, &key, Some("NFTokenPage")).is_some() {
                    return Some(format!("account deletion left behind a NFTokenPage object ({who}, {})", key_hex(&key)));
                }
            }
        }
        for f in PSEUDO_ACCOUNT_FIELDS.iter().chain(&crate::tx::misc::ALPHANET_PSEUDO_FIELDS) {
            let Some(id) = before.get(*f).and_then(|v| v.as_str()) else { continue };
            let Some(key) = hex::decode(id).ok().and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok()).map(Hash256) else {
                continue;
            };
            if let Some(obj) = read_typed(view, &key, None) {
                let ty = entry_type(&obj).unwrap_or("?").to_string();
                return Some(format!("account deletion left behind a {ty} object ({who}, {f} {})", key_hex(&key)));
            }
        }
        None
    }
}

impl Invariant for AccountRootsDeletedClean {
    const NAME: &'static str = "AccountRootsDeletedClean";
    const ABOUT: &'static str = "a deleted account leaves no XRP or owned objects behind";

    fn visit(&mut self, c: &Change<'_>) {
        if !c.is_delete {
            return;
        }
        if let (Some(b), Some(a)) = (c.before, c.after) {
            if entry_type(b) == Some("AccountRoot") {
                self.deleted.push((*c.key, b.clone(), a.clone()));
            }
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        if self.deleted.is_empty() {
            return Ok(());
        }
        let v = cx.view;
        let enforce = v.enabled("fixCleanup3_2_0")
            || v.enabled("Sponsor")
            || v.enabled("SingleAssetVault")
            || v.enabled("LendingProtocol");
        if !enforce {
            // rippled logs what it finds and returns true.
            return Ok(());
        }
        for (_, before, after) in &self.deleted {
            if let Some(why) = Self::left_behind(v, before, after) {
                return Err(why);
            }
        }
        Ok(())
    }
}

/// Every ledger entry type of rippled 3.4.1 (`ledger_entries.macro`), by its JSON name, mainnet-enabled or not.
pub const LEDGER_ENTRY_TYPES: &[&str] = &[
    "NFTokenOffer",
    "Check",
    "DID",
    "NegativeUNL",
    "NFTokenPage",
    "SignerList",
    "Ticket",
    "AccountRoot",
    "DirectoryNode",
    "Amendments",
    "LedgerHashes",
    "Bridge",
    "Offer",
    "DepositPreauth",
    "XChainOwnedClaimID",
    "RippleState",
    "FeeSettings",
    "XChainOwnedCreateAccountClaimID",
    "Escrow",
    "PayChannel",
    "AMM",
    "MPTokenIssuance",
    "MPToken",
    "Oracle",
    "Credential",
    "PermissionedDomain",
    "Delegate",
    "Vault",
    "LoanBroker",
    "Loan",
    "Sponsorship",
];

/// The types only AlphaNet has (its build `c755b98`): entries that no other network can hold (`tx::alphanet`).
pub const ALPHANET_ENTRY_TYPES: &[&str] = &[
    "AMMBin", "AMMBinHolding", "AMMPosition", "AMMTick", "AMMTickBitmap", "Ballot", "BallotVote", "Beneficiary", "Contract", "ContractData",
    "ContractSource", "CouponSchedule", "Firewall", "Manifest", "MarginAccount", "MarginPosition", "Option", "OptionOffer", "OptionPair",
    "PQPublicKey", "PasskeyList", "PerpExchange", "PerpMarket", "PerpOrder", "Repo", "Subscription", "TokenIssuance", "VaultManager",
    "TransactionProposal", "VaultPosition", "WithdrawPreauth",
];

/// rippled `LedgerEntryTypesMatch` (InvariantCheck.cpp:604-654): a modified object keeps its type, and every
/// object the transaction leaves (or deletes) is of a type rippled 3.4.1 knows.
#[derive(Default)]
pub struct LedgerEntryTypesMatch {
    mismatch: Option<String>,
    invalid: Option<String>,
}

impl Invariant for LedgerEntryTypesMatch {
    const NAME: &'static str = "LedgerEntryTypesMatch";
    const ABOUT: &'static str = "objects never change type; only known types exist";

    fn visit(&mut self, c: &Change<'_>) {
        if !visited(c) {
            return;
        }
        if let (Some(b), Some(a)) = (c.before, c.after) {
            if entry_type(b) != entry_type(a) && self.mismatch.is_none() {
                self.mismatch = Some(format!(
                    "{} {} -> {}",
                    key_hex(c.key),
                    entry_type(b).unwrap_or("none"),
                    entry_type(a).unwrap_or("none")
                ));
            }
        }
        if let Some(a) = c.after {
            let ty = entry_type(a);
            if !ty.is_some_and(|t| LEDGER_ENTRY_TYPES.contains(&t) || ALPHANET_ENTRY_TYPES.contains(&t)) && self.invalid.is_none() {
                self.invalid = Some(format!("{} {}", key_hex(c.key), ty.unwrap_or("none")));
            }
        }
    }

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        let mut why = Vec::new();
        if let Some(m) = &self.mismatch {
            why.push(format!("ledger entry type mismatch: {m}"));
        }
        if let Some(i) = &self.invalid {
            why.push(format!("invalid ledger entry type added: {i}"));
        }
        if why.is_empty() {
            Ok(())
        } else {
            Err(why.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{put, run, state_with, tx, Touch};
    use super::*;
    use serde_json::json;

    const A1: [u8; 20] = [0x11; 20];
    const A2: [u8; 20] = [0x22; 20];

    fn h(b: u8) -> Hash256 {
        Hash256([b; 32])
    }

    fn acct_hex(a: &[u8; 20]) -> String {
        hex::encode_upper(a)
    }

    fn root(a: &[u8; 20], balance: &str) -> Value {
        json!({"LedgerEntryType": "AccountRoot", "Account": acct_hex(a), "Balance": balance, "Sequence": 5,
               "OwnerCount": 0, "Flags": 0, "PreviousTxnID": "00".repeat(32), "PreviousTxnLgrSeq": 1})
    }

    fn modify(key: Hash256, before: Value, after: Value) -> Touch {
        (key, Some(before), Some(after), false)
    }

    fn create(key: Hash256, after: Value) -> Touch {
        (key, None, Some(after), false)
    }

    fn delete(key: Hash256, before: Value, after: Value) -> Touch {
        (key, Some(before), Some(after), true)
    }

    fn txn(ty: &str, fee: &str) -> crate::ledger::transactor::TxFields {
        tx(json!({"TransactionType": ty, "Account": acct_hex(&A1), "Fee": fee, "Sequence": 5}))
    }

    /// A1 pays A2 500 drops.
    fn pay(a1_before: &str, a1_after: &str) -> Vec<Touch> {
        vec![
            modify(keylet::account_root_key(&A1), root(&A1, a1_before), root(&A1, a1_after)),
            modify(keylet::account_root_key(&A2), root(&A2, "1000"), root(&A2, "1500")),
        ]
    }

    // ---- TransactionFeeCheck -------------------------------------------------------------------------------

    #[test]
    fn fee_check_passes_a_normal_fee_and_a_lower_charge() {
        let s = state_with(&[]);
        assert!(run::<TransactionFeeCheck>(&s, &[], &txn("AccountSet", "10"), "tesSUCCESS", 10).is_ok());
        assert!(run::<TransactionFeeCheck>(&s, &[], &txn("AccountSet", "10"), "tecUNFUNDED", 7).is_ok());
        // Pseudo-transaction / Batch inner: Fee 0, nothing charged.
        assert!(run::<TransactionFeeCheck>(&s, &[], &txn("EnableAmendment", "0"), "tesSUCCESS", 0).is_ok());
    }

    #[test]
    fn fee_check_fails_above_the_tx_fee_and_at_the_supply() {
        let s = state_with(&[]);
        let e = run::<TransactionFeeCheck>(&s, &[], &txn("AccountSet", "10"), "tesSUCCESS", 20).unwrap_err();
        assert!(e.contains("fee paid is 20 exceeds fee specified in transaction"), "{e}");
        let e = run::<TransactionFeeCheck>(&s, &[], &txn("AccountSet", "100000000000000000"), "tesSUCCESS", INITIAL_XRP as u64)
            .unwrap_err();
        assert!(e.contains("fee paid exceeds system limit"), "{e}");
    }

    // ---- XRPNotCreated ------------------------------------------------------------------------------------

    #[test]
    fn xrp_not_created_passes_a_payment_that_burns_the_fee() {
        let s = state_with(&[]);
        // A1 pays 500 to A2 and burns 10.
        let t = pay("10000", "9490");
        assert!(run::<XRPNotCreated>(&s, &t, &txn("Payment", "10"), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn xrp_not_created_fails_when_xrp_is_made_or_the_fee_does_not_match() {
        let s = state_with(&[]);
        // rippled "XRP created": a balance +500 and nothing else.
        let t = vec![modify(keylet::account_root_key(&A1), root(&A1, "1000"), root(&A1, "1500"))];
        let e = run::<XRPNotCreated>(&s, &t, &txn("AccountSet", "0"), "tesSUCCESS", 0).unwrap_err();
        assert_eq!(e, "XRP net change was positive: 500");
        // Burned 10 but charged 12.
        let t = pay("10000", "9490");
        let e = run::<XRPNotCreated>(&s, &t, &txn("Payment", "12"), "tesSUCCESS", 12).unwrap_err();
        assert_eq!(e, "XRP net change of -10 doesn't match fee 12");
    }

    #[test]
    fn xrp_not_created_counts_escrows_channels_and_deletions_as_rippled_does() {
        let s = state_with(&[]);
        // EscrowCreate: 1000 moves from A1 into an escrow, fee 10.
        let esc = json!({"LedgerEntryType": "Escrow", "Account": acct_hex(&A1), "Destination": acct_hex(&A2), "Amount": "1000"});
        let t = vec![modify(keylet::account_root_key(&A1), root(&A1, "5000"), root(&A1, "3990")), create(h(0xE1), esc.clone())];
        assert!(run::<XRPNotCreated>(&s, &t, &txn("EscrowCreate", "10"), "tesSUCCESS", 10).is_ok());
        // EscrowFinish: the escrow is deleted (its after does not count), A2 receives 1000, A1 pays fee 10.
        let t = vec![
            modify(keylet::account_root_key(&A1), root(&A1, "3990"), root(&A1, "3980")),
            modify(keylet::account_root_key(&A2), root(&A2, "0"), root(&A2, "1000")),
            delete(h(0xE1), esc.clone(), esc),
        ];
        assert!(run::<XRPNotCreated>(&s, &t, &txn("EscrowFinish", "10"), "tesSUCCESS", 10).is_ok());
        // An IOU escrow holds no XRP.
        let iou = json!({"LedgerEntryType": "Escrow", "Amount": {"currency": "USD", "issuer": acct_hex(&A2), "value": "5"}});
        let t = vec![modify(keylet::account_root_key(&A1), root(&A1, "100"), root(&A1, "90")), create(h(0xE2), iou)];
        assert!(run::<XRPNotCreated>(&s, &t, &txn("EscrowCreate", "10"), "tesSUCCESS", 10).is_ok());
        // PaymentChannelClaim: Balance 100 -> 300 of Amount 1000 pays A2 200.
        let ch = |bal: &str| json!({"LedgerEntryType": "PayChannel", "Amount": "1000", "Balance": bal});
        let t = vec![
            modify(h(0xC1), ch("100"), ch("300")),
            modify(keylet::account_root_key(&A2), root(&A2, "50"), root(&A2, "240")),
        ];
        assert!(run::<XRPNotCreated>(&s, &t, &txn("PaymentChannelClaim", "10"), "tesSUCCESS", 10).is_ok());
        // AccountDelete: the deleted root's final Balance (0) counts.
        let t = vec![
            delete(keylet::account_root_key(&A1), root(&A1, "700"), root(&A1, "0")),
            modify(keylet::account_root_key(&A2), root(&A2, "50"), root(&A2, "740")),
        ];
        assert!(run::<XRPNotCreated>(&s, &t, &txn("AccountDelete", "10"), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn xrp_not_created_fails_on_a_negative_escrow_and_a_non_xrp_balance() {
        let s = state_with(&[]);
        // rippled: an escrow of XRP(-1) created from nothing.
        let t = vec![create(h(0xE1), json!({"LedgerEntryType": "Escrow", "Amount": "-1000000"}))];
        let e = run::<XRPNotCreated>(&s, &t, &txn("AccountSet", "0"), "tesSUCCESS", 0).unwrap_err();
        assert_eq!(e, "XRP net change of -1000000 doesn't match fee 0");
        let mut bad = root(&A1, "0");
        bad["Balance"] = json!({"currency": "USD", "issuer": acct_hex(&A2), "value": "51"});
        let t = vec![modify(keylet::account_root_key(&A1), root(&A1, "1000"), bad)];
        let e = run::<XRPNotCreated>(&s, &t, &txn("AccountSet", "0"), "tesSUCCESS", 0).unwrap_err();
        assert!(e.contains("Cannot return non-native STAmount as XRPAmount"), "{e}");
    }

    #[test]
    fn xrp_not_created_ignores_a_deleted_channels_after() {
        let s = state_with(&[]);
        // PaymentChannelClaim closing the channel: its before (1000 - 300 = 700 unclaimed) returns to the owner A1;
        // the deleted channel's `after` (whatever it holds) does not count.
        let before = json!({"LedgerEntryType": "PayChannel", "Amount": "1000", "Balance": "300"});
        let after = json!({"LedgerEntryType": "PayChannel", "Amount": "5000", "Balance": "0"});
        let t = vec![
            delete(h(0xC1), before, after),
            modify(keylet::account_root_key(&A1), root(&A1, "100"), root(&A1, "790")),
        ];
        assert!(run::<XRPNotCreated>(&s, &t, &txn("PaymentChannelClaim", "10"), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn xrp_not_created_counts_a_sponsorships_fee_amount() {
        let s = state_with(&[]);
        let sp = |fee: Option<&str>| {
            let mut v = json!({"LedgerEntryType": "Sponsorship", "Owner": acct_hex(&A1), "Sponsee": acct_hex(&A2)});
            if let Some(f) = fee {
                v["FeeAmount"] = json!(f);
            }
            v
        };
        // A1 funds a sponsorship with 400 drops of fees and pays fee 10.
        let t = vec![
            create(h(0x5A), sp(Some("400"))),
            modify(keylet::account_root_key(&A1), root(&A1, "1000"), root(&A1, "590")),
        ];
        assert!(run::<XRPNotCreated>(&s, &t, &txn("SponsorshipSet", "10"), "tesSUCCESS", 10).is_ok());
        // The same without taking the 400 from A1: XRP created.
        let t = vec![create(h(0x5A), sp(Some("400"))), modify(keylet::account_root_key(&A1), root(&A1, "1000"), root(&A1, "990"))];
        let e = run::<XRPNotCreated>(&s, &t, &txn("SponsorshipSet", "10"), "tesSUCCESS", 10).unwrap_err();
        assert_eq!(e, "XRP net change was positive: 390");
        // Spending 100 of it: the before counts, the after counts (not deleted).
        let t = vec![
            modify(h(0x5A), sp(Some("400")), sp(Some("300"))),
            modify(keylet::account_root_key(&A2), root(&A2, "0"), root(&A2, "90")),
        ];
        assert!(run::<XRPNotCreated>(&s, &t, &txn("Payment", "10"), "tesSUCCESS", 10).is_ok());
        // A deleted sponsorship's after does not count; one without FeeAmount holds nothing.
        let t = vec![
            delete(h(0x5A), sp(Some("300")), sp(Some("300"))),
            modify(keylet::account_root_key(&A1), root(&A1, "0"), root(&A1, "290")),
            create(h(0x5B), sp(None)),
        ];
        assert!(run::<XRPNotCreated>(&s, &t, &txn("SponsorshipSet", "10"), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn xrp_not_created_fails_on_a_non_xrp_channel_field() {
        let s = state_with(&[]);
        let ch = json!({"LedgerEntryType": "PayChannel", "Amount": "1000", "Balance": "0"});
        let mut bad = ch.clone();
        bad["Balance"] = usd_amt("1");
        let e = run::<XRPNotCreated>(&s, &[modify(h(0xC1), ch.clone(), bad.clone())], &txn("PaymentChannelClaim", "0"), "tesSUCCESS", 0)
            .unwrap_err();
        assert!(e.contains("Cannot return non-native STAmount as XRPAmount: PayChannel Balance"), "{e}");
        // On the before side too, even when the channel is deleted.
        let e = run::<XRPNotCreated>(&s, &[delete(h(0xC1), bad.clone(), ch)], &txn("PaymentChannelClaim", "0"), "tesSUCCESS", 0)
            .unwrap_err();
        assert!(e.contains("Cannot return non-native STAmount as XRPAmount"), "{e}");
        let mut bad_amt = json!({"LedgerEntryType": "PayChannel", "Balance": "0"});
        bad_amt["Amount"] = usd_amt("5");
        let e = run::<XRPNotCreated>(&s, &[create(h(0xC2), bad_amt)], &txn("PaymentChannelCreate", "0"), "tesSUCCESS", 0).unwrap_err();
        assert!(e.contains("PayChannel Amount"), "{e}");
    }

    fn usd_amt(v: &str) -> Value {
        json!({"currency": "USD", "issuer": acct_hex(&A2), "value": v})
    }

    #[test]
    fn xrp_not_created_ignores_an_object_created_and_deleted_in_the_same_tx() {
        let s = state_with(&[]);
        let t = vec![(h(0xE3), None, Some(json!({"LedgerEntryType": "AccountRoot", "Balance": "99"})), true)];
        assert!(run::<XRPNotCreated>(&s, &t, &txn("AccountSet", "0"), "tesSUCCESS", 0).is_ok());
    }

    // ---- XRPBalanceChecks ---------------------------------------------------------------------------------

    #[test]
    fn balance_checks_pass_normal_balances_including_zero_and_the_supply() {
        let s = state_with(&[]);
        let t = vec![modify(keylet::account_root_key(&A1), root(&A1, "0"), root(&A1, "100000000000000000"))];
        assert!(run::<XRPBalanceChecks>(&s, &t, &txn("Payment", "10"), "tesSUCCESS", 10).is_ok());
        // A non-AccountRoot with a negative "Balance" (a trust line) is not looked at.
        let line = json!({"LedgerEntryType": "RippleState", "Balance": {"currency": "USD", "issuer": "00".repeat(20), "value": "-5"}});
        assert!(run::<XRPBalanceChecks>(&s, &[create(h(1), line)], &txn("TrustSet", "10"), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn balance_checks_fail_on_negative_too_large_or_non_xrp() {
        let s = state_with(&[]);
        for bad in [json!("-1"), json!("100000000000000001"), json!({"currency": "USD", "issuer": acct_hex(&A2), "value": "51"})] {
            let mut a = root(&A1, "0");
            a["Balance"] = bad.clone();
            let t = vec![modify(keylet::account_root_key(&A1), root(&A1, "10"), a)];
            let e = run::<XRPBalanceChecks>(&s, &t, &txn("AccountSet", "0"), "tesSUCCESS", 0).unwrap_err();
            assert!(e.starts_with("incorrect account XRP balance"), "{bad}: {e}");
        }
        // The before side counts too.
        let t = vec![modify(keylet::account_root_key(&A1), root(&A1, "-1"), root(&A1, "10"))];
        assert!(run::<XRPBalanceChecks>(&s, &t, &txn("AccountSet", "0"), "tesSUCCESS", 0).is_err());
    }

    // ---- NoBadOffers --------------------------------------------------------------------------------------

    fn offer(pays: Value, gets: Value) -> Value {
        json!({"LedgerEntryType": "Offer", "Account": acct_hex(&A1), "Sequence": 5, "TakerPays": pays, "TakerGets": gets})
    }

    fn usd(v: &str) -> Value {
        json!({"currency": "USD", "issuer": acct_hex(&A2), "value": v})
    }

    #[test]
    fn no_bad_offers_passes_good_offers() {
        let s = state_with(&[]);
        let t = vec![create(h(1), offer(json!("1000"), usd("10"))), modify(h(2), offer(usd("1"), json!("5")), offer(usd("0.5"), json!("2")))];
        assert!(run::<NoBadOffers>(&s, &t, &txn("OfferCreate", "10"), "tesSUCCESS", 10).is_ok());
        // A fully consumed offer deleted with zero amounts is fine.
        let t = vec![delete(h(3), offer(usd("1"), json!("5")), offer(usd("0"), json!("0")))];
        assert!(run::<NoBadOffers>(&s, &t, &txn("Payment", "10"), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn no_bad_offers_fails_like_rippled() {
        let s = state_with(&[]);
        let cases = [
            // negative TakerPays, TakerGets absent (XRP zero in rippled's test)
            json!({"LedgerEntryType": "Offer", "TakerPays": "-1000000"}),
            offer(usd("10"), json!("-1000000")),
            offer(json!("10000000"), json!("11000000")),
            offer(usd("-1e-3"), json!("10")),
            offer(json!({"mpt_issuance_id": "00".repeat(24), "value": "-1"}), json!("10")),
        ];
        for o in cases {
            let e = run::<NoBadOffers>(&s, &[create(h(1), o.clone())], &txn("OfferCreate", "10"), "tesSUCCESS", 10).unwrap_err();
            assert!(e.starts_with("offer with a bad amount"), "{o}: {e}");
        }
    }

    // ---- NoZeroEscrow -------------------------------------------------------------------------------------

    fn escrow(amount: Value) -> Value {
        json!({"LedgerEntryType": "Escrow", "Account": acct_hex(&A1), "Destination": acct_hex(&A2), "Amount": amount})
    }

    fn issuance(outstanding: Option<&str>, locked: Option<&str>) -> Value {
        let mut v = json!({"LedgerEntryType": "MPTokenIssuance", "Issuer": acct_hex(&A1), "Sequence": 1});
        if let Some(o) = outstanding {
            v["OutstandingAmount"] = json!(o);
        }
        if let Some(l) = locked {
            v["LockedAmount"] = json!(l);
        }
        v
    }

    #[test]
    fn no_zero_escrow_passes_good_escrows_and_mpts() {
        let s = state_with(&["fixCleanup3_1_3"]);
        let t = vec![
            create(h(1), escrow(json!("1000"))),
            create(h(2), escrow(usd("5"))),
            create(h(3), escrow(json!({"mpt_issuance_id": "00".repeat(24), "value": "7"}))),
            create(h(4), issuance(Some("100"), Some("40"))),
            create(h(5), json!({"LedgerEntryType": "MPToken", "MPTAmount": "60", "LockedAmount": "40"})),
            create(h(6), json!({"LedgerEntryType": "MPToken"})),
        ];
        assert!(run::<NoZeroEscrow>(&s, &t, &txn("EscrowCreate", "10"), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn no_zero_escrow_fails_like_rippled() {
        let s = state_with(&["fixCleanup3_1_3"]);
        let max = u64::MAX.to_string();
        let cases = vec![
            escrow(json!("-1000000")),
            escrow(json!("0")),
            escrow(json!("100000000000000001")),
            escrow(usd("-1")),
            escrow(json!({"currency": BAD_CURRENCY_HEX, "issuer": acct_hex(&A2), "value": "1"})),
            escrow(json!({"mpt_issuance_id": "00".repeat(24), "value": "-1"})),
            escrow(json!({"mpt_issuance_id": "00".repeat(24), "value": "0"})),
            issuance(Some(&max), None),
            issuance(None, Some(&max)),
            issuance(Some("1"), Some("10")),
            json!({"LedgerEntryType": "MPToken", "MPTAmount": max}),
            json!({"LedgerEntryType": "MPToken", "LockedAmount": max}),
        ];
        for o in cases {
            let e = run::<NoZeroEscrow>(&s, &[create(h(1), o.clone())], &txn("AccountSet", "10"), "tesSUCCESS", 10).unwrap_err();
            assert!(e.starts_with("escrow specifies invalid amount"), "{o}: {e}");
        }
        // The before side of an escrow counts too.
        let t = vec![modify(h(1), escrow(json!("0")), escrow(json!("5")))];
        assert!(run::<NoZeroEscrow>(&s, &t, &txn("AccountSet", "10"), "tesSUCCESS", 10).is_err());
    }

    #[test]
    fn no_zero_escrow_overwrite_is_fixed_only_by_fix_cleanup_3_1_3() {
        // rippled's regression: OutstandingAmount above the maximum, LockedAmount valid and below it.
        let over = (MAX_MPTOKEN_AMOUNT + 1).to_string();
        let t = vec![create(h(1), issuance(Some(&over), Some("10")))];
        let on = state_with(&["fixCleanup3_1_3"]);
        assert!(run::<NoZeroEscrow>(&on, &t, &txn("AccountSet", "10"), "tesSUCCESS", 10).is_err());
        let off = state_with(&[]);
        assert!(run::<NoZeroEscrow>(&off, &t, &txn("AccountSet", "10"), "tesSUCCESS", 10).is_ok());
        // Without the fix, a later issuance's good locked result also clears an earlier bad escrow (visit order).
        let t = vec![create(h(1), escrow(json!("0"))), create(h(2), issuance(Some("100"), Some("10")))];
        assert!(run::<NoZeroEscrow>(&off, &t, &txn("AccountSet", "10"), "tesSUCCESS", 10).is_ok());
        assert!(run::<NoZeroEscrow>(&on, &t, &txn("AccountSet", "10"), "tesSUCCESS", 10).is_err());
        // A bad locked result fails either way.
        let t = vec![create(h(1), issuance(Some("1"), Some("10")))];
        assert!(run::<NoZeroEscrow>(&off, &t, &txn("AccountSet", "10"), "tesSUCCESS", 10).is_err());
    }

    // ---- AccountRootsNotDeleted ---------------------------------------------------------------------------

    fn del_root(a: &[u8; 20]) -> Touch {
        delete(keylet::account_root_key(a), root(a, "100"), root(a, "0"))
    }

    #[test]
    fn roots_not_deleted_passes_allowed_deletions() {
        let s = state_with(&[]);
        assert!(run::<AccountRootsNotDeleted>(&s, &[del_root(&A1)], &txn("AccountDelete", "10"), "tesSUCCESS", 10).is_ok());
        assert!(run::<AccountRootsNotDeleted>(&s, &[del_root(&A1)], &txn("AMMDelete", "10"), "tesSUCCESS", 10).is_ok());
        assert!(run::<AccountRootsNotDeleted>(&s, &[del_root(&A1)], &txn("AMMWithdraw", "10"), "tesSUCCESS", 10).is_ok());
        assert!(run::<AccountRootsNotDeleted>(&s, &[], &txn("AMMWithdraw", "10"), "tesSUCCESS", 10).is_ok());
        assert!(run::<AccountRootsNotDeleted>(&s, &[del_root(&A1)], &txn("AMMClawback", "10"), "tesSUCCESS", 10).is_ok());
        // A tec AccountDelete deletes nothing.
        assert!(run::<AccountRootsNotDeleted>(&s, &[], &txn("AccountDelete", "10"), "tecHAS_OBLIGATIONS", 10).is_ok());
        assert!(run::<AccountRootsNotDeleted>(&s, &[], &txn("Payment", "10"), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn roots_not_deleted_fails_like_rippled() {
        let s = state_with(&[]);
        let e = run::<AccountRootsNotDeleted>(&s, &[del_root(&A1)], &txn("Payment", "10"), "tesSUCCESS", 10).unwrap_err();
        assert!(e.starts_with("an account root was deleted"), "{e}");
        let e = run::<AccountRootsNotDeleted>(&s, &[], &txn("AccountDelete", "10"), "tesSUCCESS", 10).unwrap_err();
        assert!(e.starts_with("account deletion succeeded without deleting an account"), "{e}");
        let e = run::<AccountRootsNotDeleted>(&s, &[del_root(&A1), del_root(&A2)], &txn("VaultDelete", "10"), "tesSUCCESS", 10)
            .unwrap_err();
        assert!(e.starts_with("account deletion succeeded but deleted multiple accounts"), "{e}");
        // AMMWithdraw may delete one, not two; a tec one may delete none.
        assert!(run::<AccountRootsNotDeleted>(&s, &[del_root(&A1), del_root(&A2)], &txn("AMMWithdraw", "10"), "tesSUCCESS", 10).is_err());
        assert!(run::<AccountRootsNotDeleted>(&s, &[del_root(&A1)], &txn("AMMWithdraw", "10"), "tecAMM_BALANCE", 10).is_err());
    }

    // ---- AccountRootsDeletedClean -------------------------------------------------------------------------

    fn clean_del(a: &[u8; 20], after: Value) -> Touch {
        delete(keylet::account_root_key(a), root(a, "100"), after)
    }

    fn adel() -> crate::ledger::transactor::TxFields {
        txn("AccountDelete", "10")
    }

    #[test]
    fn deleted_clean_passes_a_clean_deletion() {
        let s = state_with(&["fixCleanup3_2_0"]);
        assert!(run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, root(&A1, "0"))], &adel(), "tesSUCCESS", 10).is_ok());
        // An object of another type at a direct keylet is not "left behind" (rippled's typed read).
        let mut s = state_with(&["fixCleanup3_2_0"]);
        put(&mut s, keylet::did_key(&A1), &json!({"LedgerEntryType": "Ticket"}));
        assert!(run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, root(&A1, "0"))], &adel(), "tesSUCCESS", 10).is_ok());
        // Another account's NFT page is not this one's.
        let mut s = state_with(&["fixCleanup3_2_0"]);
        let mut k = keylet::nftoken_page_key(&A2);
        k.0[31] = 7;
        put(&mut s, k, &json!({"LedgerEntryType": "NFTokenPage"}));
        assert!(run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, root(&A1, "0"))], &adel(), "tesSUCCESS", 10).is_ok());
        // The owner directory deleted by the same transaction is gone.
        let mut s = state_with(&["fixCleanup3_2_0"]);
        let dir = json!({"LedgerEntryType": "DirectoryNode", "Owner": acct_hex(&A1)});
        put(&mut s, keylet::owner_dir_key(&A1), &dir);
        let t = vec![clean_del(&A1, root(&A1, "0")), delete(keylet::owner_dir_key(&A1), dir.clone(), dir)];
        assert!(run::<AccountRootsDeletedClean>(&s, &t, &adel(), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn deleted_clean_fails_on_balance_owner_count_and_sponsorship_fields() {
        let s = state_with(&["fixCleanup3_2_0"]);
        let e = run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, root(&A1, "5"))], &adel(), "tesSUCCESS", 10).unwrap_err();
        assert!(e.starts_with("account deletion left behind a non-zero balance"), "{e}");
        let mut a = root(&A1, "0");
        a["OwnerCount"] = json!(1);
        let e = run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, a)], &adel(), "tesSUCCESS", 10).unwrap_err();
        assert!(e.starts_with("account deletion left behind a non-zero owner count"), "{e}");
        for (f, v) in [
            ("SponsoredOwnerCount", json!(1)),
            ("SponsoringOwnerCount", json!(1)),
            ("SponsoringAccountCount", json!(1)),
            ("Sponsor", json!(acct_hex(&A2))),
        ] {
            let mut a = root(&A1, "0");
            a[f] = v;
            let e = run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, a)], &adel(), "tesSUCCESS", 10).unwrap_err();
            assert!(e.starts_with("account deletion left behind a sponsorship field"), "{f}: {e}");
        }
    }

    #[test]
    fn deleted_clean_holds_a_soe_default_sponsorship_count_of_zero_absent() {
        let s = state_with(&["fixCleanup3_2_0"]);
        for f in ["SponsoredOwnerCount", "SponsoringOwnerCount", "SponsoringAccountCount"] {
            for zero in [json!(0), json!("0")] {
                let mut a = root(&A1, "0");
                a[f] = zero;
                assert!(run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, a)], &adel(), "tesSUCCESS", 10).is_ok(), "{f} 0");
            }
            let mut a = root(&A1, "0");
            a[f] = json!(1);
            assert!(run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, a)], &adel(), "tesSUCCESS", 10).is_err(), "{f} 1");
        }
    }

    #[test]
    fn deleted_clean_fails_on_each_direct_keylet_object() {
        let page_min = keylet::nftoken_page_key(&A1);
        let mut page_max = page_min;
        page_max.0[20..].fill(0xFF);
        for (key, ty) in [
            (keylet::owner_dir_key(&A1), "DirectoryNode"),
            (keylet::signers_key(&A1), "SignerList"),
            (page_min, "NFTokenPage"),
            (page_max, "NFTokenPage"),
            (keylet::did_key(&A1), "DID"),
        ] {
            let mut s = state_with(&["fixCleanup3_2_0"]);
            put(&mut s, key, &json!({"LedgerEntryType": ty}));
            let e = run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, root(&A1, "0"))], &adel(), "tesSUCCESS", 10).unwrap_err();
            assert!(e.starts_with(&format!("account deletion left behind a {ty} object")), "{ty}: {e}");
        }
    }

    #[test]
    fn deleted_clean_fails_on_a_middle_nft_page_and_created_objects() {
        // A page between min and max, found by succ.
        let mut s = state_with(&["fixCleanup3_2_0"]);
        let mut mid = keylet::nftoken_page_key(&A1);
        mid.0[25] = 0x42;
        put(&mut s, mid, &json!({"LedgerEntryType": "NFTokenPage"}));
        let e = run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, root(&A1, "0"))], &adel(), "tesSUCCESS", 10).unwrap_err();
        assert!(e.starts_with("account deletion left behind a NFTokenPage object"), "{e}");
        // One the same transaction created (only in the overlay).
        let s = state_with(&["fixCleanup3_2_0"]);
        let t = vec![clean_del(&A1, root(&A1, "0")), create(mid, json!({"LedgerEntryType": "NFTokenPage"}))];
        assert!(run::<AccountRootsDeletedClean>(&s, &t, &adel(), "tesSUCCESS", 10).is_err());
        // A page the transaction deleted is gone.
        let mut s = state_with(&["fixCleanup3_2_0"]);
        let page = json!({"LedgerEntryType": "NFTokenPage"});
        put(&mut s, mid, &page);
        let t = vec![clean_del(&A1, root(&A1, "0")), delete(mid, page.clone(), page)];
        assert!(run::<AccountRootsDeletedClean>(&s, &t, &adel(), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn deleted_clean_fails_when_a_pseudo_accounts_object_survives() {
        let amm_id = h(0xA4);
        let mut s = state_with(&["fixCleanup3_2_0"]);
        put(&mut s, amm_id, &json!({"LedgerEntryType": "AMM"}));
        let mut b = root(&A1, "100");
        b["AMMID"] = json!(key_hex(&amm_id));
        let mut a = root(&A1, "0");
        a["AMMID"] = json!(key_hex(&amm_id));
        let t = vec![delete(keylet::account_root_key(&A1), b.clone(), a.clone())];
        let e = run::<AccountRootsDeletedClean>(&s, &t, &txn("AMMWithdraw", "10"), "tesSUCCESS", 10).unwrap_err();
        assert!(e.starts_with("account deletion left behind a AMM object"), "{e}");
        // Deleted with it: clean.
        let t = vec![delete(keylet::account_root_key(&A1), b, a), delete(amm_id, json!({"LedgerEntryType": "AMM"}), json!({"LedgerEntryType": "AMM"}))];
        assert!(run::<AccountRootsDeletedClean>(&s, &t, &txn("AMMWithdraw", "10"), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn deleted_clean_only_fails_when_one_of_its_amendments_is_on() {
        let t = vec![clean_del(&A1, root(&A1, "5"))];
        assert!(run::<AccountRootsDeletedClean>(&state_with(&[]), &t, &adel(), "tesSUCCESS", 10).is_ok());
        for am in ["fixCleanup3_2_0", "Sponsor", "SingleAssetVault", "LendingProtocol"] {
            assert!(run::<AccountRootsDeletedClean>(&state_with(&[am]), &t, &adel(), "tesSUCCESS", 10).is_err(), "{am}");
        }
        // Not enforced: a left-behind object passes too.
        let mut s = state_with(&[]);
        put(&mut s, keylet::owner_dir_key(&A1), &json!({"LedgerEntryType": "DirectoryNode"}));
        assert!(run::<AccountRootsDeletedClean>(&s, &[clean_del(&A1, root(&A1, "0"))], &adel(), "tesSUCCESS", 10).is_ok());
    }

    // ---- LedgerEntryTypesMatch ----------------------------------------------------------------------------

    #[test]
    fn types_match_passes_every_known_type() {
        let s = state_with(&[]);
        assert_eq!(LEDGER_ENTRY_TYPES.len(), 31);
        let t: Vec<Touch> = LEDGER_ENTRY_TYPES
            .iter()
            .enumerate()
            .map(|(i, ty)| modify(h(i as u8 + 1), json!({"LedgerEntryType": ty}), json!({"LedgerEntryType": ty, "Flags": 1})))
            .collect();
        assert!(run::<LedgerEntryTypesMatch>(&s, &t, &txn("AccountSet", "10"), "tesSUCCESS", 10).is_ok());
        let t = vec![delete(h(1), json!({"LedgerEntryType": "Offer"}), json!({"LedgerEntryType": "Offer"}))];
        assert!(run::<LedgerEntryTypesMatch>(&s, &t, &txn("OfferCancel", "10"), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn types_match_fails_on_a_changed_or_unknown_type() {
        let s = state_with(&[]);
        let t = vec![modify(keylet::account_root_key(&A1), root(&A1, "10"), json!({"LedgerEntryType": "Ticket"}))];
        let e = run::<LedgerEntryTypesMatch>(&s, &t, &txn("AccountSet", "0"), "tesSUCCESS", 0).unwrap_err();
        assert!(e.starts_with("ledger entry type mismatch"), "{e}");
        for bad in [json!({"LedgerEntryType": "Nickname"}), json!({"LedgerEntryType": "GeneratorMap"}), json!({"Flags": 0})] {
            let e = run::<LedgerEntryTypesMatch>(&s, &[create(h(9), bad.clone())], &txn("AccountSet", "0"), "tesSUCCESS", 0).unwrap_err();
            assert!(e.starts_with("invalid ledger entry type added"), "{bad}: {e}");
        }
    }

    #[test]
    fn decimal_sign_reads_iou_values() {
        assert_eq!(decimal_sign("0"), Some(Ordering::Equal));
        assert_eq!(decimal_sign("-0.000"), Some(Ordering::Equal));
        assert_eq!(decimal_sign("1e-81"), Some(Ordering::Greater));
        assert_eq!(decimal_sign("-12.5E3"), Some(Ordering::Less));
        assert_eq!(decimal_sign("abc"), None);
    }
}
