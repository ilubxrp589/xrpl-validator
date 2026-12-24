//! Invariant checks ported from rippled 3.4.1 VaultInvariant.cpp, LoanBrokerInvariant.cpp and LoanInvariant.cpp
//! (src/libxrpl/tx/invariants/, include/xrpl/tx/invariants/).
//!
//! # Numbers
//!
//! The vault and lending fields (`AssetsTotal`, `DebtTotal`, `PrincipalOutstanding`, ...) are STNumbers, read with the
//! engine's own `tx::st_number` readers and compared with its `tx::number::Number`, rounded with its
//! `round_to_asset` / `scale`. A Number's precision is the thread's mantissa scale, which rippled sets from the
//! ledger's rules (Large330 once SingleAssetVault or LendingProtocol is on); `visit` therefore only records raw
//! values, and every Number is built in `finalize` under `amendments::number_scale_guard` for this ledger. Every
//! operation runs at ToNearest, rippled's default thread rounding mode, unless rippled names another.
//!
//! # Failures
//!
//! A rippled `JLOG(fatal) ... return false` is an `Err(message)`. A Number or STAmount throw inside a check (an
//! amount outside its asset's range) is an `Err` too: rippled's runner treats an exception in an invariant as a
//! failed invariant.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;
use xrpl_core::types::Hash256;

use super::util::*;
use super::{Change, Ctx, Invariant, View};
use crate::ledger::amendments::number_scale_guard;
use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::tx::holding::asset_issuer;
use crate::tx::lending_helpers::assets_total_scale;
use crate::tx::mpt::{dec_field, parse_asset, HeldAsset, MAX_MPT_AMOUNT};
use crate::tx::number::{Number, Rounding};
use crate::tx::offer::{decode20, signed_value};
use crate::tx::protocol::{VaultKind, VaultPhase, LOAN_REDEMPTION_BUFFER};
use crate::tx::st_number::{number_field, round_to_asset, scale, Amount};
use crate::tx::vault_helpers::{is_valid_closed_ended_gap, vault_kind, vault_phase_of};

// ---------------------------------------------------------------------------
// Shared readers
// ---------------------------------------------------------------------------

type R<T> = Result<T, String>;

const NEAREST: Rounding = Rounding::ToNearest;
/// `STAmount::kMaxOffset`: the scale `computeCoarsestScale` answers when no delta carries one.
const IOU_MAX_OFFSET: i32 = 80;
/// The exponent of a zero IOU `STAmount` (`canonicalize` sets -100).
const IOU_ZERO_EXPONENT: i32 = -100;

/// Loan flags (LedgerFormats.h:205-207).
const LSF_LOAN_DEFAULT: u32 = 0x0001_0000;
const LSF_LOAN_IMPAIRED: u32 = 0x0002_0000;
const LSF_LOAN_OVERPAYMENT: u32 = 0x0004_0000;
/// `spfSponsorFee` (TxFlags.h:458).
const SPF_SPONSOR_FEE: u32 = 1;

fn arith<E: std::fmt::Debug>(e: E) -> String {
    format!("arithmetic error {e:?} while checking (rippled throws, which fails the invariant)")
}

fn hex_key(k: &Hash256) -> String {
    hex::encode_upper(k.0)
}

/// An account field (40-char hex or an r-address).
fn account(v: &Value, field: &str) -> Option<[u8; 20]> {
    v.get(field)?.as_str().and_then(decode20)
}

/// A UInt256 field.
fn hash(v: &Value, field: &str) -> Option<Hash256> {
    let b = hex::decode(v.get(field)?.as_str()?).ok()?;
    Some(Hash256(b.as_slice().try_into().ok()?))
}

/// A UInt192 field (an MPTID).
fn mptid(v: &Value, field: &str) -> Option<[u8; 24]> {
    let b = hex::decode(v.get(field)?.as_str()?).ok()?;
    b.as_slice().try_into().ok()
}

/// A UInt32 field written as a number (or, defensively, a decimal string).
fn u32_field(v: &Value, field: &str) -> Option<u32> {
    u32_of(v, field).or_else(|| v.get(field)?.as_str()?.parse().ok())
}

/// `view.read(keylet)`: rippled's typed keylet read answers nothing when the entry at the key is another type.
fn read_typed(view: &View<'_>, key: &Hash256, ty: &str) -> Option<Value> {
    view.read(key).filter(|v| entry_type(v) == Some(ty))
}

/// `isPseudoAccount(sle)` (AccountRootHelpers.cpp:549-557): an AccountRoot carrying any `kSmdPseudoAccount` field
/// (sfields.macro: AMMID, VaultID, LoanBrokerID).
fn is_pseudo_account(root: &Value) -> bool {
    entry_type(root) == Some("AccountRoot") && crate::tx::misc::is_pseudo_root(root)
}

/// `Asset::integral()`: XRP and MPT.
fn integral(asset: &HeldAsset) -> bool {
    !matches!(asset, HeldAsset::Iou { .. })
}

fn number_of_int(v: i128) -> R<Number> {
    Number::from_parts(v < 0, v.unsigned_abs(), 0, NEAREST).map_err(arith)
}

fn sub(a: Number, b: Number) -> R<Number> {
    a.sub(b, NEAREST).map_err(arith)
}

fn add(a: Number, b: Number) -> R<Number> {
    a.add(b, NEAREST).map_err(arith)
}

/// `Number{1, scale}` / `Number{-1, scale}`.
fn unit(mantissa: i64, at: i32) -> R<Number> {
    Number::new(mantissa, at, NEAREST).map_err(arith)
}

/// `roundToAsset(asset, value, scale)` at the thread's (ToNearest) mode.
fn round(asset: HeldAsset, value: Number, at: i32) -> R<Number> {
    round_to_asset(asset, value, at, NEAREST).map_err(arith)
}

/// `scale(number, asset)` (STAmount.h:793-796).
fn scale_of(n: Number, asset: HeldAsset) -> R<i32> {
    scale(n, asset, NEAREST).map_err(arith)
}

/// `STNumber` field, zero when absent (`sle->at(sfField)`). Must run under the ledger's scale guard.
fn num(v: &Value, field: &str) -> Number {
    number_field(v, field)
}

/// The engine's rule clock: the sandbox's base header (the parent ledger), as every transactor's expiry test reads it.
fn phase_of(cx: &Ctx<'_>, kind: Option<u8>, sub_date: Option<u32>, red_date: Option<u32>) -> VaultPhase {
    vault_phase_of(&Sandbox::new(cx.view.base()), kind, sub_date, red_date)
}

/// rippled's `Transactor::getFeePayer` pieces (Transactor.cpp:1380-1420, STTx.cpp:660-680).
fn initiator(cx: &Ctx<'_>) -> [u8; 20] {
    cx.tx.delegate().unwrap_or(cx.tx.account)
}

/// The sponsor when the transaction's fee is sponsored (`isFeeSponsored`, SponsorHelpers.h:32-35).
fn fee_sponsor(cx: &Ctx<'_>) -> Option<[u8; 20]> {
    let sponsor = account(&cx.tx.fields, "Sponsor")?;
    let flags = u32_field(&cx.tx.fields, "SponsorFlags").unwrap_or(0);
    (flags & SPF_SPONSOR_FEE != 0).then_some(sponsor)
}

/// `keylet::sponsorship(sponsor, sponsee)` (Indexes.cpp:353-356): namespace '>' then both accounts.
fn sponsorship_key(sponsor: &[u8; 20], sponsee: &[u8; 20]) -> Hash256 {
    let mut buf = [0u8; 42];
    buf[..2].copy_from_slice(&[0x00, b'>']);
    buf[2..22].copy_from_slice(sponsor);
    buf[22..].copy_from_slice(sponsee);
    crate::shamap::hash::sha512_half(&buf)
}

/// `STTx::getFeePayerID()`.
fn fee_payer_id(cx: &Ctx<'_>) -> [u8; 20] {
    fee_sponsor(cx).unwrap_or_else(|| initiator(cx))
}

/// `ValidVault::feePayerAccountRoot` (VaultInvariant.cpp:239-246): the AccountRoot whose balance paid the fee; none
/// for a pre-funded sponsorship (the fee came out of the Sponsorship object).
fn fee_payer_account_root(cx: &Ctx<'_>) -> Option<[u8; 20]> {
    if let Some(sponsor) = fee_sponsor(cx) {
        if cx.view.read(&sponsorship_key(&sponsor, &initiator(cx))).is_some() {
            return None;
        }
        return Some(sponsor);
    }
    Some(initiator(cx))
}

fn join(errs: Vec<String>) -> String {
    errs.join("; ")
}

// ---------------------------------------------------------------------------
// ValidVault
// ---------------------------------------------------------------------------

/// A balance as `visitEntry` reads it, kept raw until `finalize` can build Numbers at the ledger's scale.
#[derive(Clone, Copy, Debug)]
enum Bal {
    /// XRP drops or MPT units (`static_cast<std::int64_t>` of the UInt64).
    Int(i128),
    /// A trust line's `sfBalance`.
    Iou { negative: bool, mantissa: u128, exponent: i32 },
}

impl Bal {
    /// The balance as a Number and its STAmount exponent (0 for integers; -100 for a zero IOU).
    fn number(self) -> R<(Number, i32)> {
        match self {
            Bal::Int(v) => Ok((number_of_int(v)?, 0)),
            Bal::Iou { negative, mantissa, exponent } => {
                let any_iou = HeldAsset::Iou { currency: [0xFF; 20], issuer: [0xFF; 20] };
                let a = Amount::new(any_iou, mantissa, exponent, negative, NEAREST).map_err(arith)?;
                Ok((a.number(), if a.is_zero() { IOU_ZERO_EXPONENT } else { a.exponent }))
            }
        }
    }
}

/// One touched balance-holding entry: VaultInvariant.cpp:96-204.
#[derive(Clone, Copy, Debug)]
struct RawDelta {
    before: Option<Bal>,
    after: Option<Bal>,
    sign: i8,
}

/// `ValidVault::DeltaInfo`.
#[derive(Clone, Copy, Debug)]
struct DeltaInfo {
    delta: Number,
    scale: Option<i32>,
}

impl RawDelta {
    /// The delta rippled's `visitEntry` stores: (before − after) × sign, with the coarsest exponent for a trust line.
    fn info(&self) -> R<DeltaInfo> {
        let mut delta = Number::ZERO;
        let mut at: Option<i32> = None;
        if let Some(b) = self.before {
            let (n, s) = b.number()?;
            delta = n;
            at = Some(s);
        }
        if let Some(a) = self.after {
            let (n, s) = a.number()?;
            delta = sub(delta, n)?;
            match a {
                Bal::Int(_) => at = Some(0),
                Bal::Iou { .. } => {
                    if at.is_none_or(|x| s > x) {
                        at = Some(s);
                    }
                }
            }
        }
        if self.sign < 0 {
            delta = delta.negated();
        }
        Ok(DeltaInfo { delta, scale: at })
    }
}

/// `ValidVault::Shares` (VaultInvariant.cpp:72-84): the issuance's MPTID (from Sequence and Issuer), its
/// outstanding amount and maximum.
#[derive(Clone, Copy, Debug)]
struct Shares {
    id: [u8; 24],
    issuer: [u8; 20],
    total: u64,
    maximum: u64,
}

impl Shares {
    fn make(v: &Value) -> Shares {
        let issuer = account(v, "Issuer").unwrap_or([0; 20]);
        let seq = u32_field(v, "Sequence").unwrap_or(0);
        let mut id = [0u8; 24];
        id[..4].copy_from_slice(&seq.to_be_bytes());
        id[4..].copy_from_slice(&issuer);
        let maximum = if v.get("MaximumAmount").is_some() { dec_field(v, "MaximumAmount") } else { MAX_MPT_AMOUNT };
        Shares { id, issuer, total: dec_field(v, "OutstandingAmount"), maximum }
    }
}

/// `ValidVault::Vault` (VaultInvariant.cpp:51-70).
#[derive(Clone, Debug)]
struct VaultInfo {
    key: Hash256,
    asset: HeldAsset,
    pseudo: [u8; 20],
    owner: [u8; 20],
    share: [u8; 24],
    total: Number,
    available: Number,
    maximum: Number,
    loss: Number,
    kind: Option<u8>,
    sub_date: Option<u32>,
    red_date: Option<u32>,
    /// `sfLEVersion` 2 (3.5.0): counted by its parts.
    by_parts: bool,
    deployed: Number,
    income: Number,
    /// AlphaNet's classes of debt.
    classes: Vec<Class>,
}

/// `ValidVault::Tranche` (AlphaNet, `StructuredCredit`).
#[derive(Clone, Debug, PartialEq)]
struct Class {
    share: [u8; 24],
    terms: (Option<u32>, Option<u32>),
    owed: (Number, Number),
}

impl VaultInfo {
    fn make(key: &Hash256, v: &Value) -> R<VaultInfo> {
        let asset = v
            .get("Asset")
            .and_then(parse_asset)
            .ok_or_else(|| format!("vault {} has no readable Asset", hex_key(key)))?;
        Ok(VaultInfo {
            key: *key,
            asset,
            pseudo: account(v, "Account").unwrap_or([0; 20]),
            owner: account(v, "Owner").unwrap_or([0; 20]),
            share: mptid(v, "ShareMPTID").unwrap_or([0; 24]),
            total: num(v, "AssetsTotal"),
            available: num(v, "AssetsAvailable"),
            maximum: num(v, "AssetsMaximum"),
            loss: num(v, "LossUnrealized"),
            kind: u32_field(v, "VaultKind").map(|k| k as u8),
            sub_date: u32_field(v, "SubscriptionDate"),
            red_date: u32_field(v, "RedemptionDate"),
            by_parts: u32_field(v, "LEVersion") == Some(2),
            deployed: num(v, "AssetsDeployed"),
            income: num(v, "YieldUnrealized"),
            classes: v["Tranches"].as_array().into_iter().flatten().map(|t| &t["Tranche"]).map(|t| Class {
                share: mptid(t, "ShareMPTID").unwrap_or([0; 24]),
                terms: (u32_field(t, "InterestRate"), u32_field(t, "SubordinationMinimum")),
                owed: (num(t, "PrincipalOutstanding"), num(t, "InterestAccrued")),
            }).collect(),
        })
    }

    /// `ValidVault::isVaultEmpty`.
    fn is_empty(&self) -> bool {
        self.available.is_zero() && self.total.is_zero()
    }
}

/// `DeltaInfo::makeDelta` (VaultInvariant.cpp:1366-1372).
fn make_delta(before: Number, after: Number, asset: HeldAsset) -> R<DeltaInfo> {
    Ok(DeltaInfo { delta: sub(after, before)?, scale: Some(scale_of(after, asset)?.max(scale_of(before, asset)?)) })
}

/// `ValidVault::computeCoarsestScale` (VaultInvariant.cpp:1374-1385): the largest scale; a missing scale is below
/// every other, and all missing is `kMaxOffset`.
fn coarsest(numbers: &[DeltaInfo]) -> i32 {
    if numbers.is_empty() {
        return 0;
    }
    numbers.iter().map(|d| d.scale).max().flatten().unwrap_or(IOU_MAX_OFFSET)
}

/// `agreesWithinOneUnit` (VaultInvariant.cpp:360-368).
fn agrees_within_one_unit(lhs: Number, rhs: Number, asset: HeldAsset, at: i32) -> R<bool> {
    if integral(&asset) {
        return Ok(lhs == rhs);
    }
    Ok(sub(lhs, rhs)?.abs() <= unit(1, at)?)
}

/// `lessOrEqualPlusOneUnit` (VaultInvariant.cpp:375-381).
fn less_or_equal_plus_one_unit(lhs: Number, rhs: Number, asset: HeldAsset, at: i32) -> R<bool> {
    if integral(&asset) {
        return Ok(lhs <= rhs);
    }
    Ok(lhs <= add(rhs, unit(1, at)?)?)
}

/// rippled `ValidVault` (VaultInvariant.cpp:86-1385; visitEntry :86-205, finalize :411-1364): a vault and its share
/// issuance stay consistent, and only the vault transactions (plus LoanSet / LoanPay / LoanManage) may touch a
/// vault, each moving assets and shares the way it should.
///
/// Gates: everything is enforced only under SingleAssetVault (rippled's `return !enforce`), except the three
/// emptiness checks of a deleted vault (:499-519), which rippled returns unconditionally. fixCleanup3_2_0 (the
/// posterior rounding scale, zero-rounded IOU withdrawals), fixCleanup3_4_0 (one-unit IOU tolerance, fee
/// add-back for the real fee payer, negative LossUnrealized, VaultSet cap, zero-value withdrawals), and
/// LendingProtocolV1_1 (moves the vault-immutability check to NoModifiedUnmodifiableFields).
#[derive(Default)]
pub struct ValidVault {
    after_vaults: Vec<(Hash256, Value)>,
    before_vaults: Vec<(Hash256, Value)>,
    after_mpts: Vec<Shares>,
    before_mpts: Vec<Shares>,
    deltas: HashMap<Hash256, RawDelta>,
}

/// A ValidVault failure: `Gated` ones count only under SingleAssetVault (`return !enforce`).
enum Fail {
    Gated(String),
    Always(String),
}

impl From<String> for Fail {
    fn from(s: String) -> Self {
        Fail::Always(s)
    }
}

fn gated<T>(msg: String) -> Result<T, Fail> {
    Err(Fail::Gated(msg))
}

/// `hasPrivilege(tx, Privilege::MustModifyVault)` (transactions.macro:771-1023).
fn must_modify_vault(tt: &str) -> bool {
    matches!(
        tt,
        "VaultCreate" | "VaultSet" | "VaultDelete" | "VaultDeposit" | "VaultWithdraw" | "VaultClawback" | "LoanSet" | "LoanPay"
            // AlphaNet's.
            | "VaultTrade" | "LoanTransfer"
    )
}

/// The flags of AlphaNet's `LoanPay`: collateral added or taken back, and somebody repaying for it. No other network takes them.
const COLLATERAL_MOVES: u32 = 0x0008_0000 | 0x0010_0000;
const LIQUIDATE: u32 = 0x0020_0000;

fn loan_pay_says(cx: &Ctx<'_>, any: u32) -> bool {
    cx.tx.tx_type == "LoanPay" && flags(&cx.tx.fields) & any != 0
}

/// The balance a raw entry holds (VaultInvariant.cpp:105-191).
fn raw_balance(v: &Value) -> Option<(Bal, i8)> {
    match entry_type(v)? {
        "MPTokenIssuance" => Some((Bal::Int(dec_field(v, "OutstandingAmount") as i64 as i128), 1)),
        "MPToken" => Some((Bal::Int(dec_field(v, "MPTAmount") as i64 as i128), -1)),
        "AccountRoot" => Some((Bal::Int(drops(v, "Balance").unwrap_or(0)), -1)),
        "RippleState" => {
            let balance = v.get("Balance")?;
            let (negative, (mantissa, exponent)) = signed_value(balance);
            Some((Bal::Iou { negative, mantissa, exponent }, -1))
        }
        _ => None,
    }
}

/// `ValidVault::deltaAssets` (VaultInvariant.cpp:207-237), and `holdingDelta` of AlphaNet's `ValidLoanBroker`.
fn delta_assets(deltas: &HashMap<Hash256, RawDelta>, asset: &HeldAsset, id: &[u8; 20]) -> R<Option<DeltaInfo>> {
    let at = |key: &Hash256| deltas.get(key).map(RawDelta::info).transpose();
    match asset {
        HeldAsset::Xrp => at(&keylet::account_root_key(id)),
        HeldAsset::Iou { currency, issuer } => {
            let mut r = at(&keylet::ripple_state_key(id, issuer, currency))?;
            if let Some(d) = r.as_mut() {
                if id > issuer {
                    d.delta = d.delta.negated();
                }
            }
            Ok(r)
        }
        HeldAsset::Mpt(m) => at(&keylet::mptoken_key(&keylet::mpt_issuance_key(m), id)),
    }
}

impl ValidVault {
    fn delta(&self, key: &Hash256) -> R<Option<DeltaInfo>> {
        self.deltas.get(key).map(RawDelta::info).transpose()
    }

    /// `ValidVault::deltaAssets` (VaultInvariant.cpp:207-237).
    fn delta_assets(&self, asset: &HeldAsset, id: &[u8; 20]) -> R<Option<DeltaInfo>> {
        delta_assets(&self.deltas, asset, id)
    }

