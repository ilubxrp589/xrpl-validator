//! What a `Delegate` may do, on AlphaNet's build `c755b98` (its profile): `Transactor::checkPermission`, which runs before
//! the signature is judged. The account's Delegate entry lists what the delegate may do: whole transaction types (the
//! type's number plus one), or granular permissions (`permissions.macro`), each a part of one type: the flags and fields
//! it allows, and for a TrustSet and a Payment what `checkGranularSemantics` asks. Without one that fits:
//! `terNO_DELEGATE_PERMISSION`, held (the grant may be new).
//!
//! Also which types may be delegated at all (`preflight1`: `temINVALID`), and `DelegateSet::preflight`, which refuses to
//! grant any other. `docs/post-quantum/firewall-and-delegates-2026-12-23.md`.

use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::HeldAsset;
use xrpl_ledger::tx::st_number::Amount;

use super::super::alphanet_types::delegable;
use super::super::amount::{amount, issuer, more};
use super::super::preflight::type_feature;
use super::firewall::{permissions, TT_TRUST_SET};
use super::second::{delegate_key, has, who, F};
use super::*;

pub(super) const LT_DELEGATE: u16 = 0x0083;
const LT_RIPPLE_STATE: u16 = 0x0072;
const TT_PAYMENT: u16 = 0;
const TT_ACCOUNT_SET: u16 = 3;
const TT_MPTOKEN_ISSUANCE_SET: u16 = 56;
/// `kPermissionMaxSize`.
const MAX_PERMISSIONS: usize = 10;

/// `tfUniversal`: every permission allows these.
const TF_UNIVERSAL: u32 = 0xC000_0000;
const PAYMENT_MINT: u32 = 65_545;
const PAYMENT_BURN: u32 = 65_546;

const AMOUNT: F = (6, 1);
const BALANCE: F = (6, 2);
const LIMIT_AMOUNT: F = (6, 3);
const LOW_LIMIT: F = (6, 6);
const HIGH_LIMIT: F = (6, 7);
const SEND_MAX: F = (6, 9);
const ACCOUNT: F = (8, 1);
const DESTINATION: F = (8, 3);
const AUTHORIZE: F = (8, 5);

/// Destination, Amount, SendMax, InvoiceID, DestinationTag, CredentialIDs.
const DIRECT: &[F] = &[DESTINATION, AMOUNT, SEND_MAX, (5, 17), (2, 14), (19, 5)];
/// MPTokenIssuanceID, Holder.
const TOKEN: &[F] = &[(21, 1), (8, 11)];

/// `permissions.macro`: its value, its type, the flags it allows beside the universal ones, its fields.
const GRANULAR: &[(u32, u16, u32, &[F])] = &[
    // TrustlineAuthorize, TrustlineFreeze, TrustlineUnfreeze: tfSetfAuth, tfSetFreeze, tfClearFreeze.
    (65_537, TT_TRUST_SET, 0x0001_0000, &[LIMIT_AMOUNT]),
    (65_538, TT_TRUST_SET, 0x0010_0000, &[LIMIT_AMOUNT]),
    (65_539, TT_TRUST_SET, 0x0020_0000, &[LIMIT_AMOUNT]),
    // AccountDomainSet, AccountEmailHashSet, AccountMessageKeySet, AccountTransferRateSet, AccountTickSizeSet.
    (65_540, TT_ACCOUNT_SET, 0, &[(7, 7)]),
    (65_541, TT_ACCOUNT_SET, 0, &[(4, 1)]),
    (65_542, TT_ACCOUNT_SET, 0, &[(7, 2)]),
    (65_543, TT_ACCOUNT_SET, 0, &[(2, 11)]),
    (65_544, TT_ACCOUNT_SET, 0, &[(16, 16)]),
    (PAYMENT_MINT, TT_PAYMENT, 0, DIRECT),
    (PAYMENT_BURN, TT_PAYMENT, 0, DIRECT),
    // MPTokenIssuanceLock, MPTokenIssuanceUnlock: tfMPTLock, tfMPTUnlock.
    (65_547, TT_MPTOKEN_ISSUANCE_SET, 1, TOKEN),
    (65_548, TT_MPTOKEN_ISSUANCE_SET, 2, TOKEN),
];

/// `TxFormats::getCommonFields`: every permission allows these.
const COMMON: &[F] = &[
    (1, 2),    // TransactionType
    (2, 1),    // NetworkID
    (2, 2),    // Flags
    (2, 3),    // SourceTag
    (2, 4),    // Sequence
    (2, 27),   // LastLedgerSequence
    (2, 29),   // OperationLimit
    (2, 41),   // TicketSequence
    (2, 74),   // SponsorFlags
    (5, 5),    // PreviousTxnID
    (5, 9),    // AccountTxnID
    (6, 8),    // Fee
    (7, 3),    // SigningPubKey
    (7, 4),    // TxnSignature
    (8, 1),    // Account
    (8, 12),   // Delegate
    (8, 27),   // Sponsor
    (14, 38),  // SponsorSignature
    (14, 254), // PasskeySignature
    (15, 3),   // Signers
    (15, 9),   // Memos
];

/// `Permission::isDelegable`: whether an account may grant this.
fn grantable(value: u32) -> bool {
    let on = |tt| matches!(type_feature(tt), Ok(f) if f.map_or(true, |f| amendment_enabled(f) != Some(false)));
    match GRANULAR.iter().find(|g| g.0 == value) {
        Some(g) => on(g.1),
        None => value.checked_sub(1).and_then(|tt| u16::try_from(tt).ok()).is_some_and(|tt| delegable(tt) && on(tt)),
    }
}