    /// `finalizeLoanTransfer` (AlphaNet): a loan goes from one vault to another, which pays for it out of what it has at hand.
    fn judge_sale(&self) -> R<()> {
        if self.before_vaults.len() != 2 || self.after_vaults.len() != 2 {
            return Err("loan transfer must change exactly two vaults".to_string());
        }
        let after = self.after_vaults.iter().map(|(k, v)| VaultInfo::make(k, v)).collect::<R<Vec<_>>>()?;
        let before = self.before_vaults.iter().map(|(k, v)| VaultInfo::make(k, v)).collect::<R<Vec<_>>>()?;
        let asset = after[0].asset;
        let (mut cash, mut income, mut errs) = (Number::ZERO, Number::ZERO, Vec::new());
        for a in &after {
            let Some(b) = before.iter().find(|b| b.key == a.key).filter(|_| a.asset == asset) else {
                return Err("loan transfer must be between two vaults of one asset".to_string());
            };
            if a.total != b.total || a.loss != b.loss {
                errs.push("loan transfer must not change assets total or loss unrealized".to_string());
            }
            let paid = make_delta(b.available, a.available, asset)?;
            cash = add(cash, paid.delta)?;
            let moved = self.delta_assets(&asset, &a.pseudo)?;
            let at = coarsest(&[paid, moved.unwrap_or(DeltaInfo { delta: Number::ZERO, scale: Some(0) })]);
            if !moved.map_or(Ok(false), |m| agrees_within_one_unit(paid.delta, m.delta, asset, at))? {
                errs.push("loan transfer must change assets available by the balance change".to_string());
            }
            if a.by_parts {
                if a.deployed < Number::ZERO || sub(a.deployed, b.deployed)? != paid.delta.negated() {
                    errs.push("loan transfer must change assets deployed against assets available".to_string());
                }
                if a.income < Number::ZERO {
                    errs.push("loan transfer made yield unrealized negative".to_string());
                }
                income = add(income, sub(a.income, b.income)?)?;
            }
        }
        if !income.is_zero() || !cash.is_zero() {
            errs.push("loan transfer must move cash and yield from one vault to the other".to_string());
        }
        if errs.is_empty() { Ok(()) } else { Err(join(errs)) }
    }

    /// `ValidVault::deltaAssetsForParty` (VaultInvariant.cpp:248-294).
    fn delta_assets_for_party(&self, cx: &Ctx<'_>, asset: &HeldAsset, id: &[u8; 20], fix340: bool) -> R<Option<DeltaInfo>> {
        let Some(mut d) = self.delta_assets(asset, id)? else { return Ok(None) };
        if !matches!(asset, HeldAsset::Xrp) {
            return Ok(Some(d));
        }
        let fee = number_of_int(cx.fee_drops as i128)?;
        if !fix340 {
            if *id != cx.tx.account || fee_payer_id(cx) != *id {
                return Ok(Some(d));
            }
            d.delta = add(d.delta, fee)?;
            return Ok(if d.delta.is_zero() { None } else { Some(d) });
        }
        if fee_payer_account_root(cx) == Some(*id) {
            d.delta = add(d.delta, fee)?;
        }
        Ok(if d.delta.is_zero() { None } else { Some(d) })
    }

    /// `ValidVault::deltaShares` (VaultInvariant.cpp:296-307).
    fn delta_shares(&self, vault: &VaultInfo, id: &[u8; 20], share: &[u8; 24]) -> R<Option<DeltaInfo>> {
        let issuance = keylet::mpt_issuance_key(share);
        if *id == vault.pseudo {
            self.delta(&issuance)
        } else {
            self.delta(&keylet::mptoken_key(&issuance, id))
        }
    }

    /// `ValidVault::computeVaultMinScale` (VaultInvariant.cpp:385-409).
    fn min_scale(vault_delta: &DeltaInfo, av: &VaultInfo, bv: &VaultInfo, fix320: bool) -> R<i32> {
        if fix320 {
            return scale_of(av.total, av.asset);
        }
        let total = make_delta(bv.total, av.total, av.asset)?;
        let available = make_delta(bv.available, av.available, av.asset)?;
        Ok(coarsest(&[*vault_delta, total, available]))
    }

    /// The totals and available checks that close a deposit, withdrawal or clawback (e.g. :979-1001).
    fn totals_add_up(
        errs: &mut Vec<String>,
        av: &VaultInfo,
        bv: &VaultInfo,
        vault_delta: Number,
        exact: Number,
        min_scale: i32,
        fix340: bool,
        verb: &str,
    ) -> R<()> {
        let asset = av.asset;
        // 3.5.0: a vault counted by its parts has its cash to the last digit, and its total from its parts.
        if av.by_parts {
            if sub(av.available, bv.available)? != exact {
                errs.push(format!("{verb} and assets available must add up"));
            }
            return Ok(());
        }
        let total_delta = round(asset, sub(av.total, bv.total)?, min_scale)?;
        let total_ok =
            if fix340 { agrees_within_one_unit(total_delta, vault_delta, asset, min_scale)? } else { total_delta == vault_delta };
        if !total_ok {
            errs.push(format!("{verb} and assets outstanding must add up"));
        }
        let available_delta = round(asset, sub(av.available, bv.available)?, min_scale)?;
        let available_ok = if fix340 {
            agrees_within_one_unit(available_delta, vault_delta, asset, min_scale)?
        } else {
            available_delta == vault_delta
        };
        if !available_ok {
            errs.push(format!("{verb} and assets available must add up"));
        }
        Ok(())
    }

    fn judge(&self, cx: &Ctx<'_>) -> Result<(), Fail> {
        let view = cx.view;
        let tx = cx.tx;
        let tt = tx.tx_type.as_str();
        let fix340 = view.enabled("fixCleanup3_4_0");
        let fix320 = view.enabled("fixCleanup3_2_0");
        let must_modify = must_modify_vault(tt);
        // Privilege::MayModifyVault (transactions.macro:1010).
        let may_modify = matches!(tt, "LoanManage" | "CouponPay" | "VaultManagerSet" | "VaultMark" | "VaultManagerClaim");

        if self.after_vaults.is_empty() && self.before_vaults.is_empty() {
            if must_modify && !loan_pay_says(cx, COLLATERAL_MOVES) {
                return gated(format!("vault operation {tt} succeeded without modifying a vault"));
            }
            return Ok(());
        }
        let any_key = self.after_vaults.first().or(self.before_vaults.first()).map(|(k, _)| hex_key(k)).unwrap_or_default();
        if !(must_modify || may_modify) {
            return gated(format!("vault {any_key} updated by a wrong transaction type ({tt})"));
        }
        if tt == "LoanTransfer" {
            return self.judge_sale().map_err(Fail::Gated);
        }
        if self.before_vaults.len() > 1 || self.after_vaults.len() > 1 {
            return gated(format!("vault operation {tt} updated more than a single vault"));
        }

        // VaultDelete: the only vault operation without an "after" (:462-520).
        if self.after_vaults.is_empty() {
            let (key, before) = &self.before_vaults[0];
            if tt != "VaultDelete" {
                return gated(format!("vault {} deleted by a wrong transaction type ({tt})", hex_key(key)));
            }
            let bv = VaultInfo::make(key, before)?;
            let Some(deleted_shares) = self.before_mpts.iter().find(|s| s.id == bv.share) else {
                return gated(format!("deleted vault {} must also delete shares", hex_key(key)));
            };
            let mut errs = Vec::new();
            if deleted_shares.total != 0 {
                errs.push("deleted vault must have no shares outstanding".to_string());
            }
            if !bv.total.is_zero() {
                errs.push("deleted vault must have no assets outstanding".to_string());
            }
            if !bv.available.is_zero() {
                errs.push("deleted vault must have no assets available".to_string());
            }
            if bv.classes.iter().any(|c| view.read(&keylet::mpt_issuance_key(&c.share)).is_some()) {
                errs.push("deleted vault must also delete every tranche issuance".to_string());
            }
            if !bv.classes.is_empty() || view.enabled("StructuredCredit") {
                let of_class = |s: &Shares| bv.classes.iter().any(|c| c.share == s.id);
                let gone: Vec<&Shares> = self.before_mpts.iter().filter(|s| view.read(&keylet::mpt_issuance_key(&s.id)).is_none()).collect();
                if gone.iter().any(|s| of_class(s) && s.total != 0) {
                    errs.push("deleted tranche must have no shares outstanding".to_string());
                }
                if gone.len() != 1 + bv.classes.len() || gone.iter().any(|s| s.id != bv.share && !of_class(s)) {
                    errs.push("deleted vault must delete exactly its own issuances".to_string());
                }
            }
            // Not gated by `enforce` in rippled (:519).
            return if errs.is_empty() { Ok(()) } else { Err(Fail::Always(format!("vault {}: {}", hex_key(key), join(errs)))) };
        }
        if tt == "VaultDelete" {
            return gated(format!("vault deletion succeeded without deleting a vault ({any_key})"));
        }

        let (akey, aval) = &self.after_vaults[0];
        let av = VaultInfo::make(akey, aval)?;
        let bv = match self.before_vaults.first() {
            Some((k, v)) => Some(VaultInfo::make(k, v)?),
            None => None,
        };
        let vkey = hex_key(akey);

        // :535-550: the vault's shares, touched or as the ledger holds them.
        let updated_shares = self.after_mpts.iter().find(|s| s.id == av.share).copied().or_else(|| {
            read_typed(view, &keylet::mpt_issuance_key(&av.share), "MPTokenIssuance").map(|v| Shares::make(&v))
        });

        let mut errs: Vec<String> = Vec::new();

        // :556-565: before LendingProtocolV1_1 the vault's identity is checked here.
        if let Some(bv) = &bv {
            if !view.enabled("LendingProtocolV1_1") && (av.asset != bv.asset || av.pseudo != bv.pseudo || av.share != bv.share) {
                errs.push("violation of vault immutable data".to_string());
            }
        }

        let Some(updated_shares) = updated_shares else {
            return gated(format!("updated vault {vkey} must have shares ({tt})"));
        };

        // AlphaNet's classes: the share a deposit, a withdrawal or a clawback deals in, and nobody else's terms or sums.
        let moves_shares = matches!(tt, "VaultDeposit" | "VaultWithdraw" | "VaultClawback");
        let dealt = if av.classes.is_empty() || !moves_shares { None } else { crate::tx::alphanet::vaults::class_of(aval, tx) };
        let dealt = dealt.map_or(av.share, |(share, _)| share);
        let out = |share: &[u8; 24]| {
            let touched = self.after_mpts.iter().find(|s| s.id == *share).copied();
            touched.or_else(|| read_typed(view, &keylet::mpt_issuance_key(share), "MPTokenIssuance").map(|v| Shares::make(&v))).map_or(0, |s| s.total)
        };
        let all_shares = av.classes.iter().fold(updated_shares.total, |n, c| n.saturating_add(out(&c.share)));
        if let Some(bv) = &bv {
            let terms = |v: &VaultInfo| v.classes.iter().map(|c| (c.share, c.terms)).collect::<Vec<_>>();
            if terms(&av) != terms(bv) {
                errs.push("tranche terms are immutable".to_string());
            } else if av.classes != bv.classes && !moves_shares {
                errs.push("tranche balances may change only in a deposit, withdrawal or clawback".to_string());
            }
        }
        if av.classes.iter().any(|c| c.owed.0 < Number::ZERO || c.owed.1 < Number::ZERO) {
            errs.push("tranche balances must not be negative".to_string());
        }
        if tt != "VaultCreate" && !av.classes.is_empty() {
            for share in av.classes.iter().map(|c| c.share).chain([av.share]) {
                let moved = self.delta(&keylet::mpt_issuance_key(&share))?.is_some_and(|d| !d.delta.is_zero());
                if moved && !(moves_shares && share == dealt) {
                    errs.push("shares of another class must not change".to_string());
                }
            }
        }

        if all_shares == 0 {
            if av.by_parts && !av.deployed.is_zero() {
                errs.push("updated zero sized vault must have no AssetsDeployed".to_string());
            }
            if !av.total.is_zero() {
                errs.push("updated zero sized vault must have no assets outstanding".to_string());
            }
            if !av.available.is_zero() {
                errs.push("updated zero sized vault must have no assets available".to_string());
            }
        } else if updated_shares.total > updated_shares.maximum {
            errs.push(format!("updated shares must not exceed maximum {}", updated_shares.maximum));
        }

        if av.available < Number::ZERO {
            errs.push("assets available must not be negative".to_string());
        }
        if av.available > av.total {
            errs.push("assets available must not be greater than assets outstanding".to_string());
        } else {
            let gap = sub(av.total, av.available)?;
            let exceeded = if av.by_parts {
                av.loss > av.deployed
            } else if !fix340 {
                av.loss > gap
            } else {
                let s = scale_of(av.total, av.asset)?;
                !less_or_equal_plus_one_unit(av.loss, gap, av.asset, s)?
            };
            if exceeded {
                errs.push("loss unrealized must not exceed the difference between assets outstanding and available".to_string());
            }
        }
        // 3.5.0, of a vault counted by its parts.
        if av.by_parts {
            let whole = |n, how| Amount::from_number(av.asset, n, how).map(|a| a.number()).map_err(arith);
            if av.deployed < Number::ZERO {
                errs.push("AssetsDeployed must not be negative".to_string());
            } else if whole(av.deployed, Rounding::ToNearest)? != av.deployed {
                errs.push("AssetsDeployed must be exactly representable at the vault asset's precision".to_string());
            }
            let sum = av.available.add(av.deployed, Rounding::Downward).map_err(arith)?;
            if av.total != whole(sum, Rounding::Downward)? {
                errs.push("stored AssetsTotal must equal AssetsAvailable plus AssetsDeployed, rounded Downward".to_string());
            }
            if av.income < Number::ZERO {
                errs.push("YieldUnrealized must not be negative".to_string());
            }
        }
        if fix340 && av.loss < Number::ZERO {
            errs.push("loss unrealized must not be negative".to_string());
        }
        if av.total < Number::ZERO {
            errs.push("assets outstanding must not be negative".to_string());
        }
        if av.maximum < Number::ZERO {
            errs.push("assets maximum must not be negative".to_string());
        }

        if bv.is_none() && tt != "VaultCreate" {
            return gated(format!("vault {vkey} created by a wrong transaction type ({tt})"));
        }
        if let Some(bv) = &bv {
            if av.loss != bv.loss && tt != "LoanManage" && tt != "LoanPay" {
                errs.push("vault transaction must not change loss unrealized".to_string());
            }
            if av.by_parts && !matches!(tt, "LoanSet" | "LoanPay" | "LoanManage") {
                if av.deployed != bv.deployed {
                    errs.push("vault transaction must not change AssetsDeployed".to_string());
                }
                if av.income != bv.income {
                    errs.push("vault transaction must not change yield unrealized".to_string());
                }
            }
        }

        let before_shares = bv.as_ref().and_then(|_| self.before_mpts.iter().find(|s| s.id == dealt).copied());
        if before_shares.is_none() && moves_shares {
            return gated(format!("vault operation {tt} on {vkey} succeeded without updating shares"));
        }

        self.judge_type(cx, tt, &dealt, &av, bv.as_ref(), &updated_shares, before_shares.as_ref(), fix320, fix340, &mut errs)?;

        if errs.is_empty() {
            Ok(())
        } else {
            gated(format!("{tt} on vault {vkey}: {}", join(errs)))
        }
    }

    /// The per-transaction-type checks (VaultInvariant.cpp:704-1353). An early `return false` there is an early
    /// return here after pushing its message.
    #[allow(clippy::too_many_arguments)]
    fn judge_type(
        &self,
        cx: &Ctx<'_>,
        tt: &str,
        dealt: &[u8; 24],
        av: &VaultInfo,
        bv: Option<&VaultInfo>,
        updated_shares: &Shares,
        before_shares: Option<&Shares>,
        fix320: bool,
        fix340: bool,
        errs: &mut Vec<String>,
    ) -> R<()> {
        let view = cx.view;
        let tx = cx.tx;
        let asset = av.asset;
        match tt {
            "VaultCreate" => {
                if bv.is_some() {
                    errs.push("create operation must not have updated a vault".to_string());
                }
                if !av.available.is_zero() || !av.total.is_zero() || !av.loss.is_zero() || updated_shares.total != 0 {
                    errs.push("created vault must be empty".to_string());
                }
                for class in &av.classes {
                    let made = read_typed(view, &keylet::mpt_issuance_key(&class.share), "MPTokenIssuance").map(|v| Shares::make(&v));
                    if made.is_none_or(|s| s.issuer != av.pseudo || s.total != 0) {
                        errs.push("created vault must issue every tranche, with nothing outstanding".to_string());
                    }
                }
                if av.pseudo != updated_shares.issuer {
                    errs.push("shares issuer and vault pseudo-account must be the same".to_string());
                }
                let Some(issuer_root) = read_typed(view, &keylet::account_root_key(&updated_shares.issuer), "AccountRoot") else {
                    errs.push("shares issuer must exist".to_string());
                    return Ok(());
                };
                if !is_pseudo_account(&issuer_root) {
                    errs.push("shares issuer must be a pseudo-account".to_string());
                }
                if hash(&issuer_root, "VaultID") != Some(av.key) {
                    errs.push("shares issuer pseudo-account must point back to the vault".to_string());
                }
                if av.kind == Some(VaultKind::ClosedEnded as u8) {
                    match (av.sub_date, av.red_date) {
                        (Some(s), Some(r)) => {
                            if !is_valid_closed_ended_gap(s, r) {
                                errs.push(
                                    "closed-ended vault RedemptionDate - SubscriptionDate must be within \
                                     [MIN_INVESTMENT_PERIOD, MAX_INVESTMENT_PERIOD)"
                                        .to_string(),
                                );
                            }
                        }
                        _ => errs.push("closed-ended vault must have SubscriptionDate and RedemptionDate".to_string()),
                    }
                }
            }
            // AlphaNet's: a coupon paid by the vault, what its manager does, and what its valuer says.
            "CouponPay" | "VaultTrade" | "VaultManagerClaim" | "VaultMark" | "VaultManagerSet" => {
                let Some(bv) = bv else { return Ok(()) };
                if before_shares.is_some_and(|bs| bs.total != updated_shares.total) {
                    errs.push(format!("{tt} must not change shares outstanding"));
                }
                let (total, available) = (sub(av.total, bv.total)?, sub(av.available, bv.available)?);
                let moved = self.delta_assets(&asset, &av.pseudo)?;
                match (tt, moved) {
                    ("CouponPay", _) => {
                        if total != available {
                            errs.push("coupon must change assets outstanding and available alike".to_string());
                        }
                        if available >= Number::ZERO {
                            errs.push("coupon moved vault assets the wrong way".to_string());
                        }
                    }
                    ("VaultMark" | "VaultManagerSet", moved) => {
                        if moved.is_some() || !total.is_zero() || !available.is_zero() {
                            errs.push(format!("{tt} must not move the vault's assets"));
                        }
                    }
                    (_, None) => errs.push(format!("{tt} must change vault balance")),
                    (_, Some(moved)) => {
                        let at = Self::min_scale(&moved, av, bv, fix320)?;
                        let by = round(asset, moved.delta, at)?;
                        if tt == "VaultManagerClaim" && by >= Number::ZERO {
                            errs.push("a manager's claim must decrease vault balance".to_string());
                        }
                        for (what, n) in [("outstanding", total), ("available", available)] {
                            if !agrees_within_one_unit(round(asset, n, at)?, by, asset, at)? {
                                errs.push(format!("{tt} and assets {what} must add up"));
                            }
                        }
                    }
                }
            }
            "VaultSet" => {
                let Some(bv) = bv else { return Ok(()) };
                if self.delta_assets(&asset, &av.pseudo)?.is_some() {
                    errs.push("set must not change vault balance".to_string());
                }
                if bv.total != av.total {
                    errs.push("set must not change assets outstanding".to_string());
                }
                if av.maximum > Number::ZERO
                    && av.total > av.maximum
                    && (!fix340 || tx.fields.get("AssetsMaximum").is_some() || bv.maximum != av.maximum)
                {
                    errs.push("set assets outstanding must not exceed assets maximum".to_string());
                }
                if bv.available != av.available {
                    errs.push("set must not change assets available".to_string());
                }
                if let Some(bs) = before_shares {
                    if bs.total != updated_shares.total {
                        errs.push("set must not change shares outstanding".to_string());
                    }
                }
            }
            "VaultDeposit" => {
                let Some(bv) = bv else { return Ok(()) };
                let phase = phase_of(cx, av.kind, av.sub_date, av.red_date);
                if phase != VaultPhase::NoPhase && phase != VaultPhase::Subscription {
                    errs.push("deposit only allowed in Subscription or NoPhase".to_string());
                }
                let Some(vd) = self.delta_assets(&asset, &av.pseudo)? else {
                    errs.push("deposit must change vault balance".to_string());
                    return Ok(());
                };
                let min_scale = Self::min_scale(&vd, av, bv, fix320)?;
                let vault_delta = round(asset, vd.delta, min_scale)?;
                let Some(amount) = tx.fields.get("Amount").and_then(Amount::from_json) else {
                    errs.push("deposit Amount is unreadable".to_string());
                    return Ok(());
                };
                let tx_amount = round(asset, amount.number(), min_scale)?;
                if vault_delta > tx_amount {
                    errs.push("deposit must not change vault balance by more than deposited amount".to_string());
                }
                if (if av.by_parts { vd.delta } else { vault_delta }) <= Number::ZERO {
                    errs.push("deposit must increase vault balance".to_string());
                }
                let issuer_deposit = !matches!(asset, HeldAsset::Xrp) && tx.account == asset_issuer(&asset);
                if !issuer_deposit {
                    let Some(ad) = self.delta_assets_for_party(cx, &asset, &tx.account, fix340)? else {
                        errs.push("deposit must change depositor balance".to_string());
                        return Ok(());
                    };
                    let local = min_scale.max(coarsest(&[ad]));
                    let account_delta = round(asset, ad.delta, local)?;
                    let local_vault_delta = round(asset, vault_delta, local)?;
                    if account_delta >= Number::ZERO {
                        errs.push("deposit must decrease depositor balance".to_string());
                    }
                    let adds_up = if fix340 {
                        agrees_within_one_unit(local_vault_delta.negated(), account_delta, asset, local)?
                    } else {
                        local_vault_delta.negated() == account_delta
                    };
                    if !adds_up {
                        errs.push("deposit must change vault and depositor balance by equal amount".to_string());
                    }
                }
                if av.maximum > Number::ZERO && av.total > av.maximum {
                    errs.push("deposit assets outstanding must not exceed assets maximum".to_string());
                }
                let Some(account_shares) = self.delta_shares(av, &tx.account, dealt)? else {
                    errs.push("deposit must change depositor shares".to_string());
                    return Ok(());
                };
                if account_shares.delta <= Number::ZERO {
                    errs.push("deposit must increase depositor shares".to_string());
                }
                let vault_shares = self.delta_shares(av, &av.pseudo, dealt)?;
                let Some(vault_shares) = vault_shares.filter(|d| !d.delta.is_zero()) else {
                    errs.push("deposit must change vault shares".to_string());
                    return Ok(());
                };
                if vault_shares.delta.negated() != account_shares.delta {
                    errs.push("deposit must change depositor and vault shares by equal amount".to_string());
                }
                Self::totals_add_up(errs, av, bv, vault_delta, vd.delta, min_scale, fix340, "deposit")?;
            }
            "VaultWithdraw" => {
                let Some(bv) = bv else { return Ok(()) };
                if phase_of(cx, av.kind, av.sub_date, av.red_date) == VaultPhase::Investment {
                    errs.push("withdrawal not allowed during Investment phase".to_string());
                }
                let maybe_vd = self.delta_assets(&asset, &av.pseudo)?;
                let zero_is_legit = fix340 && maybe_vd.is_none() && bv.total == bv.loss;
                if maybe_vd.is_none() && !zero_is_legit {
                    errs.push("withdrawal must change vault balance".to_string());
                    return Ok(());
                }
                let vd = maybe_vd.unwrap_or(DeltaInfo { delta: Number::ZERO, scale: None });
                let min_scale = Self::min_scale(&vd, av, bv, fix320)?;
                let vault_pseudo_delta = round(asset, vd.delta, min_scale)?;
                if !zero_is_legit && (if av.by_parts { vd.delta } else { vault_pseudo_delta }) >= Number::ZERO {
                    errs.push("withdrawal must decrease vault balance".to_string());
                }
                let destination_field = account(&tx.fields, "Destination");
                let recipient = destination_field.unwrap_or(tx.account);
                let issuer_withdrawal = !matches!(asset, HeldAsset::Xrp) && recipient == asset_issuer(&asset);
                if !issuer_withdrawal {
                    let distinct = destination_field.is_some_and(|d| d != tx.account);
                    if distinct && self.delta_assets_for_party(cx, &asset, &tx.account, fix340)?.is_some() {
                        errs.push("withdrawal must change one destination balance (the sender's changed too)".to_string());
                        return Ok(());
                    }
                    match self.delta_assets_for_party(cx, &asset, &recipient, fix340)? {
                        None => {
                            if !zero_is_legit {
                                errs.push("withdrawal must change one destination balance".to_string());
                                return Ok(());
                            }
                        }
                        Some(dd) => {
                            let destination_scale = coarsest(&[dd]);
                            let local = min_scale.max(destination_scale);
                            let rounded_dd = round(asset, dd.delta, local)?;
                            let tolerate_zero = fix320 && !integral(&asset);
                            let invalid = if tolerate_zero { rounded_dd < Number::ZERO } else { rounded_dd <= Number::ZERO };
                            if invalid {
                                errs.push("withdrawal must increase destination balance".to_string());
                            }
                            let local_pseudo_delta = round(asset, vault_pseudo_delta, local)?;
                            // fixCleanup3_5_0 (3.5.0 :1301-1312): another holder gets it less the asset's transfer fee.
                            let rate = crate::tx::holding::asset_transfer_rate(&crate::ledger::sandbox::Sandbox::new(view.base()), &asset);
                            let with_fee = cx.view.enabled("fixCleanup3_5_0")
                                && distinct
                                && !matches!(asset, HeldAsset::Xrp)
                                && tx.account != asset_issuer(&asset)
                                && rate != crate::tx::holding::PARITY_RATE;
                            let mut expected = local_pseudo_delta.negated();
                            if with_fee {
                                let gross = Amount::from_number(asset, expected, Rounding::ToNearest).map_err(arith)?;
                                expected = crate::tx::holding::subtract_transfer_fee(&gross, rate).map_err(arith)?.number();
                            }
                            let destroyed_is_sub_ulp = if tolerate_zero && !with_fee {
                                let destroyed = sub(vd.delta.negated(), dd.delta)?;
                                round_to_asset(asset, destroyed, destination_scale, Rounding::Downward).map_err(arith)?.is_zero()
                            } else {
                                false
                            };
                            let adds_up = if fix340 {
                                agrees_within_one_unit(expected, rounded_dd, asset, local)?
                            } else {
                                expected == rounded_dd
                            };
                            if !destroyed_is_sub_ulp && !adds_up {
                                errs.push("withdrawal must change vault and destination balance by equal amount".to_string());
                            }
                        }
                    }
                }
                let Some(account_shares) = self.delta_shares(av, &tx.account, dealt)? else {
                    errs.push("withdrawal must change depositor shares".to_string());
                    return Ok(());
                };
                if account_shares.delta >= Number::ZERO {
                    errs.push("withdrawal must decrease depositor shares".to_string());
                }
                let Some(vault_shares) = self.delta_shares(av, &av.pseudo, dealt)?.filter(|d| !d.delta.is_zero()) else {
                    errs.push("withdrawal must change vault shares".to_string());
                    return Ok(());
                };
                if vault_shares.delta.negated() != account_shares.delta {
                    errs.push("withdrawal must change depositor and vault shares by equal amount".to_string());
                }
                Self::totals_add_up(errs, av, bv, vault_pseudo_delta, vd.delta, min_scale, fix340, "withdrawal")?;
            }
            "VaultClawback" => {
                let Some(bv) = bv else { return Ok(()) };
                if matches!(asset, HeldAsset::Xrp) || asset_issuer(&asset) != tx.account {
                    let owner_burn = before_shares.is_some_and(|s| s.total > 0) && bv.is_empty() && bv.owner == tx.account;
                    if !owner_burn {
                        errs.push(
                            "clawback may only be performed by the asset issuer, or by the vault owner of an empty vault"
                                .to_string(),
                        );
                        return Ok(());
                    }
                }
                match self.delta_assets(&asset, &av.pseudo)? {
                    Some(vd) => {
                        let min_scale = Self::min_scale(&vd, av, bv, fix320)?;
                        let vault_delta = round(asset, vd.delta, min_scale)?;
                        if (if av.by_parts { vd.delta } else { vault_delta }) >= Number::ZERO {
                            errs.push("clawback must decrease vault balance".to_string());
                        }
                        Self::totals_add_up(errs, av, bv, vault_delta, vd.delta, min_scale, fix340, "clawback")?;
                    }
                    None => {
                        if !bv.is_empty() {
                            errs.push("clawback must change vault balance".to_string());
                            return Ok(());
                        }
                    }
                }
                let holder = account(&tx.fields, "Holder").unwrap_or([0; 20]);
                let Some(holder_shares) = self.delta_shares(av, &holder, dealt)? else {
                    errs.push("clawback must change holder shares".to_string());
                    return Ok(());
                };
                if holder_shares.delta >= Number::ZERO {
                    errs.push("clawback must decrease holder shares".to_string());
                }
                let Some(vault_shares) = self.delta_shares(av, &av.pseudo, dealt)?.filter(|d| !d.delta.is_zero()) else {
                    errs.push("clawback must change vault shares".to_string());
                    return Ok(());
                };
                if vault_shares.delta.negated() != holder_shares.delta {
                    errs.push("clawback must change holder and vault shares by equal amount".to_string());
                }
            }
            // finalizeLoanSet (:315-344).
            "LoanSet" => {
                let phase = phase_of(cx, av.kind, av.sub_date, av.red_date);
                if phase != VaultPhase::NoPhase && phase != VaultPhase::Investment {
                    errs.push("loan origination only allowed in Investment phase".to_string());
                }
            }
            "LoanManage" | "LoanPay" => {}
            _ => errs.push(format!("unknown vault transaction type {tt}")),
        }
        Ok(())
    }
}

impl Invariant for ValidVault {
    const NAME: &'static str = "ValidVault";
    const ABOUT: &'static str = "vault assets, shares and phases move correctly";

    fn visit(&mut self, change: &Change<'_>) {
        let mut raw = RawDelta { before: None, after: None, sign: 0 };
        if let Some(before) = change.before {
            match entry_type(before) {
                Some("Vault") => self.before_vaults.push((*change.key, before.clone())),
                Some("MPTokenIssuance") => self.before_mpts.push(Shares::make(before)),
                _ => {}
            }
            if let Some((bal, sign)) = raw_balance(before) {
                raw.before = Some(bal);
                raw.sign = sign;
            }
        }
        if !change.is_delete {
            if let Some(after) = change.after {
                match entry_type(after) {
                    Some("Vault") => self.after_vaults.push((*change.key, after.clone())),
                    Some("MPTokenIssuance") => self.after_mpts.push(Shares::make(after)),
                    _ => {}
                }
                if let Some((bal, sign)) = raw_balance(after) {
                    raw.after = Some(bal);
                    raw.sign = sign;
                }
            }
        }
        if raw.sign != 0 {
            self.deltas.insert(*change.key, raw);
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        if !cx.is_tes() {
            return Ok(());
        }
        // The common case, answered without reading the rules: no vault touched by a transaction that need not
        // touch one (judge's first test gives the same answer).
        if self.after_vaults.is_empty() && self.before_vaults.is_empty() && !must_modify_vault(&cx.tx.tx_type) {
            return Ok(());
        }
        let _scale = number_scale_guard(&Sandbox::new(cx.view.base()));
        let enforce = cx.view.enabled("SingleAssetVault");
        match self.judge(cx) {
            Ok(()) => Ok(()),
            Err(Fail::Gated(m)) => {
                if enforce {
                    Err(m)
                } else {
                    Ok(())
                }
            }
            Err(Fail::Always(m)) => Err(m),
        }
    }
}

// ---------------------------------------------------------------------------
// ValidLoanBroker
// ---------------------------------------------------------------------------

/// rippled `ValidLoanBroker` (LoanBrokerInvariant.cpp:27-293; visitEntry :27-71, goodZeroDirectory :73-113,
/// finalize :114-293): every loan broker the transaction reached (directly, through its pseudo-account, or through
/// a trust line or MPToken that pseudo-account holds) exists, points at a vault, keeps non-negative debt and cover,
/// never lowers its LoanSequence, keeps cover equal to what its pseudo-account holds, and with no owned objects has
/// only a one-page directory of trust lines / MPTokens.
///
/// Gates: LendingProtocolV1_1 (deletions: only LoanBrokerDelete, one at a time, with no owned objects and debt that
/// rounds to zero at the vault's scale); fixCleanup3_1_3 (cover may not exceed the pseudo-account's balance either,
/// except on LoanBrokerDelete). It runs for every result, as rippled's does.
#[derive(Default)]
pub struct ValidLoanBroker {
    /// Broker key → (before, after). (None, None) is a broker found through its pseudo-account, read in finalize.
    brokers: BTreeMap<[u8; 32], (Option<Value>, Option<Value>)>,
    deleted: Option<Value>,
    multiple_deletions: bool,
    /// The two accounts of every touched trust line and the holder of every touched MPToken, each once: a gateway
    /// on thirty touched lines has its AccountRoot read once.
    holders: HashSet<[u8; 20]>,
    /// AlphaNet: what balances changed by, and what the collateral of each broker's loans did.
    balances: HashMap<Hash256, RawDelta>,
    collateral: BTreeMap<[u8; 32], Vec<(Option<Value>, Option<Value>)>>,
}

/// `accountHolds(view, account, asset, IgnoreFreeze, IgnoreAuth)` (TokenHelpers.cpp) on the view AFTER the
/// transaction: XRP above the reserve (none for a pseudo-account), the trust line's balance in `id`'s terms, or the
/// MPToken's amount; zero without the entry.
fn account_holds_after(view: &View<'_>, id: &[u8; 20], asset: &HeldAsset) -> R<Number> {
    match asset {
        HeldAsset::Xrp => {
            let Some(root) = read_typed(view, &keylet::account_root_key(id), "AccountRoot") else { return Ok(Number::ZERO) };
            let balance = drops(&root, "Balance").unwrap_or(0).max(0);
            let reserve = if is_pseudo_account(&root) {
                0
            } else {
                let owners = root.get("OwnerCount").and_then(|c| c.as_u64()).unwrap_or(0);
                crate::ledger::fees::account_reserve(&Sandbox::new(view.base()), owners) as i128
            };
            number_of_int((balance - reserve).max(0))
        }
        HeldAsset::Iou { currency, issuer } => {
            let Some(line) = read_typed(view, &keylet::ripple_state_key(id, issuer, currency), "RippleState") else {
                return Ok(Number::ZERO);
            };
            let Some((bal, _)) = raw_balance(&line) else { return Ok(Number::ZERO) };
            let (n, _) = bal.number()?;
            Ok(if id > issuer { n.negated() } else { n })
        }
        HeldAsset::Mpt(m) => {
            let key = keylet::mptoken_key(&keylet::mpt_issuance_key(m), id);
            match read_typed(view, &key, "MPToken") {
                Some(token) => number_of_int(dec_field(&token, "MPTAmount") as i128),
                None => Ok(Number::ZERO),
            }
        }
    }
}

/// A directory page link (`IndexNext` / `IndexPrevious`): a number or a hex string.
fn page_link(v: &Value, field: &str) -> u64 {
    match v.get(field) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => u64::from_str_radix(s, 16).unwrap_or(0),
        _ => 0,
    }
}

/// `loanCollateral`: none counts as zero.
fn collateral_of(loan: Option<&Value>) -> Number {
    loan.and_then(|l| l.get("CollateralAmount")).and_then(Amount::from_json).map_or(Number::ZERO, |a| a.number())
}

/// `ValidLoanBroker::goodZeroDirectory` (LoanBrokerInvariant.cpp:73-113).
fn good_zero_directory(view: &View<'_>, dir: &Value, most: usize, broker: &str) -> R<()> {
    if page_link(dir, "IndexPrevious") != 0 || page_link(dir, "IndexNext") != 0 {
        return Err(format!("Loan Broker {broker} with zero OwnerCount has multiple directory pages"));
    }
    let indexes: Vec<&Value> = dir.get("Indexes").and_then(|v| v.as_array()).map(|a| a.iter().collect()).unwrap_or_default();
    if indexes.len() > most {
        return Err(format!("Loan Broker {broker} with zero OwnerCount has multiple indexes in the Directory root"));
    }
    for index in indexes {
        let key = index
            .as_str()
            .and_then(|s| hex::decode(s).ok())
            .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
            .map(Hash256);
        let Some(entry) = key.and_then(|k| view.read(&k)) else {
            return Err(format!("Loan Broker {broker} directory corrupt"));
        };
        if !matches!(entry_type(&entry), Some("RippleState") | Some("MPToken")) {
            return Err(format!("Loan Broker {broker} with zero OwnerCount has an unexpected entry in the directory"));
        }
    }
    Ok(())
}

impl ValidLoanBroker {
    fn note_pseudo(&mut self, view: &View<'_>, id: &[u8; 20]) {
        if let Some(root) = read_typed(view, &keylet::account_root_key(id), "AccountRoot") {
            if let Some(broker) = hash(&root, "LoanBrokerID") {
                self.brokers.entry(broker.0).or_insert((None, None));
            }
        }
    }

    /// AlphaNet: a broker's account got or gave as much collateral as its loans (and its cover, if that is of the same asset) say.
    /// On a trust line each change may lose less than the last digit, and only in the broker's favour.
    fn check_collateral(&self, cx: &Ctx<'_>, id: &[u8; 32], before: Option<&Value>, broker: &Value, same: bool, pseudo: &[u8; 20]) -> R<()> {
        let Some(asset) = broker.get("CollateralAsset").and_then(parse_asset).filter(|_| cx.tx.tx_type != "LoanBrokerDelete") else {
            return Ok(());
        };
        let line = delta_assets(&self.balances, &asset, pseudo)?.map_or(Number::ZERO, |d| d.delta);
        let mut moves = Vec::new();
        for (was, is) in self.collateral.get(id).into_iter().flatten() {
            moves.push(sub(collateral_of(is.as_ref()), collateral_of(was.as_ref()))?);
        }
        // A broker that the transaction did not reach has no cover that changed.
        if same && self.brokers.get(id).is_some_and(|(_, after)| after.is_some()) {
            moves.push(sub(num(broker, "CoverAvailable"), before.map_or(Number::ZERO, |b| num(b, "CoverAvailable")))?);
        }
        moves.retain(|m| !m.is_zero());
        let (mut all, mut falls) = (Number::ZERO, Number::ZERO);
        for m in &moves {
            all = add(all, *m)?;
            if *m < Number::ZERO {
                falls = add(falls, m.negated())?;
            }
        }
        let kept = sub(line, all)?;
        let forgiven = if integral(&asset) {
            Number::ZERO
        } else {
            let up = |a: Number, b: Number| a.add(b, Rounding::Upward).map_err(arith);
            let after = account_holds_after(cx.view, pseudo, &asset)?;
            let (then, now) = (up(after, line.negated())?.abs(), up(after.abs(), falls)?);
            let peak = Amount::from_number(asset, if then > now { then } else { now }, Rounding::Upward).map_err(arith)?;
            let at = if peak.is_zero() { IOU_ZERO_EXPONENT } else { peak.exponent };
            number_of_int(moves.len() as i128)?.mul(unit(1, at)?, Rounding::Upward).map_err(arith)?
        };
        if kept < Number::ZERO || (kept > Number::ZERO && kept >= forgiven) {
            return Err(format!("Loan Broker {} collateral differs from its loans and cover", hex::encode_upper(id)));
        }
        Ok(())
    }

    /// `finalizeLiquidation` (AlphaNet): who repays for a borrower gets collateral worth the repayment and the bonus, no more.
    fn check_liquidation(&self, cx: &Ctx<'_>) -> R<()> {
        const WHOLE: i128 = 100_000;
        if !loan_pay_says(cx, LIQUIDATE) {
            return Ok(());
        }
        let view = cx.view;
        let loan = hash(&cx.tx.fields, "LoanID").and_then(|k| read_typed(view, &k, "Loan"));
        let broker = loan.as_ref().and_then(|l| hash(l, "LoanBrokerID")).and_then(|k| read_typed(view, &k, "LoanBroker"));
        let vault = broker.as_ref().and_then(|b| hash(b, "VaultID")).and_then(|k| read_typed(view, &k, "Vault"));
        let (Some(loan), Some(broker), Some(asset)) = (loan, broker, vault.as_ref().and_then(|v| v.get("Asset")).and_then(parse_asset)) else {
            return Ok(());
        };
        let Some(of) = broker.get("CollateralAsset").and_then(parse_asset).filter(|a| *a != asset) else { return Ok(()) };
        let who = cx.tx.account;
        let fee_in = |a: &HeldAsset| if *a == HeldAsset::Xrp && fee_payer_id(cx) == who { number_of_int(cx.fee_drops.into()) } else { Ok(Number::ZERO) };
        let change = |a: &HeldAsset| -> R<(Number, Number)> {
            let Some(d) = delta_assets(&self.balances, a, &who)? else { return Ok((Number::ZERO, Number::ZERO)) };
            Ok((d.delta, if integral(a) { Number::ZERO } else { unit(1, d.scale.unwrap_or(0))? }))
        };
        let ((got, got_unit), (spent, spent_unit)) = (change(&of)?, change(&asset)?);
        let got = add(got, fee_in(&of)?)?;
        if got <= Number::ZERO {
            return Ok(());
        }
        // A borrower who repays all gets what is left back.
        let over = if flags(&loan) & LSF_LOAN_DEFAULT != 0 {
            add(num(&loan, "RecoveryVault"), num(&loan, "RecoveryCover"))?.is_zero()
        } else {
            u32_field(&loan, "PaymentRemaining").unwrap_or(0) == 0
        };
        if account(&loan, "Borrower") == Some(who) && collateral_of(Some(&loan)).is_zero() && over {
            return Ok(());
        }
        let price = crate::tx::alphanet::collateral::price(&view.sandbox(), &broker, asset);
        let (_, high) = price.map_err(|_| "liquidation without a price of the collateral".to_string())?;
        let paid = add(sub(spent.negated(), fee_in(&asset)?)?, spent_unit)?;
        let times = |a: Number, b: Number| a.mul(b, NEAREST).map_err(arith);
        let bonus = number_of_int(WHOLE + i128::from(u32_field(&broker, "LiquidationBonus").unwrap_or(0)))?;
        let most = times(paid, bonus)?.div(number_of_int(WHOLE)?, NEAREST).and_then(|n| n.div(high, NEAREST)).map_err(arith)?;
        let within = if crate::tx::holding::is_representable(&of, most) {
            let most = Amount::from_number(of, most, Rounding::Upward).map_err(arith)?.number();
            got.sub(got_unit, Rounding::Upward).map_err(arith)? <= most
        } else {
            most > Number::ZERO
        };
        if within { Ok(()) } else { Err("a liquidator got more collateral than the repayment and the bonus are worth".to_string()) }
    }