/// Whether a `Delegate` may stand on the type at all (`preflight1`).
pub(crate) fn may_stand_on(tt: u16) -> bool {
    grantable(u32::from(tt) + 1) || GRANULAR.iter().any(|g| g.1 == tt)
}

/// `DelegateSet::preflight`, after the second signature's key.
pub(crate) fn preflight(top: &[Field<'_>]) -> Result<(), &'static str> {
    let list = permissions(top);
    if list.len() > MAX_PERMISSIONS {
        return Err("temARRAY_TOO_LARGE");
    }
    let twice = list.iter().enumerate().any(|(i, p)| list[..i].contains(p));
    if who(top, ACCOUNT) == who(top, AUTHORIZE) || twice || !list.iter().all(|p| grantable(*p)) {
        return Err("temMALFORMED");
    }
    Ok(())
}

/// `Transactor::checkPermission` and the type's `checkGranularSemantics`.
pub(super) fn check(v: &View<'_>, top: &[Field<'_>], tt: u16, account: &[u8; 20], delegate: &[u8; 20]) -> Step {
    let no = || Err(Stop::Hold("terNO_DELEGATE_PERMISSION"));
    let Some(entry) = read(v.state, &delegate_key(account, delegate), LT_DELEGATE) else { return no() };
    let list = fields(&entry).map(|f| permissions(&f)).unwrap_or_default();
    if list.contains(&(u32::from(tt) + 1)) {
        return Ok(());
    }
    let held: Vec<_> = GRANULAR.iter().filter(|g| g.1 == tt && list.contains(&g.0)).collect();
    let allowed = held.iter().fold(TF_UNIVERSAL, |f, g| f | g.2);
    let fits = |x: &Field<'_>| COMMON.contains(&(x.t, x.f)) || held.iter().any(|g| g.3.contains(&(x.t, x.f)));
    if held.is_empty() || flags(top) & !allowed != 0 || !top.iter().all(fits) {
        return no();
    }
    let may = |p: u32| held.iter().any(|g| g.0 == p);
    let ok = match tt {
        TT_TRUST_SET => limit_unchanged(v, top, account),
        TT_PAYMENT => issues_or_redeems(v, top, account, may(PAYMENT_MINT), may(PAYMENT_BURN))?,
        _ => true,
    };
    if ok { Ok(()) } else { no() }
}

fn amount_of(f: &[Field<'_>], n: F) -> Option<Amount> {
    get(f, n.0, n.1).and_then(|x| amount(x.value))
}

/// The trust line of two accounts.
fn line(v: &View<'_>, a: &[u8; 20], b: &[u8; 20], currency: &[u8; 20]) -> Option<Vec<u8>> {
    read(v.state, &keylet::ripple_state_key(a, b, currency).0, LT_RIPPLE_STATE)
}

/// `TrustSet::checkGranularSemantics`: a line there is, and its limit as it was.
fn limit_unchanged(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20]) -> bool {
    let Some(new) = amount_of(top, LIMIT_AMOUNT) else { return false };
    let HeldAsset::Iou { currency, issuer: peer } = new.asset else { return false };
    let Some(entry) = line(v, account, &peer, &currency) else { return false };
    let side = if *account > peer { HIGH_LIMIT } else { LOW_LIMIT };
    let now = fields(&entry).and_then(|f| amount_of(&f, side));
    now.is_some_and(|now| (now.negative, now.mantissa, now.exponent) == (new.negative, new.mantissa, new.exponent))
}

/// `Payment::checkGranularSemantics`: a direct payment of money the account issues (`mint`), or that it gives back to its
/// issuer (`burn`), at most what it holds.
fn issues_or_redeems(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20], mint: bool, burn: bool) -> Result<bool, Stop> {
    let (Some(sum), Some(to)) = (amount_of(top, AMOUNT), who(top, DESTINATION)) else { return Ok(false) };
    if has(top, SEND_MAX) && amount_of(top, SEND_MAX).map(|a| a.asset) != Some(sum.asset) {
        return Ok(false);
    }
    let by = issuer(&sum.asset);
    let HeldAsset::Iou { currency, .. } = sum.asset else {
        // An MPT names its issuer; XRP has none.
        return Ok(by.is_some() && ((mint && by == Some(*account)) || (burn && by == Some(to))));
    };
    if by != Some(*account) && by != Some(to) {
        return Ok(false);
    }
    // Either end may be written as an IOU's issuer: the line's balance says which way it goes.
    let Some(entry) = line(v, account, &to, &currency) else { return Ok(false) };
    let f = fields(&entry).unwrap_or_default();
    let low = *account < to;
    let (Some(balance), Some(trust)) = (amount_of(&f, BALANCE), amount_of(&f, if low { HIGH_LIMIT } else { LOW_LIMIT })) else {
        return Err(Stop::Unknown("a trust line without its Balance or a limit".into()));
    };
    let own = if low { balance } else { balance.negated() };
    let holds = !own.is_zero() && !own.negative;
    let may_issue = mint && !trust.is_zero() && !trust.negative;
    if may_issue && !holds {
        return Ok(true);
    }
    if !burn || !holds {
        return Ok(false);
    }
    // Beyond what it holds the rest would be the account's own money, issued (fixCleanup3_4_0).
    if may_issue || !more(&sum, &own) || amendment_enabled("fixCleanup3_4_0") == Some(false) {
        return Ok(true);
    }
    match amendment_enabled("fixCleanup3_4_0") {
        Some(_) => Ok(false),
        None => Err(Stop::Unknown("a delegate gives back more than the account holds, and fixCleanup3_4_0 is unknown".into())),
    }
}