    fn check_broker(&self, cx: &Ctx<'_>, id: &[u8; 32], before: Option<&Value>, after: Option<&Value>) -> R<()> {
        let view = cx.view;
        let name = hex::encode_upper(id);
        let read;
        let after = match after {
            Some(a) => a,
            None => {
                read = read_typed(view, &Hash256(*id), "LoanBroker");
                read.as_ref().ok_or_else(|| format!("Loan Broker {name} missing"))?
            }
        };
        let pseudo = account(after, "Account").unwrap_or([0; 20]);
        let vault = hash(after, "VaultID").and_then(|k| read_typed(view, &k, "Vault"));
        // AlphaNet's brokers may lend on collateral, which lies with their cover; if it is of the vault's asset, on the same holding.
        let secured = after.get("CollateralAsset").and_then(parse_asset);
        let same = secured.is_some() && secured == vault.as_ref().and_then(|v| v.get("Asset")).and_then(parse_asset);
        let secured = secured.is_some();
        // 3.5.0 :223-246.
        if view.enabled("LendingProtocolV1_2") {
            const PRIVATE: u32 = 0x0001_0000;
            let domain = after.get("DomainID").is_some();
            if domain && (flags(after) & PRIVATE == 0 || hash(after, "DomainID").is_none_or(|d| d.0 == [0; 32])) {
                return Err(format!("Loan Broker {name} has a DomainID that is zero, or is public"));
            }
            if flags(after) & !PRIVATE != 0 {
                return Err(format!("Loan Broker {name} contains an unknown flag"));
            }
        }
        if u32_field(after, "OwnerCount").unwrap_or(0) == 0 {
            if let Some(dir) = read_typed(view, &keylet::owner_dir_key(&pseudo), "DirectoryNode") {
                let most = 1 + usize::from(secured && !same);
                good_zero_directory(view, &dir, most, &name)?;
            }
        }
        if let Some(before) = before {
            if u32_field(before, "LoanSequence").unwrap_or(0) > u32_field(after, "LoanSequence").unwrap_or(0) {
                return Err(format!("Loan Broker {name} sequence number decreased"));
            }
        }
        if num(after, "DebtTotal") < Number::ZERO {
            return Err(format!("Loan Broker {name} debt total is negative"));
        }
        let cover = num(after, "CoverAvailable");
        if cover < Number::ZERO {
            return Err(format!("Loan Broker {name} cover available is negative"));
        }
        let Some(vault) = vault else {
            return Err(format!("Loan Broker {name} vault ID is invalid"));
        };
        let asset = vault.get("Asset").and_then(parse_asset).ok_or_else(|| format!("Loan Broker {name}: vault Asset unreadable"))?;
        let pseudo_balance = account_holds_after(view, &pseudo, &asset)?;
        self.check_collateral(cx, id, before, after, same, &pseudo)?;
        if cover < pseudo_balance && !same {
            return Err(format!("Loan Broker {name} cover available is less than pseudo-account asset balance"));
        }
        if (view.enabled("fixCleanup3_1_3") || same) && cx.tx.tx_type != "LoanBrokerDelete" && cover > pseudo_balance {
            return Err(format!("Loan Broker {name} cover available is greater than pseudo-account asset balance"));
        }
        Ok(())
    }
}

impl Invariant for ValidLoanBroker {
    const NAME: &'static str = "ValidLoanBroker";
    const ABOUT: &'static str = "loan brokers keep cover, debt, vault and dir sane";

    fn visit(&mut self, change: &Change<'_>) {
        if change.is_delete {
            if let Some(before) = change.before.filter(|b| entry_type(b) == Some("LoanBroker")) {
                if self.deleted.is_some() {
                    self.multiple_deletions = true;
                } else {
                    self.deleted = Some(before.clone());
                }
            }
        }
        let is = change.after.filter(|_| !change.is_delete);
        let (was, now) = (change.before.and_then(raw_balance), is.and_then(raw_balance));
        if let Some((_, sign)) = was.or(now) {
            self.balances.insert(*change.key, RawDelta { before: was.map(|b| b.0), after: now.map(|b| b.0), sign });
        }
        let secured = |v: &&Value| entry_type(v) == Some("Loan") && v.get("CollateralAmount").is_some();
        if let Some(broker) = change.before.filter(secured).or(change.after.filter(secured)).and_then(|l| hash(change.after.unwrap_or(l), "LoanBrokerID")) {
            self.collateral.entry(broker.0).or_default().push((change.before.cloned(), is.cloned()));
            self.brokers.entry(broker.0).or_insert((None, None));
        }
        let Some(after) = change.after else { return };
        match entry_type(after) {
            Some("LoanBroker") => {
                self.brokers.insert(change.key.0, (change.before.cloned(), Some(after.clone())));
            }
            Some("AccountRoot") => {
                if let Some(broker) = hash(after, "LoanBrokerID") {
                    self.brokers.entry(broker.0).or_insert((None, None));
                }
            }
            Some("RippleState") => {
                for field in ["LowLimit", "HighLimit"] {
                    if let Some(issuer) = after.get(field).and_then(|l| account(l, "issuer")) {
                        self.holders.insert(issuer);
                    }
                }
            }
            Some("MPToken") => {
                if let Some(holder) = account(after, "Account") {
                    self.holders.insert(holder);
                }
            }
            _ => {}
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let view = cx.view;
        // :183-211 (the trust-line / MPToken sweep for broker pseudo-accounts) moved ahead of the deletion checks:
        // it cannot fail, so the verdict is the same, and a transaction that reaches no broker returns here.
        for id in std::mem::take(&mut self.holders) {
            self.note_pseudo(view, &id);
        }
        if self.brokers.is_empty() && self.deleted.is_none() {
            return Ok(());
        }
        let _scale = number_scale_guard(&Sandbox::new(view.base()));

        if view.enabled("LendingProtocolV1_1") {
            if self.multiple_deletions {
                return Err("more than one Loan Broker deleted in a single transaction".to_string());
            }
            if let Some(deleted) = &self.deleted {
                if cx.tx.tx_type != "LoanBrokerDelete" {
                    return Err(format!("Loan Broker deleted by a transaction other than LoanBrokerDelete ({})", cx.tx.tx_type));
                }
                let debt = num(deleted, "DebtTotal");
                if !debt.is_zero() {
                    let vault = hash(deleted, "VaultID").and_then(|k| read_typed(view, &k, "Vault"));
                    let dust = match &vault {
                        None => false,
                        Some(vault) => {
                            let asset = vault.get("Asset").and_then(parse_asset).ok_or("vault Asset unreadable".to_string())?;
                            let at = assets_total_scale(vault, NEAREST).map_err(arith)?;
                            round_to_asset(asset, debt, at, Rounding::TowardsZero).map_err(arith)?.is_zero()
                        }
                    };
                    if !dust {
                        return Err("Loan Broker deleted with non-zero debt total".to_string());
                    }
                }
                if u32_field(deleted, "OwnerCount").unwrap_or(0) != 0 {
                    return Err("Loan Broker deleted with non-zero owner count".to_string());
                }
            }
        }

        for (id, (before, after)) in &self.brokers {
            self.check_broker(cx, id, before.as_ref(), after.as_ref())?;
        }
        self.check_liquidation(cx)
    }
}

// ---------------------------------------------------------------------------
// ValidLoan
// ---------------------------------------------------------------------------

/// rippled `ValidLoan` (LoanInvariant.cpp:26-298; visitEntry :26-41, finalize :42-298): a loan is paid off exactly
/// when no payments remain, keeps its fees and balances non-negative and its periodic payment positive, a new loan
/// on a closed-ended vault ends at least a minute before the vault's RedemptionDate, and (LendingProtocolV1_1) only
/// LoanSet creates a loan, only LoanDelete deletes one, the impaired / default flags change only through
/// LoanManage (or LoanPay for impaired), interest due is not negative, the loan's broker and vault exist, and a
/// successful LoanPay that leaves payments remaining lowers the balances and the count and advances the due date
/// by whole intervals.
///
/// Gates: LendingProtocolV1_1 (the items above it names; before it, a deleted loan gets the per-entry checks and
/// the overpayment flag is checked here). It runs for every result, as rippled's does.
#[derive(Default)]
pub struct ValidLoan {
    loans: Vec<(Option<Value>, Value)>,
    deleted: Vec<(Option<Value>, Value)>,
    /// The vaults and brokers reached, for what AlphaNet asks of a loan's collateral.
    lenders: BTreeMap<[u8; 32], (Option<Value>, Option<Value>)>,
}

impl ValidLoan {
    /// AlphaNet's `finalizeCollateral`: a margin call is only on a loan that is running and secured; what a defaulted loan's vault and cover
    /// may still recover only falls, the vault's first, and by what they got.
    fn check_collateral(&self, cx: &Ctx<'_>, before: Option<&Value>, after: &Value) -> R<()> {
        let held = |v: &Value| v.get("CollateralAmount").and_then(Amount::from_json).filter(|a| !a.is_zero() && !a.negative);
        let is_lost = |v: &Value| flags(v) & LSF_LOAN_DEFAULT != 0;
        let secured = held(after);
        let running = u32_field(after, "PaymentRemaining").unwrap_or(0) != 0 && !is_lost(after);
        if after.get("MarginCallTime").is_some() && (secured.is_none() || !running) {
            return Err("margin call on a loan that is over or has no collateral".to_string());
        }
        let Some(before) = before else { return Ok(()) };
        let broker_id = hash(after, "LoanBrokerID");
        let broker = broker_id.and_then(|k| read_typed(cx.view, &k, "LoanBroker"));
        let vault_id = broker.as_ref().and_then(|b| hash(b, "VaultID"));
        let vault = vault_id.and_then(|k| read_typed(cx.view, &k, "Vault"));
        let asset = vault.as_ref().and_then(|v| v.get("Asset")).and_then(parse_asset);
        let (of_vault, of_cover) = (num(after, "RecoveryVault"), num(after, "RecoveryCover"));
        if !is_lost(before) {
            let other = secured.is_some_and(|a| asset.is_some() && Some(a.asset) != asset);
            if is_lost(after) && other && add(of_vault, of_cover)? <= Number::ZERO {
                return Err("defaulted loan with collateral has no recovery claims".to_string());
            }
            return Ok(());
        }
        let (was_vault, was_cover) = (num(before, "RecoveryVault"), num(before, "RecoveryCover"));
        if of_vault > was_vault || of_cover > was_cover {
            return Err("recovery claims increased".to_string());
        }
        if of_cover < was_cover && !of_vault.is_zero() {
            return Err("the cover recovered before the vault".to_string());
        }
        let (Some(asset), Some(vault), Some(broker), true) = (asset, vault, broker, loan_pay_says(cx, LIQUIDATE)) else { return Ok(()) };
        for (key, entry, field, was, is) in
            [(vault_id, &vault, "AssetsAvailable", was_vault, of_vault), (broker_id, &broker, "CoverAvailable", was_cover, of_cover)]
        {
            let now = num(entry, field);
            let old = key.and_then(|k| self.lenders.get(&k.0)).and_then(|(b, _)| b.as_ref()).map_or(now, |b| num(b, field));
            let (credit, fall) = (sub(now, old)?, sub(was, is)?);
            let one = if integral(&asset) { Number::ZERO } else { unit(1, scale_of(now, asset)?)? };
            let fits = if is.is_zero() { credit >= Number::ZERO && credit <= fall } else { credit <= fall && sub(fall, credit)? <= one };
            if !fits {
                return Err(format!("{field} rose by other than what the loan's claim fell by"));
            }
        }
        Ok(())
    }

    fn check_loan(cx: &Ctx<'_>, before: Option<&Value>, after: &Value, v11: bool) -> R<()> {
        let view = cx.view;
        let tt = cx.tx.tx_type.as_str();
        let remaining = u32_field(after, "PaymentRemaining").unwrap_or(0);
        let tvo = num(after, "TotalValueOutstanding");
        let po = num(after, "PrincipalOutstanding");
        let mfo = num(after, "ManagementFeeOutstanding");
        let broker_id = hash(after, "LoanBrokerID");
        let name = broker_id.map(|b| format!("Loan of broker {}", hex_key(&b))).unwrap_or_else(|| "Loan".to_string());

        // :70-95: the closed-ended maturity bound, on creation only.
        if before.is_none() && cx.is_tes() {
            if let Some(broker) = broker_id.and_then(|b| read_typed(view, &b, "LoanBroker")) {
                if let Some(vault) = hash(&broker, "VaultID").and_then(|k| read_typed(view, &k, "Vault")) {
                    if vault_kind(&vault) == VaultKind::ClosedEnded {
                        let start = u32_field(after, "StartDate").unwrap_or(0) as u64;
                        let interval = u32_field(after, "PaymentInterval").unwrap_or(0) as u64;
                        let redemption = u32_field(&vault, "RedemptionDate").unwrap_or(0) as u64;
                        if start + interval * remaining as u64 + LOAN_REDEMPTION_BUFFER as u64 > redemption {
                            return Err(format!(
                                "{name}: closed-ended loan final payment must precede RedemptionDate by at least kLoanRedemptionBuffer"
                            ));
                        }
                    }
                }
            }
        }

        if remaining == 0 && (!tvo.is_zero() || !po.is_zero() || !mfo.is_zero()) {
            return Err(format!("{name} with zero payments remaining has not been paid off"));
        }
        if remaining != 0 && tvo.is_zero() && po.is_zero() && mfo.is_zero() {
            return Err(format!("Fully paid off {name} still has payments remaining"));
        }
        if !v11 {
            if let Some(before) = before {
                if (flags(before) & LSF_LOAN_OVERPAYMENT) != (flags(after) & LSF_LOAN_OVERPAYMENT) {
                    return Err(format!("{name}: Loan Overpayment flag changed"));
                }
            }
        }
        for field in
            ["LoanServiceFee", "LatePaymentFee", "ClosePaymentFee", "PrincipalOutstanding", "TotalValueOutstanding", "ManagementFeeOutstanding"]
        {
            if num(after, field) < Number::ZERO {
                return Err(format!("{name}: {field} is negative"));
            }
        }
        if num(after, "PeriodicPayment") <= Number::ZERO {
            return Err(format!("{name}: PeriodicPayment is zero or negative"));
        }
        if !v11 {
            return Ok(());
        }

        if before.is_none() && tt != "LoanSet" {
            return Err(format!("{name} created by a transaction other than LoanSet ({tt})"));
        }
        if remaining == 0 && u32_field(after, "NextPaymentDueDate").unwrap_or(0) != 0 {
            return Err(format!("{name} with zero payments must have zero next payment due date"));
        }
        if let Some(before) = before {
            let changed = |flag: u32| (flags(before) & flag) != (flags(after) & flag);
            if changed(LSF_LOAN_IMPAIRED) && tt != "LoanManage" && tt != "LoanPay" {
                return Err(format!("{name}: lsfLoanImpaired changed outside LoanManage or LoanPay ({tt})"));
            }
            if changed(LSF_LOAN_DEFAULT) && tt != "LoanManage" {
                return Err(format!("{name}: lsfLoanDefault changed outside LoanManage ({tt})"));
            }
        }
        let Some(broker) = broker_id.and_then(|b| read_typed(view, &b, "LoanBroker")) else {
            return Err(format!("{name}: Loan broker does not exist"));
        };
        let Some(vault) = hash(&broker, "VaultID").and_then(|k| read_typed(view, &k, "Vault")) else {
            return Err(format!("{name}: Loan broker vault does not exist"));
        };
        let interest_due = sub(sub(tvo, po)?, mfo)?;
        let is_integral = vault.get("Asset").and_then(parse_asset).is_none_or(|a| integral(&a));
        let loan_scale = after.get("LoanScale").and_then(|s| s.as_i64()).unwrap_or(0) as i32;
        let tolerance = if is_integral { Number::ZERO } else { unit(-1, loan_scale)? };
        if interest_due < tolerance {
            return Err(format!("{name}: Loan interest due is negative"));
        }

        if cx.is_tes() && tt == "LoanPay" && !loan_pay_says(cx, COLLATERAL_MOVES) {
            // Who liquidates pays when and what they please.
            let liquidation = loan_pay_says(cx, LIQUIDATE);
            if let Some(before) = before {
                if remaining != 0 {
                    let (bpo, btvo) = (num(before, "PrincipalOutstanding"), num(before, "TotalValueOutstanding"));
                    if po > bpo {
                        return Err(format!("{name}: loan pay must not increase PrincipalOutstanding on a non-full-repayment"));
                    }
                    if tvo > btvo {
                        return Err(format!("{name}: loan pay must not increase TotalValueOutstanding on a non-full-repayment"));
                    }
                    if po == bpo && tvo == btvo {
                        return Err(format!(
                            "{name}: loan pay must decrease PrincipalOutstanding or TotalValueOutstanding on a non-full-repayment"
                        ));
                    }
                    if !liquidation && remaining >= u32_field(before, "PaymentRemaining").unwrap_or(0) {
                        return Err(format!("{name}: loan pay must decrease PaymentRemaining on a non-full-repayment"));
                    }
                    let before_due = u32_field(before, "NextPaymentDueDate").unwrap_or(0);
                    let after_due = u32_field(after, "NextPaymentDueDate").unwrap_or(0);
                    let interval = u32_field(after, "PaymentInterval").unwrap_or(0);
                    if !liquidation && (after_due <= before_due || interval == 0 || (after_due - before_due) % interval != 0) {
                        return Err(format!(
                            "{name}: loan pay must advance NextPaymentDueDate by a positive multiple of PaymentInterval on a non-full-repayment"
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

impl Invariant for ValidLoan {
    const NAME: &'static str = "ValidLoan";
    const ABOUT: &'static str = "loans keep valid balances, flags and schedules";

    fn visit(&mut self, change: &Change<'_>) {
        if change.is_delete {
            if let Some(before) = change.before.filter(|b| entry_type(b) == Some("Loan")) {
                let at_deletion = change.after.unwrap_or(before).clone();
                self.deleted.push((Some(before.clone()), at_deletion));
            }
        } else if let Some(after) = change.after.filter(|a| entry_type(a) == Some("Loan")) {
            self.loans.push((change.before.cloned(), after.clone()));
        }
        let lends = |v: &&Value| matches!(entry_type(v), Some("Vault" | "LoanBroker"));
        if change.before.or(change.after).filter(lends).is_some() {
            let after = change.after.filter(|_| !change.is_delete).cloned();
            self.lenders.insert(change.key.0, (change.before.cloned(), after));
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        if self.loans.is_empty() && self.deleted.is_empty() {
            return Ok(());
        }
        let _scale = number_scale_guard(&Sandbox::new(cx.view.base()));
        let v11 = cx.view.enabled("LendingProtocolV1_1");
        let mut all: Vec<&(Option<Value>, Value)> = self.loans.iter().collect();
        if !v11 {
            all.extend(self.deleted.iter());
        }
        if loan_pay_says(cx, COLLATERAL_MOVES) && self.lenders.values().any(|(before, after)| before != after) {
            return Err("collateral moved and changed a Vault or LoanBroker".to_string());
        }
        for (before, after) in all {
            self.check_collateral(cx, before.as_ref(), after)?;
            Self::check_loan(cx, before.as_ref(), after, v11)?;
        }
        if v11 && cx.tx.tx_type != "LoanDelete" && !self.deleted.is_empty() {
            return Err(format!("Loan deleted by a transaction other than LoanDelete ({})", cx.tx.tx_type));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{put, run, state_with, tx, Touch, NOW};
    use super::*;
    use serde_json::json;

    const ALL: &[&str] =
        &["SingleAssetVault", "LendingProtocol", "LendingProtocolV1_1", "fixCleanup3_1_3", "fixCleanup3_2_0", "fixCleanup3_4_0"];
    const OWNER: [u8; 20] = [0x11; 20];
    const PSEUDO: [u8; 20] = [0x22; 20];
    const ALICE: [u8; 20] = [0x33; 20];
    const ISSUER: [u8; 20] = [0x44; 20];
    const BOB: [u8; 20] = [0x55; 20];
    const BROKER_PSEUDO: [u8; 20] = [0x66; 20];
    const VKEY: Hash256 = Hash256([0xAA; 32]);
    const BKEY: Hash256 = Hash256([0xBB; 32]);
    const LKEY: Hash256 = Hash256([0xCC; 32]);

    fn without(names: &[&str]) -> Vec<&'static str> {
        ALL.iter().copied().filter(|a| !names.contains(a)).collect()
    }

    fn h(a: &[u8; 20]) -> String {
        hex::encode(a)
    }

    fn hk(k: &Hash256) -> String {
        hex::encode_upper(k.0)
    }

    fn share_id() -> [u8; 24] {
        let mut id = [0u8; 24];
        id[..4].copy_from_slice(&1u32.to_be_bytes());
        id[4..].copy_from_slice(&PSEUDO);
        id
    }

    fn share_key() -> Hash256 {
        keylet::mpt_issuance_key(&share_id())
    }

    fn token_key(holder: &[u8; 20]) -> Hash256 {
        keylet::mptoken_key(&share_key(), holder)
    }

    fn root_key(a: &[u8; 20]) -> Hash256 {
        keylet::account_root_key(a)
    }

    fn usd() -> [u8; 20] {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(b"USD");
        c
    }

    fn line_key(a: &[u8; 20]) -> Hash256 {
        keylet::ripple_state_key(a, &ISSUER, &usd())
    }

    fn xrp() -> Value {
        json!({"currency": "XRP"})
    }

    fn usd_asset() -> Value {
        json!({"currency": hex::encode_upper(usd()), "issuer": h(&ISSUER)})
    }

    fn usd_amount(value: &str) -> Value {
        json!({"currency": hex::encode_upper(usd()), "issuer": h(&ISSUER), "value": value})
    }

    fn with(mut v: Value, field: &str, x: Value) -> Value {
        v[field] = x;
        v
    }

    fn vault(asset: Value, total: &str, available: &str) -> Value {
        json!({
            "LedgerEntryType": "Vault", "Flags": 0, "Account": h(&PSEUDO), "Owner": h(&OWNER), "Asset": asset,
            "AssetsTotal": total, "AssetsAvailable": available, "ShareMPTID": hex::encode_upper(share_id()),
            "Sequence": 5, "OwnerNode": "0", "WithdrawalPolicy": 1,
        })
    }

    fn closed(v: Value, sub_date: u32, red_date: u32) -> Value {
        with(with(with(v, "VaultKind", json!(1)), "SubscriptionDate", json!(sub_date)), "RedemptionDate", json!(red_date))
    }

    fn issuance(outstanding: u64) -> Value {
        json!({
            "LedgerEntryType": "MPTokenIssuance", "Flags": 56, "Issuer": h(&PSEUDO), "Sequence": 1,
            "OutstandingAmount": outstanding.to_string(), "OwnerNode": "0",
        })
    }

    fn token(holder: &[u8; 20], amount: u64) -> Value {
        json!({
            "LedgerEntryType": "MPToken", "Account": h(holder), "MPTokenIssuanceID": hex::encode_upper(share_id()),
            "MPTAmount": amount.to_string(), "Flags": 0, "OwnerNode": "0",
        })
    }

    fn root(a: &[u8; 20], balance: u64) -> Value {
        json!({"LedgerEntryType": "AccountRoot", "Account": h(a), "Balance": balance.to_string(), "Flags": 0, "OwnerCount": 0, "Sequence": 7})
    }

    fn pseudo_root(balance: u64) -> Value {
        with(root(&PSEUDO, balance), "VaultID", json!(hk(&VKEY)))
    }

    /// A USD line between `holder` and ISSUER where `holder` holds `held` (signed from the low side).
    fn line(holder: &[u8; 20], held: &str) -> Value {
        let holder_is_low = holder < &ISSUER;
        let balance = if holder_is_low || held == "0" { held.to_string() } else { format!("-{held}") };
        let (low, high) = if holder_is_low { (*holder, ISSUER) } else { (ISSUER, *holder) };
        json!({
            "LedgerEntryType": "RippleState", "Flags": 0,
            "Balance": {"currency": hex::encode_upper(usd()), "issuer": "0000000000000000000000000000000000000001", "value": balance},
            "LowLimit": {"currency": hex::encode_upper(usd()), "issuer": h(&low), "value": "0"},
            "HighLimit": {"currency": hex::encode_upper(usd()), "issuer": h(&high), "value": "0"},
        })
    }

    fn modify(key: Hash256, before: Value, after: Value) -> Touch {
        (key, Some(before), Some(after), false)
    }

    fn create(key: Hash256, after: Value) -> Touch {
        (key, None, Some(after), false)
    }

    fn delete(key: Hash256, before: Value) -> Touch {
        (key, Some(before.clone()), Some(before), true)
    }

    fn txn(kind: &str, account: &[u8; 20], extra: Value) -> Value {
        let mut t = json!({"TransactionType": kind, "Account": h(account), "Fee": "10", "Sequence": 1});
        if let (Some(t), Some(e)) = (t.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                t.insert(k.clone(), v.clone());
            }
        }
        t
    }

    /// Run check `I` on a ledger holding `extra` and every touched object's "before".
    fn check<I: Invariant>(amendments: &[&str], extra: &[(Hash256, Value)], touches: &[Touch], t: Value, result: &str) -> Result<(), String> {
        let mut state = state_with(amendments);
        for (k, v) in extra {
            put(&mut state, *k, v);
        }
        for (k, before, _, _) in touches {
            if let Some(b) = before {
                put(&mut state, *k, b);
            }
        }
        run::<I>(&state, touches, &tx(t), result, 10)
    }

    fn vv(amendments: &[&str], extra: &[(Hash256, Value)], touches: &[Touch], t: Value) -> Result<(), String> {
        check::<ValidVault>(amendments, extra, touches, t, "tesSUCCESS")
    }

    fn fails_with(r: Result<(), String>, needle: &str) {
        match r {
            Ok(()) => panic!("expected a failure containing {needle:?}, got Ok"),
            Err(e) => assert!(e.contains(needle), "expected {needle:?} in {e:?}"),
        }
    }

    // ---------------------------------------------------------------- ValidVault: deposit

    /// ALICE deposits 100 drops (fee 10) into an XRP vault holding 1000 and gets 100 shares.
    fn xrp_deposit(alice_after: u64, vault_after: (&str, &str), pseudo_after: u64, shares_after: u64) -> Vec<Touch> {
        vec![
            modify(VKEY, vault(xrp(), "1000", "1000"), vault(xrp(), vault_after.0, vault_after.1)),
            modify(share_key(), issuance(1000), issuance(1000 + shares_after)),
            modify(root_key(&ALICE), root(&ALICE, 5000), root(&ALICE, alice_after)),
            modify(root_key(&PSEUDO), pseudo_root(1000), pseudo_root(pseudo_after)),
            create(token_key(&ALICE), token(&ALICE, shares_after)),
        ]
    }

    fn deposit_tx() -> Value {
        txn("VaultDeposit", &ALICE, json!({"VaultID": hk(&VKEY), "Amount": "100"}))
    }

    #[test]
    fn a_correct_xrp_deposit_passes_with_and_without_the_fixes() {
        for amendments in [ALL.to_vec(), without(&["fixCleanup3_4_0"]), without(&["fixCleanup3_2_0", "fixCleanup3_4_0"])] {
            vv(&amendments, &[], &xrp_deposit(4890, ("1100", "1100"), 1100, 100), deposit_tx()).unwrap();
        }
    }

    #[test]
    fn a_deposit_whose_totals_do_not_add_up_fails() {
        fails_with(vv(ALL, &[], &xrp_deposit(4890, ("1101", "1100"), 1100, 100), deposit_tx()), "deposit and assets outstanding must add up");
        fails_with(vv(ALL, &[], &xrp_deposit(4890, ("1100", "1099"), 1100, 100), deposit_tx()), "deposit and assets available must add up");
    }

    #[test]
    fn a_deposit_taking_more_from_the_depositor_than_the_vault_got_fails() {
        fails_with(
            vv(ALL, &[], &xrp_deposit(4880, ("1100", "1100"), 1100, 100), deposit_tx()),
            "deposit must change vault and depositor balance by equal amount",
        );
    }

    #[test]
    fn a_deposit_above_the_amount_or_without_shares_fails() {
        fails_with(
            vv(ALL, &[], &xrp_deposit(4790, ("1200", "1200"), 1200, 200), deposit_tx()),
            "deposit must not change vault balance by more than deposited amount",
        );
        let mut touches = xrp_deposit(4890, ("1100", "1100"), 1100, 100);
        touches.pop();
        fails_with(vv(ALL, &[], &touches, deposit_tx()), "deposit must change depositor shares");
        let mut touches = xrp_deposit(4890, ("1100", "1100"), 1100, 100);
        touches[4] = create(token_key(&ALICE), token(&ALICE, 99));
        fails_with(vv(ALL, &[], &touches, deposit_tx()), "deposit must change depositor and vault shares by equal amount");
    }

    #[test]
    fn a_deposit_that_leaves_the_vault_balance_alone_fails() {
        let mut touches = xrp_deposit(4890, ("1100", "1100"), 1100, 100);
        touches.remove(3);
        fails_with(vv(ALL, &[], &touches, deposit_tx()), "deposit must change vault balance");
    }

    #[test]
    fn a_deposit_over_the_maximum_fails() {
        let mut touches = xrp_deposit(4890, ("1100", "1100"), 1100, 100);
        touches[0] = modify(
            VKEY,
            with(vault(xrp(), "1000", "1000"), "AssetsMaximum", json!("1050")),
            with(vault(xrp(), "1100", "1100"), "AssetsMaximum", json!("1050")),
        );
        fails_with(vv(ALL, &[], &touches, deposit_tx()), "deposit assets outstanding must not exceed assets maximum");
    }

    #[test]
    fn a_deposit_changing_loss_unrealized_fails() {
        let mut touches = xrp_deposit(4890, ("1100", "1100"), 1100, 100);
        touches[0] = modify(VKEY, vault(xrp(), "1000", "1000"), with(vault(xrp(), "1100", "1100"), "LossUnrealized", json!("1")));
        fails_with(vv(ALL, &[], &touches, deposit_tx()), "vault transaction must not change loss unrealized");
    }

    /// BOB (the high side of his USD line) deposits 100 USD into a USD vault; the pseudo-account is the low side.
    #[test]
    fn a_correct_iou_deposit_passes_and_a_short_one_fails() {
        let touches = |bob_after: &str| {
            vec![
                modify(VKEY, vault(usd_asset(), "1000", "1000"), vault(usd_asset(), "1100", "1100")),
                modify(share_key(), issuance(1000), issuance(1100)),
                modify(line_key(&BOB), line(&BOB, "500"), line(&BOB, bob_after)),
                modify(line_key(&PSEUDO), line(&PSEUDO, "1000"), line(&PSEUDO, "1100")),
                modify(token_key(&BOB), token(&BOB, 5), token(&BOB, 105)),
            ]
        };
        let t = txn("VaultDeposit", &BOB, json!({"VaultID": hk(&VKEY), "Amount": usd_amount("100")}));
        vv(ALL, &[], &touches("400"), t.clone()).unwrap();
        fails_with(vv(ALL, &[], &touches("450"), t.clone()), "deposit must change vault and depositor balance by equal amount");
        fails_with(vv(ALL, &[], &touches("600"), t), "deposit must decrease depositor balance");
    }

    /// The issuer's own deposit creates the funds: no depositor balance is checked.
    #[test]
    fn an_issuer_deposit_needs_no_depositor_balance() {
        let touches = vec![
            modify(VKEY, vault(usd_asset(), "1000", "1000"), vault(usd_asset(), "1100", "1100")),
            modify(share_key(), issuance(1000), issuance(1100)),
            modify(line_key(&PSEUDO), line(&PSEUDO, "1000"), line(&PSEUDO, "1100")),
            create(token_key(&ISSUER), token(&ISSUER, 100)),
        ];
        let t = txn("VaultDeposit", &ISSUER, json!({"VaultID": hk(&VKEY), "Amount": usd_amount("100")}));
        vv(ALL, &[], &touches, t).unwrap();
    }

    #[test]
    fn deposit_is_refused_once_a_closed_ended_vault_invests() {
        let mut touches = xrp_deposit(4890, ("1100", "1100"), 1100, 100);
        let investing = |v: Value| closed(v, NOW - 100, NOW + 10_000);
        touches[0] = modify(VKEY, investing(vault(xrp(), "1000", "1000")), investing(vault(xrp(), "1100", "1100")));
        fails_with(vv(ALL, &[], &touches, deposit_tx()), "deposit only allowed in Subscription or NoPhase");
        // At the subscription date itself the vault still subscribes.
        let subscribing = |v: Value| closed(v, NOW, NOW + 10_000);
        touches[0] = modify(VKEY, subscribing(vault(xrp(), "1000", "1000")), subscribing(vault(xrp(), "1100", "1100")));
        vv(ALL, &[], &touches, deposit_tx()).unwrap();
    }

    // ---------------------------------------------------------------- ValidVault: who may touch a vault

    #[test]
    fn an_unrelated_transaction_passes() {
        let touches = vec![modify(root_key(&ALICE), root(&ALICE, 100), root(&ALICE, 90))];
        vv(ALL, &[], &touches, txn("AccountSet", &ALICE, json!({}))).unwrap();
        let pseudo = json!({"TransactionType": "EnableAmendment", "Account": "", "Fee": "0", "Sequence": 0});
        check::<ValidVault>(ALL, &[], &[], pseudo, "tesSUCCESS").unwrap();
    }

    #[test]
    fn a_vault_transaction_that_touches_no_vault_fails() {
        let touches = vec![modify(root_key(&ALICE), root(&ALICE, 100), root(&ALICE, 90))];
        fails_with(vv(ALL, &[], &touches, deposit_tx()), "succeeded without modifying a vault");
        // LoanManage only MAY modify a vault.
        vv(ALL, &[], &touches, txn("LoanManage", &ALICE, json!({}))).unwrap();
        // A failed transaction is not checked.
        check::<ValidVault>(ALL, &[], &touches, deposit_tx(), "tecNO_ENTRY").unwrap();
    }

    #[test]
    fn a_payment_touching_a_vault_fails_only_under_single_asset_vault() {
        let touches = vec![modify(VKEY, vault(xrp(), "1000", "1000"), vault(xrp(), "1000", "1000"))];
        let pay = txn("Payment", &ALICE, json!({"Destination": h(&BOB), "Amount": "1"}));
        fails_with(vv(ALL, &[(share_key(), issuance(1000))], &touches, pay.clone()), "updated by a wrong transaction type");
        vv(&without(&["SingleAssetVault"]), &[(share_key(), issuance(1000))], &touches, pay).unwrap();
    }

    #[test]
    fn two_vaults_in_one_transaction_fail() {
        let other = Hash256([0xAB; 32]);
        let touches = vec![
            modify(VKEY, vault(xrp(), "0", "0"), vault(xrp(), "0", "0")),
            modify(other, vault(xrp(), "0", "0"), vault(xrp(), "0", "0")),
        ];
        fails_with(vv(ALL, &[], &touches, txn("VaultSet", &OWNER, json!({}))), "more than a single vault");
    }

    /// Pitwall 97318/tx002: a LoanSet against a vault whose share issuance the fixture left out. rippled failed it at
    /// VaultInvariant.cpp:569 (the read at :547 found no issuance).
    #[test]
    fn a_vault_without_its_share_issuance_fails() {
        let touches = vec![modify(VKEY, vault(xrp(), "1000", "1000"), vault(xrp(), "1000", "900"))];
        let loan_set = txn("LoanSet", &OWNER, json!({"LoanBrokerID": hk(&BKEY)}));
        fails_with(vv(ALL, &[], &touches, loan_set.clone()), "must have shares");
        vv(ALL, &[(share_key(), issuance(1000))], &touches, loan_set).unwrap();
    }

    #[test]
    fn a_loan_is_originated_only_while_a_closed_ended_vault_invests() {
        let loan_set = txn("LoanSet", &OWNER, json!({"LoanBrokerID": hk(&BKEY)}));
        let at = |sub_date: u32| {
            let v = |avail: &str| closed(vault(xrp(), "1000", avail), sub_date, NOW + 10_000);
            vec![modify(VKEY, v("1000"), v("900"))]
        };
        vv(ALL, &[(share_key(), issuance(1000))], &at(NOW - 1), loan_set.clone()).unwrap();
        fails_with(vv(ALL, &[(share_key(), issuance(1000))], &at(NOW + 1), loan_set), "loan origination only allowed in Investment phase");
    }

    #[test]
    fn loss_unrealized_may_change_through_loan_manage_within_the_gap() {
        let manage = txn("LoanManage", &OWNER, json!({}));
        let touches = |loss: &str| vec![modify(VKEY, vault(xrp(), "1000", "600"), with(vault(xrp(), "1000", "600"), "LossUnrealized", json!(loss)))];
        vv(ALL, &[(share_key(), issuance(1000))], &touches("400"), manage.clone()).unwrap();
        fails_with(vv(ALL, &[(share_key(), issuance(1000))], &touches("401"), manage), "loss unrealized must not exceed");
    }

    /// fixCleanup3_4_0: one unit of quantization noise at the AssetsTotal scale is tolerated for an IOU vault, and
    /// a negative loss is an error of its own.
    #[test]
    fn the_loss_gap_tolerates_one_iou_unit_after_fix_cleanup_3_4_0() {
        let manage = txn("LoanManage", &OWNER, json!({}));
        let touches = |loss: &str| {
            vec![modify(
                VKEY,
                vault(usd_asset(), "1000.000000000001", "0"),
                with(vault(usd_asset(), "1000.000000000001", "0"), "LossUnrealized", json!(loss)),
            )]
        };
        let shares = [(share_key(), issuance(1000))];
        vv(ALL, &shares, &touches("1000.000000000002"), manage.clone()).unwrap();
        fails_with(vv(&without(&["fixCleanup3_4_0"]), &shares, &touches("1000.000000000002"), manage.clone()), "loss unrealized must not exceed");
        fails_with(vv(ALL, &shares, &touches("1000.000000000003"), manage.clone()), "loss unrealized must not exceed");
        fails_with(vv(ALL, &shares, &touches("-1"), manage.clone()), "loss unrealized must not be negative");
        vv(&without(&["fixCleanup3_4_0"]), &shares, &touches("-1"), manage).unwrap();
    }

    #[test]
    fn negative_or_inverted_vault_amounts_fail() {
        let set = txn("VaultSet", &OWNER, json!({}));
        let shares = [(share_key(), issuance(1000))];
        let bad = |after: Value| vv(ALL, &shares, &[modify(VKEY, after.clone(), after)], set.clone());
        fails_with(bad(vault(xrp(), "100", "200")), "assets available must not be greater than assets outstanding");
        fails_with(bad(vault(xrp(), "-5", "-10")), "assets outstanding must not be negative");
        fails_with(bad(with(vault(xrp(), "100", "100"), "AssetsMaximum", json!("-1"))), "assets maximum must not be negative");
        let empty = [(share_key(), issuance(0))];
        fails_with(
            vv(ALL, &empty, &[modify(VKEY, vault(xrp(), "100", "100"), vault(xrp(), "100", "100"))], set.clone()),
            "updated zero sized vault must have no assets outstanding",
        );
        let capped = [(share_key(), with(issuance(1000), "MaximumAmount", json!("999")))];
        fails_with(
            vv(ALL, &capped, &[modify(VKEY, vault(xrp(), "100", "100"), vault(xrp(), "100", "100"))], set),
            "updated shares must not exceed maximum",
        );
    }

    // ---------------------------------------------------------------- ValidVault: create, set, delete

    fn create_touches(vault_after: Value, pseudo: Value) -> Vec<Touch> {
        vec![create(VKEY, vault_after), create(share_key(), issuance(0)), create(root_key(&PSEUDO), pseudo)]
    }

    #[test]
    fn a_correct_vault_create_passes() {
        let t = txn("VaultCreate", &OWNER, json!({"Asset": xrp()}));
        vv(ALL, &[], &create_touches(vault(xrp(), "0", "0"), pseudo_root(0)), t).unwrap();
    }

    #[test]
    fn a_vault_created_wrong_fails() {
        let t = txn("VaultCreate", &OWNER, json!({"Asset": xrp()}));
        fails_with(vv(ALL, &[], &create_touches(vault(xrp(), "5", "5"), pseudo_root(0)), t.clone()), "created vault must be empty");
        fails_with(
            vv(ALL, &[], &create_touches(vault(xrp(), "0", "0"), root(&PSEUDO, 0)), t.clone()),
            "shares issuer must be a pseudo-account",
        );
        fails_with(
            vv(ALL, &[], &create_touches(vault(xrp(), "0", "0"), with(root(&PSEUDO, 0), "AMMID", json!(hk(&BKEY)))), t.clone()),
            "must point back to the vault",
        );
        let mut no_root = create_touches(vault(xrp(), "0", "0"), pseudo_root(0));
        no_root.pop();
        fails_with(vv(ALL, &[], &no_root, t.clone()), "shares issuer must exist");
        let wrong_issuer = with(vault(xrp(), "0", "0"), "Account", json!(h(&BOB)));
        fails_with(vv(ALL, &[], &create_touches(wrong_issuer, pseudo_root(0)), t.clone()), "shares issuer and vault pseudo-account must be the same");
        // Only VaultCreate creates.
        fails_with(
            vv(ALL, &[], &create_touches(vault(xrp(), "0", "0"), pseudo_root(0)), txn("LoanSet", &OWNER, json!({}))),
            "created by a wrong transaction type",
        );
    }

    #[test]
    fn a_closed_ended_vault_needs_a_valid_investment_period() {
        let t = txn("VaultCreate", &OWNER, json!({"Asset": xrp()}));
        vv(ALL, &[], &create_touches(closed(vault(xrp(), "0", "0"), NOW, NOW + 180), pseudo_root(0)), t.clone()).unwrap();
        fails_with(
            vv(ALL, &[], &create_touches(closed(vault(xrp(), "0", "0"), NOW, NOW + 179), pseudo_root(0)), t.clone()),
            "RedemptionDate - SubscriptionDate",
        );
        let no_dates = with(vault(xrp(), "0", "0"), "VaultKind", json!(1));
        fails_with(vv(ALL, &[], &create_touches(no_dates, pseudo_root(0)), t), "must have SubscriptionDate and RedemptionDate");
    }

    #[test]
    fn vault_set_must_not_move_assets() {
        let set = txn("VaultSet", &OWNER, json!({"Data": "AB"}));
        let shares = [(share_key(), issuance(1000))];
        vv(ALL, &shares, &[modify(VKEY, vault(xrp(), "1000", "1000"), with(vault(xrp(), "1000", "1000"), "Data", json!("AB")))], set.clone())
            .unwrap();
        fails_with(
            vv(ALL, &shares, &[modify(VKEY, vault(xrp(), "1000", "1000"), vault(xrp(), "1000", "999"))], set.clone()),
            "set must not change assets available",
        );
        fails_with(
            vv(ALL, &shares, &[modify(VKEY, vault(xrp(), "1000", "1000"), vault(xrp(), "1001", "1000"))], set.clone()),
            "set must not change assets outstanding",
        );
        let touches = vec![
            modify(VKEY, vault(xrp(), "1000", "1000"), vault(xrp(), "1000", "1000")),
            modify(root_key(&PSEUDO), pseudo_root(1000), pseudo_root(1001)),
        ];
        fails_with(vv(ALL, &shares, &touches, set), "set must not change vault balance");
    }

    /// AlphaNet: what a vault's manager and valuer do, and a coupon that the vault pays.
    #[test]
    fn a_managed_vaults_books_follow_its_money() {
        let shares = [(share_key(), issuance(1000))];
        let to = |tt: &str, total: &str, available: &str, holds: Option<u64>| {
            let mut touches = vec![modify(VKEY, vault(xrp(), "1000", "1000"), vault(xrp(), total, available))];
            touches.extend(holds.map(|n| modify(root_key(&PSEUDO), pseudo_root(1000), pseudo_root(n))));
            vv(ALL, &shares, &touches, txn(tt, &OWNER, json!({})))
        };
        for tt in ["VaultTrade", "VaultManagerClaim"] {
            to(tt, "900", "900", Some(900)).unwrap();
            fails_with(to(tt, "901", "900", Some(900)), "assets outstanding must add up");
            fails_with(to(tt, "900", "899", Some(900)), "assets available must add up");
            fails_with(to(tt, "900", "900", None), "must change vault balance");
        }
        to("VaultTrade", "1100", "1100", Some(1100)).unwrap();
        fails_with(to("VaultManagerClaim", "1100", "1100", Some(1100)), "must decrease vault balance");
        for tt in ["VaultMark", "VaultManagerSet"] {
            to(tt, "1000", "1000", None).unwrap();
            fails_with(to(tt, "1000", "1000", Some(999)), "must not move the vault's assets");
            fails_with(to(tt, "1000", "999", None), "must not move the vault's assets");
        }
        to("CouponPay", "950", "950", Some(950)).unwrap();
        fails_with(to("CouponPay", "950", "940", Some(940)), "alike");
        fails_with(to("CouponPay", "1050", "1050", Some(1050)), "wrong way");
        let more = [modify(VKEY, vault(xrp(), "1000", "1000"), vault(xrp(), "1000", "1000")), modify(share_key(), issuance(1000), issuance(1001))];
        fails_with(vv(ALL, &[], &more, txn("VaultMark", &OWNER, json!({}))), "must not change shares");
        fails_with(vv(ALL, &shares, &[], txn("VaultTrade", &OWNER, json!({}))), "without modifying a vault");
    }

    /// AlphaNet: a loan is sold by one vault to another.
    #[test]
    fn a_sold_loan_moves_cash_between_two_vaults() {
        const OTHER: Hash256 = Hash256([0xAD; 32]);
        let parts = |v: Value, deployed: &str, income: &str| with(with(with(v, "LEVersion", json!(2)), "AssetsDeployed", json!(deployed)), "YieldUnrealized", json!(income));
        let other = |v: Value| with(v, "Account", json!(h(&BOB)));
        let sale = |seller: Value, buyer: Value, got: u64, paid: u64| {
            let touches = [
                modify(VKEY, parts(vault(xrp(), "1000", "700"), "300", "9"), seller),
                modify(OTHER, other(parts(vault(xrp(), "1000", "1000"), "0", "0")), other(buyer)),
                modify(root_key(&PSEUDO), pseudo_root(700), pseudo_root(got)),
                modify(root_key(&BOB), root(&BOB, 1000), root(&BOB, paid)),
            ];
            vv(ALL, &[], &touches, txn("LoanTransfer", &OWNER, json!({})))
        };
        let sold = |deployed: &str, income: &str| parts(vault(xrp(), "1000", "900"), deployed, income);
        let bought = |deployed: &str, income: &str| parts(vault(xrp(), "1000", "800"), deployed, income);
        sale(sold("100", "2"), bought("200", "7"), 900, 800).unwrap();
        fails_with(sale(sold("100", "2"), bought("200", "8"), 900, 800), "from one vault to the other");
        fails_with(sale(sold("101", "2"), bought("200", "7"), 900, 800), "assets deployed against");
        fails_with(sale(sold("100", "2"), bought("200", "7"), 901, 800), "by the balance change");
        fails_with(sale(with(sold("100", "2"), "AssetsTotal", json!("1001")), bought("200", "7"), 900, 800), "must not change assets total");
        fails_with(sale(sold("100", "-1"), bought("200", "10"), 900, 800), "negative");
        let one = [modify(VKEY, vault(xrp(), "1000", "700"), vault(xrp(), "1000", "900"))];
        fails_with(vv(ALL, &[], &one, txn("LoanTransfer", &OWNER, json!({}))), "exactly two vaults");
    }

    /// AlphaNet: the shares of each class of debt are made with the vault and go with it.
    #[test]
    fn a_vaults_classes_come_and_go_with_it() {
        let on: Vec<&str> = ALL.iter().copied().chain(["StructuredCredit"]).collect();
        let class = {
            let mut id = share_id();
            id[3] = 2;
            id
        };
        let tranches = json!([{"Tranche": {"ShareMPTID": hex::encode_upper(class), "InterestRate": 5, "SubordinationMinimum": 7}}]);
        let v = with(vault(xrp(), "0", "0"), "Tranches", tranches);
        let (key, own) = (keylet::mpt_issuance_key(&class), |n: u64| with(issuance(n), "Sequence", json!(2)));
        let end = |more: Vec<Touch>| {
            let mut touches = vec![delete(VKEY, v.clone()), delete(share_key(), issuance(0))];
            touches.extend(more);
            vv(&on, &[], &touches, txn("VaultDelete", &OWNER, json!({})))
        };
        end(vec![delete(key, own(0))]).unwrap();
        fails_with(end(vec![delete(key, own(3))]), "tranche must have no shares outstanding");
        fails_with(end(vec![]), "exactly its own issuances");
        fails_with(end(vec![delete(key, own(0)), delete(Hash256([9; 32]), with(issuance(0), "Sequence", json!(3)))]), "exactly its own issuances");
        let start = |made: Vec<Touch>| {
            let mut touches = vec![create(VKEY, v.clone()), create(share_key(), issuance(0)), create(root_key(&PSEUDO), pseudo_root(0))];
            touches.extend(made);
            vv(&on, &[], &touches, txn("VaultCreate", &OWNER, json!({})))
        };
        start(vec![create(key, own(0))]).unwrap();
        fails_with(start(vec![]), "issue every tranche");
        fails_with(start(vec![create(key, own(1))]), "issue every tranche");
        fails_with(start(vec![create(key, with(own(0), "Issuer", json!(h(&ALICE))))]), "issue every tranche");
    }

    /// AssetsTotal above the cap is legal when the cap was there before (interest grew the total); after
    /// fixCleanup3_4_0 VaultSet fails only when it supplies or changes the cap.
    #[test]
    fn vault_set_cap_check_follows_fix_cleanup_3_4_0() {
        let capped = |v: Value| with(v, "AssetsMaximum", json!("500"));
        let touches = vec![modify(VKEY, capped(vault(xrp(), "1000", "1000")), with(capped(vault(xrp(), "1000", "1000")), "Data", json!("AB")))];
        let shares = [(share_key(), issuance(1000))];
        let set = txn("VaultSet", &OWNER, json!({"Data": "AB"}));
        vv(ALL, &shares, &touches, set.clone()).unwrap();
        fails_with(vv(&without(&["fixCleanup3_4_0"]), &shares, &touches, set), "set assets outstanding must not exceed assets maximum");
        let supplied = txn("VaultSet", &OWNER, json!({"AssetsMaximum": "500"}));
        fails_with(vv(ALL, &shares, &touches, supplied), "set assets outstanding must not exceed assets maximum");
    }

    /// Before LendingProtocolV1_1 the vault's pseudo-account, asset and share ID are checked here.
    #[test]
    fn vault_identity_is_checked_here_before_lending_protocol_v1_1() {
        let touches = vec![modify(VKEY, vault(xrp(), "1000", "1000"), with(vault(xrp(), "1000", "1000"), "Account", json!(h(&BOB))))];
        let set = txn("VaultSet", &OWNER, json!({}));
        let shares = [(share_key(), issuance(1000))];
        fails_with(vv(&without(&["LendingProtocolV1_1"]), &shares, &touches, set.clone()), "violation of vault immutable data");
        vv(ALL, &shares, &touches, set).unwrap();
    }

    #[test]
    fn vault_delete_needs_an_empty_vault_and_its_shares_gone() {
        let del = txn("VaultDelete", &OWNER, json!({"VaultID": hk(&VKEY)}));
        vv(ALL, &[], &[delete(VKEY, vault(xrp(), "0", "0")), delete(share_key(), issuance(0))], del.clone()).unwrap();
        fails_with(vv(ALL, &[], &[delete(VKEY, vault(xrp(), "0", "0"))], del.clone()), "must also delete shares");
        // Without SingleAssetVault that one is waived, but the emptiness checks are not (rippled returns them
        // unconditionally).
        let off = without(&["SingleAssetVault"]);
        vv(&off, &[], &[delete(VKEY, vault(xrp(), "0", "0"))], del.clone()).unwrap();
        for amendments in [ALL.to_vec(), off] {
            fails_with(
                vv(&amendments, &[], &[delete(VKEY, vault(xrp(), "0", "0")), delete(share_key(), issuance(3))], del.clone()),
                "deleted vault must have no shares outstanding",
            );
            fails_with(
                vv(&amendments, &[], &[delete(VKEY, vault(xrp(), "7", "7")), delete(share_key(), issuance(0))], del.clone()),
                "deleted vault must have no assets outstanding",
            );
        }
        fails_with(
            vv(ALL, &[], &[delete(VKEY, vault(xrp(), "0", "0")), delete(share_key(), issuance(0))], txn("VaultSet", &OWNER, json!({}))),
            "deleted by a wrong transaction type",
        );
        fails_with(
            vv(ALL, &[(share_key(), issuance(0))], &[modify(VKEY, vault(xrp(), "0", "0"), vault(xrp(), "0", "0"))], del),
            "vault deletion succeeded without deleting a vault",
        );
    }

    // ---------------------------------------------------------------- ValidVault: withdraw, clawback

    /// ALICE redeems 100 shares for 100 drops (fee 10).
    fn xrp_withdraw(alice_after: u64) -> Vec<Touch> {
        vec![
            modify(VKEY, vault(xrp(), "1100", "1100"), vault(xrp(), "1000", "1000")),
            modify(share_key(), issuance(1100), issuance(1000)),
            modify(root_key(&ALICE), root(&ALICE, 4890), root(&ALICE, alice_after)),
            modify(root_key(&PSEUDO), pseudo_root(1100), pseudo_root(1000)),
            modify(token_key(&ALICE), token(&ALICE, 150), token(&ALICE, 50)),
        ]
    }

    #[test]
    fn a_correct_withdrawal_passes_and_a_short_one_fails() {
        let t = txn("VaultWithdraw", &ALICE, json!({"VaultID": hk(&VKEY), "Amount": "100"}));
        vv(ALL, &[], &xrp_withdraw(4980), t.clone()).unwrap();
        vv(&without(&["fixCleanup3_4_0", "fixCleanup3_2_0"]), &[], &xrp_withdraw(4980), t.clone()).unwrap();
        fails_with(vv(ALL, &[], &xrp_withdraw(4975), t.clone()), "withdrawal must change vault and destination balance by equal amount");
        fails_with(vv(ALL, &[], &xrp_withdraw(4870), t), "withdrawal must increase destination balance");
    }

    #[test]
    fn a_withdrawal_to_another_account_must_not_also_pay_the_sender() {
        let t = txn("VaultWithdraw", &ALICE, json!({"VaultID": hk(&VKEY), "Amount": "100", "Destination": h(&BOB)}));
        let mut touches = xrp_withdraw(4880);
        touches.push(modify(root_key(&BOB), root(&BOB, 0), root(&BOB, 100)));
        vv(ALL, &[], &touches, t.clone()).unwrap();
        touches[2] = modify(root_key(&ALICE), root(&ALICE, 4890), root(&ALICE, 4885));
        fails_with(vv(ALL, &[], &touches, t), "withdrawal must change one destination balance");
    }

    /// A delegated withdrawal to a third party touches the sender only for its sequence: a present zero delta.
    /// Before fixCleanup3_4_0 that zero counts as a second recipient (rippled's legacy behaviour).
    #[test]
    fn a_delegated_third_party_withdrawal_needs_fix_cleanup_3_4_0() {
        let t = txn("VaultWithdraw", &ALICE, json!({"VaultID": hk(&VKEY), "Amount": "100", "Destination": h(&BOB), "Delegate": h(&ISSUER)}));
        let mut touches = xrp_withdraw(4890);
        touches.push(modify(root_key(&BOB), root(&BOB, 0), root(&BOB, 100)));
        touches.push(modify(root_key(&ISSUER), root(&ISSUER, 100), root(&ISSUER, 90)));
        vv(ALL, &[], &touches, t.clone()).unwrap();
        fails_with(vv(&without(&["fixCleanup3_4_0"]), &[], &touches, t), "withdrawal must change one destination balance");
    }

    /// fixCleanup3_4_0: shares of a fully impaired vault (AssetsTotal == LossUnrealized) redeem for nothing.
    #[test]
    fn a_zero_value_withdrawal_from_an_impaired_vault_needs_fix_cleanup_3_4_0() {
        let impaired = |v: Value| with(v, "LossUnrealized", json!("100"));
        let touches = vec![
            modify(VKEY, impaired(vault(xrp(), "100", "0")), impaired(vault(xrp(), "100", "0"))),
            modify(share_key(), issuance(100), issuance(50)),
            modify(root_key(&ALICE), root(&ALICE, 1000), root(&ALICE, 990)),
            modify(token_key(&ALICE), token(&ALICE, 100), token(&ALICE, 50)),
        ];
        let t = txn("VaultWithdraw", &ALICE, json!({"VaultID": hk(&VKEY), "Amount": {"mpt_issuance_id": hex::encode_upper(share_id()), "value": "50"}}));
        vv(ALL, &[], &touches, t.clone()).unwrap();
        fails_with(vv(&without(&["fixCleanup3_4_0"]), &[], &touches, t), "withdrawal must change vault balance");
    }

    #[test]
    fn withdrawal_is_refused_while_a_closed_ended_vault_invests() {
        let t = txn("VaultWithdraw", &ALICE, json!({"VaultID": hk(&VKEY), "Amount": "100"}));
        let mut touches = xrp_withdraw(4980);
        let investing = |v: Value| closed(v, NOW - 100, NOW + 10_000);
        touches[0] = modify(VKEY, investing(vault(xrp(), "1100", "1100")), investing(vault(xrp(), "1000", "1000")));
        fails_with(vv(ALL, &[], &touches, t.clone()), "withdrawal not allowed during Investment phase");
        let redeeming = |v: Value| closed(v, NOW - 10_000, NOW);
        touches[0] = modify(VKEY, redeeming(vault(xrp(), "1100", "1100")), redeeming(vault(xrp(), "1000", "1000")));
        vv(ALL, &[], &touches, t).unwrap();
    }

    fn usd_clawback() -> Vec<Touch> {
        vec![
            modify(VKEY, vault(usd_asset(), "1100", "1100"), vault(usd_asset(), "1000", "1000")),
            modify(share_key(), issuance(1100), issuance(1000)),
            modify(line_key(&PSEUDO), line(&PSEUDO, "1100"), line(&PSEUDO, "1000")),
            modify(token_key(&BOB), token(&BOB, 100), token(&BOB, 0)),
        ]
    }

    #[test]
    fn the_issuer_claws_back_and_others_may_not() {
        let t = |who: &[u8; 20]| txn("VaultClawback", who, json!({"VaultID": hk(&VKEY), "Holder": h(&BOB)}));
        vv(ALL, &[], &usd_clawback(), t(&ISSUER)).unwrap();
        fails_with(vv(ALL, &[], &usd_clawback(), t(&ALICE)), "clawback may only be performed by the asset issuer");
        let mut touches = usd_clawback();
        touches[3] = modify(token_key(&BOB), token(&BOB, 100), token(&BOB, 1));
        fails_with(vv(ALL, &[], &touches, t(&ISSUER)), "clawback must change holder and vault shares by equal amount");
        let mut touches = usd_clawback();
        touches[0] = modify(VKEY, vault(usd_asset(), "1100", "1100"), vault(usd_asset(), "1000", "1100"));
        fails_with(vv(ALL, &[], &touches, t(&ISSUER)), "clawback and assets available must add up");
    }

    /// The owner may burn the outstanding shares of an empty vault.
    #[test]
    fn the_owner_burns_shares_of_an_empty_vault() {
        let touches = vec![
            modify(VKEY, vault(xrp(), "0", "0"), vault(xrp(), "0", "0")),
            modify(share_key(), issuance(10), issuance(0)),
            delete(token_key(&BOB), token(&BOB, 10)),
        ];
        let t = txn("VaultClawback", &OWNER, json!({"VaultID": hk(&VKEY), "Holder": h(&BOB)}));
        vv(ALL, &[], &touches, t).unwrap();
    }

    #[test]
    fn computing_the_coarsest_scale() {
        let d = |s: Option<i32>| DeltaInfo { delta: Number::ZERO, scale: s };
        assert_eq!(coarsest(&[]), 0);
        assert_eq!(coarsest(&[d(None)]), IOU_MAX_OFFSET);
        assert_eq!(coarsest(&[d(Some(-3)), d(None), d(Some(-1))]), -1);
        assert_eq!(coarsest(&[d(Some(-100)), d(Some(-15))]), -15);
    }

    // ---------------------------------------------------------------- ValidLoanBroker

    fn broker(cover: &str, owner_count: u32) -> Value {
        json!({
            "LedgerEntryType": "LoanBroker", "Flags": 0, "Account": h(&BROKER_PSEUDO), "Owner": h(&OWNER),
            "VaultID": hk(&VKEY), "LoanSequence": 2, "OwnerCount": owner_count, "CoverAvailable": cover,
            "Sequence": 6, "OwnerNode": "0", "VaultNode": "0",
        })
    }

    fn broker_root(balance: u64) -> Value {
        with(root(&BROKER_PSEUDO, balance), "LoanBrokerID", json!(hk(&BKEY)))
    }

    fn lb(amendments: &[&str], extra: &[(Hash256, Value)], touches: &[Touch], tt: &str) -> Result<(), String> {
        let mut all = vec![(VKEY, vault(xrp(), "1000", "1000"))];
        all.extend_from_slice(extra);
        check::<ValidLoanBroker>(amendments, &all, touches, txn(tt, &OWNER, json!({})), "tesSUCCESS")
    }

    fn cover_deposit(cover_after: &str, balance_after: u64) -> Vec<Touch> {
        vec![
            modify(BKEY, broker("50", 1), broker(cover_after, 1)),
            modify(root_key(&BROKER_PSEUDO), broker_root(50), broker_root(balance_after)),
        ]
    }

    #[test]
    fn a_broker_whose_cover_matches_its_pseudo_account_passes() {
        lb(ALL, &[], &cover_deposit("100", 100), "LoanBrokerCoverDeposit").unwrap();
        // A transaction that reaches no broker.
        let touches = vec![modify(line_key(&ALICE), line(&ALICE, "1"), line(&ALICE, "2"))];
        lb(ALL, &[], &touches, "Payment").unwrap();
    }

    #[test]
    fn cover_below_the_pseudo_balance_fails_and_above_it_fails_after_fix_cleanup_3_1_3() {
        fails_with(lb(ALL, &[], &cover_deposit("90", 100), "LoanBrokerCoverDeposit"), "cover available is less than");
        fails_with(lb(ALL, &[], &cover_deposit("110", 100), "LoanBrokerCoverDeposit"), "cover available is greater than");
        lb(&without(&["fixCleanup3_1_3"]), &[], &cover_deposit("110", 100), "LoanBrokerCoverDeposit").unwrap();
    }

    /// 3.5.0's, once LendingProtocolV1_2 is on.
    #[test]
    fn a_private_broker_has_a_domain_and_no_other_flag() {
        let on: Vec<&str> = ALL.iter().copied().chain(["LendingProtocolV1_2"]).collect();
        let to = |amendments: &[&str], flags: u32, domain: Option<&str>| {
            let mut now = with(broker("50", 1), "Flags", json!(flags));
            if let Some(d) = domain {
                now["DomainID"] = json!(d.repeat(32));
            }
            lb(amendments, &[(root_key(&BROKER_PSEUDO), broker_root(50))], &[modify(BKEY, broker("50", 1), now)], "LoanBrokerSet")
        };
        to(&on, 0x10000, Some("07")).unwrap();
        to(&on, 0x10000, None).unwrap();
        fails_with(to(&on, 0, Some("07")), "DomainID");
        fails_with(to(&on, 0x10000, Some("00")), "DomainID");
        fails_with(to(&on, 0x20000, None), "unknown flag");
        to(ALL, 0x20000, None).unwrap();
    }

    fn loan_on(collateral: Option<Value>, extra: Value) -> Value {
        let mut l = json!({"LedgerEntryType": "Loan", "Flags": 0, "LoanBrokerID": hk(&BKEY), "Borrower": h(&ALICE), "PaymentRemaining": 3});
        if let Some(c) = collateral {
            l["CollateralAmount"] = c;
        }
        for (k, v) in extra.as_object().unwrap() {
            l[k] = v.clone();
        }
        l
    }

    /// AlphaNet: a broker holds as much collateral as its loans say.
    #[test]
    fn a_brokers_collateral_is_its_loans() {
        let secured = with(broker("50", 1), "CollateralAsset", usd_asset());
        let line_key = keylet::ripple_state_key(&BROKER_PSEUDO, &ISSUER, &usd());
        let extra = [(BKEY, secured.clone()), (root_key(&BROKER_PSEUDO), broker_root(50))];
        let add = |from: &str, to: &str, says: (&str, &str)| {
            let loan = |v: &str| loan_on(Some(usd_amount(v)), json!({}));
            let touches = [modify(line_key, line(&BROKER_PSEUDO, from), line(&BROKER_PSEUDO, to)), modify(LKEY, loan(says.0), loan(says.1))];
            lb(ALL, &extra, &touches, "LoanPay")
        };
        add("70", "90", ("20", "40")).unwrap();
        add("70", "50", ("20", "0")).unwrap();
        fails_with(add("70", "89", ("20", "40")), "collateral differs");
        fails_with(add("70", "91", ("20", "40")), "collateral differs");
        // Less than the line's last digit may be left over, in the broker's favour.
        add("7000000000000001", "7000000000000003", ("20", "21.5")).unwrap();
        fails_with(add("7000000000000001", "7000000000000002", ("20", "21.5")), "collateral differs");
        // A loan that is gone gave its collateral back.
        let touches = [modify(line_key, line(&BROKER_PSEUDO, "70"), line(&BROKER_PSEUDO, "50")), delete(LKEY, loan_on(Some(usd_amount("20")), json!({})))];
        lb(ALL, &extra, &touches, "LoanDelete").unwrap();
        fails_with(lb(ALL, &extra, &touches[1..], "LoanDelete"), "collateral differs");
        // Collateral of the vault's own asset lies with the cover.
        let of_xrp = |cover: &str| with(broker(cover, 1), "CollateralAsset", xrp());
        let both = |cover: &str, holds: u64| {
            let touches = [
                modify(BKEY, of_xrp("50"), of_xrp(cover)),
                modify(root_key(&BROKER_PSEUDO), broker_root(70), broker_root(holds)),
                modify(LKEY, loan_on(Some(json!("20")), json!({})), loan_on(Some(json!("30")), json!({}))),
            ];
            lb(ALL, &[], &touches, "LoanPay")
        };
        both("55", 85).unwrap();
        fails_with(both("55", 84), "collateral differs");
        fails_with(both("55", 86), "collateral differs");
    }

    /// AlphaNet: a margin call is on a running loan with collateral, and what a defaulted one may recover only falls, by what came in.
    #[test]
    fn a_defaulted_loans_claims_only_fall() {
        const LOST: u32 = 0x0001_0000;
        let secured = with(broker("50", 1), "CollateralAsset", usd_asset());
        let full = |mut l: Value, more: Value| {
            for (f, v) in json!({"TotalValueOutstanding": "9", "PrincipalOutstanding": "9", "PeriodicPayment": "3", "PaymentInterval": 60, "NextPaymentDueDate": 60})
                .as_object().unwrap().iter().chain(more.as_object().unwrap()) {
                l[f] = v.clone();
            }
            l
        };
        let l = |more: Value| full(loan_on(Some(usd_amount("20")), json!({})), more);
        let say = |was: Value, now: Value, t: Value, vault_now: &str, cover: &str| {
            let touches = [
                modify(LKEY, was, now),
                modify(VKEY, vault(xrp(), "1000", "700"), vault(xrp(), "1000", vault_now)),
                modify(BKEY, secured.clone(), with(secured.clone(), "CoverAvailable", json!(cover))),
            ];
            check::<ValidLoan>(ALL, &[], &touches, t, "tesSUCCESS")
        };
        let manage = || txn("LoanManage", &OWNER, json!({}));
        say(l(json!({})), l(json!({"MarginCallTime": 5})), manage(), "700", "50").unwrap();
        let bare = full(loan_on(None, json!({})), json!({"MarginCallTime": 5}));
        fails_with(say(l(json!({})), bare, manage(), "700", "50"), "margin call");
        let lost = |of_vault: &str, of_cover: &str| {
            l(json!({"Flags": LOST, "PaymentRemaining": 0, "NextPaymentDueDate": 0, "TotalValueOutstanding": "0", "PrincipalOutstanding": "0", "RecoveryVault": of_vault, "RecoveryCover": of_cover}))
        };
        say(l(json!({})), lost("30", "10"), manage(), "700", "50").unwrap();
        fails_with(say(l(json!({})), lost("0", "0"), manage(), "700", "50"), "no recovery claims");
        let repay = || txn("LoanPay", &BOB, json!({"LoanID": hk(&LKEY), "Flags": LIQUIDATE}));
        say(lost("30", "10"), lost("10", "10"), repay(), "720", "50").unwrap();
        say(lost("30", "10"), lost("0", "5"), repay(), "730", "55").unwrap();
        fails_with(say(lost("30", "10"), lost("31", "10"), repay(), "700", "50"), "claims increased");
        fails_with(say(lost("30", "10"), lost("20", "5"), repay(), "710", "55"), "cover recovered before");
        fails_with(say(lost("30", "10"), lost("10", "10"), repay(), "719", "50"), "AssetsAvailable rose by other");
        fails_with(say(lost("30", "10"), lost("0", "5"), repay(), "730", "56"), "CoverAvailable rose by other");
    }

    /// AlphaNet: adding or taking back collateral is no payment.
    #[test]
    fn moving_collateral_leaves_vault_and_broker_alone() {
        let l = |c: &str| {
            let more = json!({"TotalValueOutstanding": "9", "PrincipalOutstanding": "9", "PeriodicPayment": "3", "PaymentInterval": 60, "NextPaymentDueDate": 60});
            loan_on(Some(usd_amount(c)), more)
        };
        let add = |more: Vec<Touch>| {
            let mut touches = vec![modify(LKEY, l("20"), l("30"))];
            touches.extend(more);
            let extra = [(VKEY, vault(xrp(), "1000", "700")), (BKEY, with(broker("50", 1), "CollateralAsset", usd_asset()))];
            check::<ValidLoan>(ALL, &extra, &touches, txn("LoanPay", &ALICE, json!({"LoanID": hk(&LKEY), "Flags": 0x0008_0000})), "tesSUCCESS")
        };
        add(vec![]).unwrap();
        fails_with(add(vec![modify(BKEY, broker("50", 1), broker("51", 1))]), "changed a Vault or LoanBroker");
    }

    /// AlphaNet: who repays for a borrower gets that much collateral and the bonus.
    #[test]
    fn a_liquidator_gets_what_the_repayment_buys() {
        // One dollar is worth two drops: the price is of a dollar in XRP.
        let feed = json!({"LedgerEntryType": "Oracle", "LastUpdateTime": NOW + 946_684_800, "PriceDataSeries": [
            {"PriceData": {"BaseAsset": "USD", "QuoteAsset": "XRP", "AssetPrice": "2", "Scale": 6}}]});
        let secured = json!({"CollateralAsset": usd_asset(), "PriceMaxAge": 60, "LiquidationBonus": 10_000,
            "PriceOracles": [{"PriceOracle": {"Owner": h(&OWNER), "OracleDocumentID": 1}}]});
        let mut b = broker("50", 1);
        for (k, v) in secured.as_object().unwrap() {
            b[k] = v.clone();
        }
        let line_key = keylet::ripple_state_key(&BROKER_PSEUDO, &ISSUER, &usd());
        let pay = |who: &[u8; 20], paid: u64, got: &str, left: Value| {
            let kept = (100 - got.parse::<i64>().unwrap()).to_string();
            let touches = [
                modify(line_key, line(&BROKER_PSEUDO, "100"), line(&BROKER_PSEUDO, &kept)),
                modify(LKEY, loan_on(Some(usd_amount("100")), json!({})), loan_on(Some(usd_amount(&kept)), left)),
                modify(line_key_of(who), line(who, "0"), line(who, got)),
                modify(root_key(who), root(who, 5000), root(who, 5000 - 10 - paid)),
            ];
            let extra = [(VKEY, vault(xrp(), "1000", "1000")), (BKEY, b.clone()), (root_key(&BROKER_PSEUDO), broker_root(50)), (keylet::oracle_key(&OWNER, 1), feed.clone())];
            let t = txn("LoanPay", who, json!({"LoanID": hk(&LKEY), "Flags": LIQUIDATE}));
            check::<ValidLoanBroker>(ALL, &extra, &touches, t, "tesSUCCESS")
        };
        // 100 drops and a tenth: 55 dollars.
        pay(&BOB, 100, "55", json!({})).unwrap();
        fails_with(pay(&BOB, 100, "56", json!({})), "more collateral than");
        // A borrower who repays all gets the rest back.
        pay(&ALICE, 100, "100", json!({"PaymentRemaining": 0})).unwrap();
        fails_with(pay(&ALICE, 100, "100", json!({"PaymentRemaining": 1})), "more collateral than");
    }

    fn line_key_of(a: &[u8; 20]) -> Hash256 {
        line_key(a)
    }

    /// An IOU broker's pseudo-account (the high side of its line) holds the negated line balance.
    #[test]
    fn an_iou_brokers_cover_is_its_line_balance() {
        let line_key = keylet::ripple_state_key(&BROKER_PSEUDO, &ISSUER, &usd());
        let extra = [(VKEY, vault(usd_asset(), "1000", "1000"))];
        let touches = |held: &str| {
            vec![modify(BKEY, broker("50", 1), broker("100", 1)), modify(line_key, line(&BROKER_PSEUDO, "50"), line(&BROKER_PSEUDO, held))]
        };
        lb(ALL, &extra, &touches("100"), "LoanBrokerCoverDeposit").unwrap();
        fails_with(lb(ALL, &extra, &touches("101"), "LoanBrokerCoverDeposit"), "cover available is less than");
    }

    #[test]
    fn a_broker_with_bad_numbers_fails() {
        let t = |after: Value| lb(ALL, &[(root_key(&BROKER_PSEUDO), broker_root(50))], &[modify(BKEY, broker("50", 1), after)], "LoanBrokerSet");
        fails_with(t(with(broker("50", 1), "LoanSequence", json!(1))), "sequence number decreased");
        fails_with(t(with(broker("50", 1), "DebtTotal", json!("-1"))), "debt total is negative");
        fails_with(t(broker("-1", 1)), "cover available is negative");
        fails_with(t(with(broker("50", 1), "VaultID", json!(hk(&LKEY)))), "vault ID is invalid");
        t(with(broker("50", 1), "DebtTotal", json!("10"))).unwrap();
    }

    /// A broker reached only through its pseudo-account, a trust line or an MPToken must exist.
    #[test]
    fn a_broker_reached_through_its_pseudo_account_must_exist() {
        let touches = vec![modify(root_key(&BROKER_PSEUDO), broker_root(50), broker_root(60))];
        fails_with(lb(ALL, &[], &touches, "Payment"), "missing");
        let line_key = keylet::ripple_state_key(&BROKER_PSEUDO, &ISSUER, &usd());
        let touches = vec![modify(line_key, line(&BROKER_PSEUDO, "5"), line(&BROKER_PSEUDO, "6"))];
        fails_with(lb(ALL, &[(root_key(&BROKER_PSEUDO), broker_root(50))], &touches, "Payment"), "missing");
        // With the broker on the ledger it is checked like any other (cover 50 = XRP balance 50).
        lb(ALL, &[(root_key(&BROKER_PSEUDO), broker_root(50)), (BKEY, broker("50", 1))], &touches, "Payment").unwrap();
    }

    #[test]
    fn a_broker_without_owned_objects_has_a_one_line_directory() {
        let dir_key = keylet::owner_dir_key(&BROKER_PSEUDO);
        let line_key = keylet::ripple_state_key(&BROKER_PSEUDO, &ISSUER, &usd());
        let dir = |indexes: Vec<String>| json!({"LedgerEntryType": "DirectoryNode", "Owner": h(&BROKER_PSEUDO), "RootIndex": hk(&dir_key), "Indexes": indexes, "Flags": 0});
        let touches = vec![modify(BKEY, broker("50", 0), broker("50", 0))];
        let base = |d: Value| vec![(root_key(&BROKER_PSEUDO), broker_root(50)), (line_key, line(&BROKER_PSEUDO, "0")), (dir_key, d)];
        lb(ALL, &base(dir(vec![hk(&line_key)])), &touches, "LoanBrokerSet").unwrap();
        fails_with(lb(ALL, &base(dir(vec![hk(&line_key), hk(&LKEY)])), &touches, "LoanBrokerSet"), "multiple indexes");
        fails_with(lb(ALL, &base(with(dir(vec![hk(&line_key)]), "IndexNext", json!("1"))), &touches, "LoanBrokerSet"), "multiple directory pages");
        fails_with(lb(ALL, &base(dir(vec![hk(&LKEY)])), &touches, "LoanBrokerSet"), "directory corrupt");
        fails_with(lb(ALL, &base(dir(vec![hk(&VKEY)])), &touches, "LoanBrokerSet"), "unexpected entry");
    }

    #[test]
    fn broker_deletion_rules_follow_lending_protocol_v1_1() {
        let gone = |b: Value| vec![delete(BKEY, b), delete(root_key(&BROKER_PSEUDO), broker_root(0))];
        lb(ALL, &[], &gone(broker("0", 0)), "LoanBrokerDelete").unwrap();
        fails_with(lb(ALL, &[], &gone(broker("0", 0)), "Payment"), "other than LoanBrokerDelete");
        lb(&without(&["LendingProtocolV1_1"]), &[], &gone(broker("0", 0)), "Payment").unwrap();
        fails_with(lb(ALL, &[], &gone(broker("0", 1)), "LoanBrokerDelete"), "non-zero owner count");
        fails_with(lb(ALL, &[], &gone(with(broker("0", 0), "DebtTotal", json!("5"))), "LoanBrokerDelete"), "non-zero debt total");
        // Debt that rounds to zero at the vault's scale (whole drops) is dust.
        lb(ALL, &[], &gone(with(broker("0", 0), "DebtTotal", json!("0.4"))), "LoanBrokerDelete").unwrap();
        let mut two = gone(broker("0", 0));
        two.push(delete(Hash256([0xBC; 32]), broker("0", 0)));
        fails_with(lb(ALL, &[], &two, "LoanBrokerDelete"), "more than one Loan Broker deleted");
    }

    // ---------------------------------------------------------------- ValidLoan

    fn loan(remaining: u32, principal: &str, total: &str) -> Value {
        json!({
            "LedgerEntryType": "Loan", "Flags": 0, "LoanBrokerID": hk(&BKEY), "Borrower": h(&ALICE),
            "LoanSequence": 1, "LoanScale": 0, "StartDate": NOW, "PaymentInterval": 400,
            "PaymentRemaining": remaining, "NextPaymentDueDate": NOW + 400, "PeriodicPayment": "105",
            "PrincipalOutstanding": principal, "TotalValueOutstanding": total, "OwnerNode": "0", "LoanBrokerNode": "0",
        })
    }

    fn paid_off() -> Value {
        let mut l = loan(0, "0", "0");
        l.as_object_mut().unwrap().remove("NextPaymentDueDate");
        l
    }

    fn vl_with(amendments: &[&str], vault_obj: Value, touches: &[Touch], tt: &str, result: &str) -> Result<(), String> {
        let extra = [(VKEY, vault_obj), (BKEY, broker("0", 1))];
        check::<ValidLoan>(amendments, &extra, touches, txn(tt, &ALICE, json!({})), result)
    }

    fn vl(amendments: &[&str], touches: &[Touch], tt: &str) -> Result<(), String> {
        vl_with(amendments, vault(xrp(), "1000", "1000"), touches, tt, "tesSUCCESS")
    }

    #[test]
    fn a_new_loan_passes_and_only_loan_set_creates_one() {
        vl(ALL, &[create(LKEY, loan(10, "1000", "1050"))], "LoanSet").unwrap();
        fails_with(vl(ALL, &[create(LKEY, loan(10, "1000", "1050"))], "LoanPay"), "created by a transaction other than LoanSet");
        vl(&without(&["LendingProtocolV1_1"]), &[create(LKEY, loan(10, "1000", "1050"))], "LoanPay").unwrap();
    }

    #[test]
    fn payments_remaining_and_paid_off_agree() {
        fails_with(vl(ALL, &[create(LKEY, loan(0, "1000", "1050"))], "LoanSet"), "has not been paid off");
        fails_with(vl(ALL, &[create(LKEY, loan(3, "0", "0"))], "LoanSet"), "still has payments remaining");
        fails_with(
            vl(ALL, &[modify(LKEY, loan(1, "100", "105"), loan(0, "0", "0"))], "LoanPay"),
            "zero payments must have zero next payment due date",
        );
        vl(ALL, &[modify(LKEY, loan(1, "100", "105"), paid_off())], "LoanPay").unwrap();
        vl(&without(&["LendingProtocolV1_1"]), &[modify(LKEY, loan(1, "100", "105"), loan(0, "0", "0"))], "LoanPay").unwrap();
    }

    #[test]
    fn negative_fees_and_a_zero_periodic_payment_fail() {
        fails_with(vl(ALL, &[create(LKEY, with(loan(10, "1000", "1050"), "LatePaymentFee", json!("-1")))], "LoanSet"), "LatePaymentFee is negative");
        fails_with(vl(ALL, &[create(LKEY, with(loan(10, "1000", "1050"), "PeriodicPayment", json!("0")))], "LoanSet"), "PeriodicPayment is zero");
    }

    #[test]
    fn the_flags_change_only_through_their_transactions() {
        let flagged = |f: u32| with(loan(10, "1000", "1050"), "Flags", json!(f));
        let change = |f: u32, tt: &str, amendments: &[&str]| vl(amendments, &[modify(LKEY, loan(10, "1000", "1050"), flagged(f))], tt);
        fails_with(change(LSF_LOAN_OVERPAYMENT, "LoanManage", without(&["LendingProtocolV1_1"]).as_slice()), "Overpayment flag changed");
        change(LSF_LOAN_OVERPAYMENT, "LoanManage", ALL).unwrap();
        change(LSF_LOAN_IMPAIRED, "LoanManage", ALL).unwrap();
        fails_with(change(LSF_LOAN_IMPAIRED, "LoanBrokerSet", ALL), "lsfLoanImpaired changed outside");
        change(LSF_LOAN_DEFAULT, "LoanManage", ALL).unwrap();
        fails_with(change(LSF_LOAN_DEFAULT, "LoanPay", ALL), "lsfLoanDefault changed outside");
        change(LSF_LOAN_DEFAULT, "LoanPay", without(&["LendingProtocolV1_1"]).as_slice()).unwrap();
    }

    #[test]
    fn a_loan_needs_its_broker_and_vault() {
        let touches = [modify(LKEY, loan(10, "1000", "1050"), with(loan(10, "1000", "1050"), "LoanBrokerID", json!(hk(&LKEY))))];
        fails_with(vl(ALL, &touches, "LoanManage"), "Loan broker does not exist");
        let extra = [(BKEY, broker("0", 1))];
        let r = check::<ValidLoan>(ALL, &extra, &[modify(LKEY, loan(10, "1000", "1050"), loan(10, "1000", "1050"))], txn("LoanManage", &ALICE, json!({})), "tesSUCCESS");
        fails_with(r, "Loan broker vault does not exist");
    }

    #[test]
    fn interest_due_may_dip_one_unit_below_zero_for_an_iou() {
        let mfo = |l: Value, f: &str| with(l, "ManagementFeeOutstanding", json!(f));
        fails_with(vl(ALL, &[create(LKEY, mfo(loan(10, "1000", "1050"), "51"))], "LoanSet"), "interest due is negative");
        let usd_vault = vault(usd_asset(), "1000", "1000");
        let scaled = |principal: &str| with(loan(10, principal, "1000"), "LoanScale", json!(-2));
        vl_with(ALL, usd_vault.clone(), &[create(LKEY, scaled("1000.01"))], "LoanSet", "tesSUCCESS").unwrap();
        fails_with(vl_with(ALL, usd_vault, &[create(LKEY, scaled("1000.02"))], "LoanSet", "tesSUCCESS"), "interest due is negative");
    }

    #[test]
    fn a_loan_payment_lowers_the_balance_and_advances_the_schedule() {
        let after = |remaining: u32, principal: &str, total: &str, due: u32| {
            with(loan(remaining, principal, total), "NextPaymentDueDate", json!(due))
        };
        let pay = |a: Value| vl(ALL, &[modify(LKEY, loan(10, "1000", "1050"), a)], "LoanPay");
        pay(after(9, "900", "945", NOW + 800)).unwrap();
        pay(after(8, "800", "840", NOW + 1200)).unwrap();
        pay(after(9, "1000", "1049", NOW + 800)).unwrap();
        fails_with(pay(after(9, "1001", "1049", NOW + 800)), "must not increase PrincipalOutstanding");
        fails_with(pay(after(9, "900", "1051", NOW + 800)), "must not increase TotalValueOutstanding");
        fails_with(pay(after(9, "1000", "1050", NOW + 800)), "must decrease PrincipalOutstanding or TotalValueOutstanding");
        fails_with(pay(after(10, "900", "945", NOW + 800)), "must decrease PaymentRemaining");
        fails_with(pay(after(9, "900", "945", NOW + 700)), "positive multiple of PaymentInterval");
        fails_with(pay(after(9, "900", "945", NOW + 400)), "positive multiple of PaymentInterval");
        // A failed payment is not held to the post-conditions.
        vl_with(ALL, vault(xrp(), "1000", "1000"), &[modify(LKEY, loan(10, "1000", "1050"), after(10, "1000", "1050", NOW + 400))], "LoanPay", "tecKILLED")
            .unwrap();
    }

    #[test]
    fn only_loan_delete_deletes_a_loan() {
        vl(ALL, &[delete(LKEY, paid_off())], "LoanDelete").unwrap();
        fails_with(vl(ALL, &[delete(LKEY, paid_off())], "LoanManage"), "other than LoanDelete");
        vl(&without(&["LendingProtocolV1_1"]), &[delete(LKEY, paid_off())], "LoanManage").unwrap();
        // Before LendingProtocolV1_1 a deleted loan gets the per-entry checks.
        fails_with(vl(&without(&["LendingProtocolV1_1"]), &[delete(LKEY, loan(0, "5", "5"))], "LoanDelete"), "has not been paid off");
    }

    #[test]
    fn a_closed_ended_loan_matures_a_minute_before_redemption() {
        let v = closed(vault(xrp(), "1000", "1000"), NOW - 100, NOW + 1000);
        vl_with(ALL, v.clone(), &[create(LKEY, loan(2, "1000", "1050"))], "LoanSet", "tesSUCCESS").unwrap();
        fails_with(vl_with(ALL, v, &[create(LKEY, loan(3, "1000", "1050"))], "LoanSet", "tesSUCCESS"), "must precede RedemptionDate");
    }

    // ---------------------------------------------------------------- ValidVault: IOU rounding, MPT assets, sponsors

    /// ALICE withdraws from a USD vault to BOB, whose line (1e9 USD, exponent -6) is coarser than the vault's: what
    /// the vault paid is below BOB's precision, so his line is touched with a zero delta.
    fn withdraw_below_precision(vault_before: &str, vault_after: &str) -> Vec<Touch> {
        vec![
            modify(VKEY, vault(usd_asset(), vault_before, vault_before), vault(usd_asset(), vault_after, vault_after)),
            modify(share_key(), issuance(1000), issuance(999)),
            modify(line_key(&PSEUDO), line(&PSEUDO, vault_before), line(&PSEUDO, vault_after)),
            modify(line_key(&BOB), line(&BOB, "1000000000"), line(&BOB, "1000000000")),
            modify(token_key(&ALICE), token(&ALICE, 10), token(&ALICE, 9)),
            modify(root_key(&ALICE), root(&ALICE, 5000), root(&ALICE, 4990)),
        ]
    }

    #[test]
    fn an_iou_withdrawal_lost_below_the_destinations_precision_is_tolerated_after_fix_cleanup_3_2_0() {
        let t = txn("VaultWithdraw", &ALICE, json!({"VaultID": hk(&VKEY), "Amount": usd_amount("0.0000000001"), "Destination": h(&BOB)}));
        // destroyedIsSubUlp: 1e-10 rounds to nothing at BOB's scale (1e-6).
        vv(ALL, &[], &withdraw_below_precision("1", "0.9999999999"), t.clone()).unwrap();
        vv(&without(&["fixCleanup3_4_0"]), &[], &withdraw_below_precision("1", "0.9999999999"), t.clone()).unwrap();
        // Before fixCleanup3_2_0 a destination delta of zero is refused.
        fails_with(
            vv(&without(&["fixCleanup3_2_0"]), &[], &withdraw_below_precision("1", "0.9999999999"), t.clone()),
            "withdrawal must increase destination balance",
        );
        // A whole unit that reaches nobody is not sub-ULP at BOB's scale.
        fails_with(vv(ALL, &[], &withdraw_below_precision("2", "1"), t), "withdrawal must change vault and destination balance by equal amount");
    }

    /// An MPT issued by ISSUER (sequence 9), the asset of an MPT vault.
    fn asset_mpt() -> [u8; 24] {
        let mut id = [0u8; 24];
        id[..4].copy_from_slice(&9u32.to_be_bytes());
        id[4..].copy_from_slice(&ISSUER);
        id
    }

    fn asset_mpt_json() -> Value {
        json!({"mpt_issuance_id": hex::encode_upper(asset_mpt())})
    }

    fn holding_key(holder: &[u8; 20]) -> Hash256 {
        keylet::mptoken_key(&keylet::mpt_issuance_key(&asset_mpt()), holder)
    }

    fn holding(holder: &[u8; 20], amount: u64) -> Value {
        json!({
            "LedgerEntryType": "MPToken", "Account": h(holder), "MPTokenIssuanceID": hex::encode_upper(asset_mpt()),
            "MPTAmount": amount.to_string(), "Flags": 0, "OwnerNode": "0",
        })
    }

    #[test]
    fn a_deposit_into_an_mpt_vault_moves_mptokens() {
        let touches = |alice_after: u64| {
            vec![
                modify(VKEY, vault(asset_mpt_json(), "1000", "1000"), vault(asset_mpt_json(), "1100", "1100")),
                modify(share_key(), issuance(1000), issuance(1100)),
                modify(holding_key(&ALICE), holding(&ALICE, 500), holding(&ALICE, alice_after)),
                modify(holding_key(&PSEUDO), holding(&PSEUDO, 1000), holding(&PSEUDO, 1100)),
                create(token_key(&ALICE), token(&ALICE, 100)),
                modify(root_key(&ALICE), root(&ALICE, 5000), root(&ALICE, 4990)),
            ]
        };
        let amount = json!({"mpt_issuance_id": hex::encode_upper(asset_mpt()), "value": "100"});
        let t = txn("VaultDeposit", &ALICE, json!({"VaultID": hk(&VKEY), "Amount": amount}));
        vv(ALL, &[], &touches(400), t.clone()).unwrap();
        fails_with(vv(ALL, &[], &touches(450), t.clone()), "deposit must change vault and depositor balance by equal amount");
        // An MPT is integral: no one-unit tolerance.
        fails_with(vv(ALL, &[], &touches(399), t), "deposit must change vault and depositor balance by equal amount");
    }

    /// ALICE withdraws 100 drops to BOB, who sponsors her fee (SponsorFlags = spfSponsorFee); ALICE's root is
    /// touched with no balance change.
    fn sponsored_withdraw(bob_after: u64) -> Vec<Touch> {
        let mut touches = xrp_withdraw(4890);
        touches.push(modify(root_key(&BOB), root(&BOB, 1000), root(&BOB, bob_after)));
        touches
    }

    #[test]
    fn the_fee_is_added_back_only_to_the_account_root_that_paid_it() {
        let t = txn(
            "VaultWithdraw",
            &ALICE,
            json!({"VaultID": hk(&VKEY), "Amount": "100", "Destination": h(&BOB), "Sponsor": h(&BOB), "SponsorFlags": 1}),
        );
        // Co-signed: BOB's own balance paid the fee, so +90 is +100 net.
        vv(ALL, &[], &sponsored_withdraw(1090), t.clone()).unwrap();
        fails_with(vv(ALL, &[], &sponsored_withdraw(1100), t.clone()), "withdrawal must change vault and destination balance by equal amount");
        // Pre-funded: the fee came out of the Sponsorship object, so BOB's balance shows the whole payout.
        let prefunded = [(sponsorship_key(&BOB, &ALICE), json!({"LedgerEntryType": "Sponsorship", "Flags": 0}))];
        vv(ALL, &prefunded, &sponsored_withdraw(1100), t.clone()).unwrap();
        fails_with(vv(ALL, &prefunded, &sponsored_withdraw(1090), t.clone()), "withdrawal must change vault and destination balance by equal amount");
        // Before fixCleanup3_4_0 only tx[sfAccount] could get the fee back, and her untouched-balance zero counts as a
        // second recipient: rippled's legacy verdict.
        fails_with(vv(&without(&["fixCleanup3_4_0"]), &[], &sponsored_withdraw(1090), t), "withdrawal must change one destination balance");
    }

    #[test]
    fn the_sponsorship_key_is_namespace_gt_then_both_accounts() {
        let mut buf = vec![0x00, b'>'];
        buf.extend_from_slice(&BOB);
        buf.extend_from_slice(&ALICE);
        assert!(sponsorship_key(&BOB, &ALICE) == crate::shamap::hash::sha512_half(&buf));
        assert!(sponsorship_key(&BOB, &ALICE) != sponsorship_key(&ALICE, &BOB));
    }

    // ---------------------------------------------------------------- ValidLoanBroker: an MPT asset

    #[test]
    fn an_mpt_brokers_cover_is_its_mptoken() {
        let key = holding_key(&BROKER_PSEUDO);
        let extra = |cover: &str| {
            vec![
                (VKEY, vault(asset_mpt_json(), "1000", "1000")),
                (root_key(&BROKER_PSEUDO), broker_root(0)),
                (BKEY, broker(cover, 1)),
            ]
        };
        let deposit = |held: u64| vec![modify(BKEY, broker("50", 1), broker("100", 1)), modify(key, holding(&BROKER_PSEUDO, 50), holding(&BROKER_PSEUDO, held))];
        lb(ALL, &extra("50"), &deposit(100), "LoanBrokerCoverDeposit").unwrap();
        fails_with(lb(ALL, &extra("50"), &deposit(101), "LoanBrokerCoverDeposit"), "cover available is less than");
        fails_with(lb(ALL, &extra("50"), &deposit(99), "LoanBrokerCoverDeposit"), "cover available is greater than");
        // Reached only through the pseudo-account's MPToken.
        let token_only = [modify(key, holding(&BROKER_PSEUDO, 90), holding(&BROKER_PSEUDO, 100))];
        lb(ALL, &extra("100"), &token_only, "Payment").unwrap();
        fails_with(lb(ALL, &extra("90"), &token_only, "Payment"), "cover available is less than");
    }

    /// A gateway on many touched lines is one candidate.
    #[test]
    fn touched_line_holders_are_collected_once() {
        let mut check = ValidLoanBroker::default();
        let lines: Vec<(Hash256, Value)> = [ALICE, BOB, OWNER].iter().map(|a| (line_key(a), line(a, "1"))).collect();
        for (k, v) in &lines {
            check.visit(&Change { key: k, is_delete: false, before: Some(v), after: Some(v) });
        }
        assert_eq!(check.holders.len(), 4, "ALICE, BOB, OWNER and ISSUER once");
    }

    // ---------------------------------------------------------------- end to end through the engine

    /// What a vault needs, as tx::vault's own tests run it.
    const E2E_RULES: &[&str] = &[
        "SingleAssetVault", "LendingProtocol", "MPTokensV1", "PermissionedDomains", "Credentials",
        "fixCleanup3_1_3", "fixCleanup3_2_0", "fixCleanup3_3_0", "fixCleanup3_4_0",
    ];

    fn e2e_state() -> crate::ledger::state::LedgerState {
        let mut st = state_with(E2E_RULES);
        for a in [OWNER, BOB] {
            let r = json!({"LedgerEntryType": "AccountRoot", "Account": h(&a), "Balance": "50000000", "Sequence": 5, "OwnerCount": 0, "Flags": 0});
            put(&mut st, root_key(&a), &r);
        }
        st
    }

    fn e2e_tx(kind: &str, account: &[u8; 20], fields: Value) -> crate::ledger::transactor::TxFields {
        let mut t = json!({"TransactionType": kind, "Account": h(account), "Fee": "10", "Sequence": 5, "hash": "AB".repeat(32)});
        for (k, v) in fields.as_object().unwrap() {
            t[k] = v.clone();
        }
        tx(t)
    }

    fn read_obj(st: &crate::ledger::state::LedgerState, key: &Hash256) -> Value {
        serde_json::from_slice(&st.read_json(key).expect("object")).expect("json")
    }

    fn edit(st: &mut crate::ledger::state::LedgerState, key: Hash256, change: impl FnOnce(&mut Value)) {
        let mut v = read_obj(st, &key);
        change(&mut v);
        put(st, key, &v);
    }

    /// Apply through the engine and keep the result (the account's Sequence put back to 5, as tx::vault's tests do).
    fn commit(st: &mut crate::ledger::state::LedgerState, t: &crate::ledger::transactor::TxFields) {
        let mods = {
            let mut sb = Sandbox::new(st);
            let (r, _) = crate::tx::dispatch::apply_on_sandbox(t, &mut sb);
            assert_eq!(r.code_str(), "tesSUCCESS", "{} must apply", t.tx_type);
            sb.into_modifications()
        };
        crate::ledger::sandbox::apply_modifications(st, mods).expect("apply");
        edit(st, root_key(&t.account), |v| v["Sequence"] = json!(5));
    }

    /// Apply `t` through the engine on `st`, build its metadata changes as the node does, and run every check with
    /// the keys it wrote back unchanged (or, `with_unchanged` false, without them). Also returns how many there were.
    fn e2e_check(st: &crate::ledger::state::LedgerState, t: &crate::ledger::transactor::TxFields, with_unchanged: bool) -> (Vec<super::super::Failure>, usize) {
        let mut sb = Sandbox::new(st);
        let (r, _) = crate::tx::dispatch::apply_on_sandbox(t, &mut sb);
        assert_eq!(r.code_str(), "tesSUCCESS", "{} must apply", t.tx_type);
        let own = sb.into_changes();
        let mut stamped = own.mods.clone();
        let tx_hash = "AB".repeat(32);
        crate::ledger::threading::stamp_threading(&mut stamped, &|k: &Hash256| st.read_json(k), &tx_hash, 101);
        let nodes = crate::ledger::tx_meta::node_changes(st, &stamped, &own);
        let mut unchanged: Vec<Hash256> = own.unchanged.iter().copied().collect();
        unchanged.sort_unstable_by_key(|k| k.0);
        let count = unchanged.len();
        let given = if with_unchanged { unchanged } else { Vec::new() };
        let failures = super::super::check_transaction(st, &HashMap::new(), &nodes, &given, t, "tesSUCCESS", t.fee, 101, Some(NOW));
        (failures, count)
    }

    /// A VaultSet re-sending the vault's own Data: the engine writes the vault back unchanged, which the metadata
    /// leaves out but rippled's checks visit.
    fn vault_set_unchanged() -> (crate::ledger::state::LedgerState, crate::ledger::transactor::TxFields) {
        let mut st = e2e_state();
        commit(&mut st, &e2e_tx("VaultCreate", &OWNER, json!({"Asset": xrp(), "Data": "AB"})));
        let key = keylet::vault_key(&OWNER, 5);
        assert_eq!(read_obj(&st, &key)["Data"], json!("AB"));
        let set = e2e_tx("VaultSet", &OWNER, json!({"VaultID": hk(&key), "Data": "AB"}));
        (st, set)
    }

    /// The owner burning the shares left in a vault whose assets were lost: the vault is written back unchanged.
    fn owner_burn_unchanged() -> (crate::ledger::state::LedgerState, crate::ledger::transactor::TxFields) {
        let mut st = e2e_state();
        commit(&mut st, &e2e_tx("VaultCreate", &OWNER, json!({"Asset": xrp()})));
        let key = keylet::vault_key(&OWNER, 5);
        commit(&mut st, &e2e_tx("VaultDeposit", &BOB, json!({"VaultID": hk(&key), "Amount": "1000"})));
        let pseudo = account(&read_obj(&st, &key), "Account").expect("pseudo-account");
        edit(&mut st, key, |v| {
            let o = v.as_object_mut().unwrap();
            o.remove("AssetsTotal");
            o.remove("AssetsAvailable");
        });
        edit(&mut st, root_key(&pseudo), |v| v["Balance"] = json!("0"));
        let claw = e2e_tx("VaultClawback", &OWNER, json!({"VaultID": hk(&key), "Holder": h(&BOB)}));
        (st, claw)
    }

    #[test]
    fn end_to_end_an_unchanged_vault_is_visited() {
        for (name, (st, t)) in [("VaultSet", vault_set_unchanged()), ("VaultClawback", owner_burn_unchanged())] {
            let (failures, unchanged) = e2e_check(&st, &t, true);
            assert!(unchanged >= 1, "{name}: the engine writes the vault back unchanged");
            assert!(failures.iter().all(|f| !matches!(f.check, "ValidVault" | "ValidLoanBroker" | "ValidLoan")), "{name}: {failures:?}");
            // Without the unchanged keys the vault looks untouched: the gap the framework closes.
            let (failures, _) = e2e_check(&st, &t, false);
            assert!(
                failures.iter().any(|f| f.check == "ValidVault" && f.why.contains("without modifying a vault")),
                "{name}: {failures:?}"
            );
        }
    }

    /// The same two transactions pass all 32 checks, not only this group's.
    #[test]
    fn end_to_end_every_check_passes_the_unchanged_vault_transactions() {
        for (name, (st, t)) in [("VaultSet", vault_set_unchanged()), ("VaultClawback", owner_burn_unchanged())] {
            let (failures, _) = e2e_check(&st, &t, true);
            assert!(failures.is_empty(), "{name}: {failures:?}");
        }
    }
}
