//! What an account's firewall lets out, on AlphaNet's build `c755b98` (its profile): `Transactor::checkFirewall`, which runs
//! right after `checkSign`, in its order:
//! - the account that pays the fee (the sender, its `Delegate`, or the sponsor of the fee) pays at most its firewall's
//!   MaxFee;
//! - a type is let through, let through only to a destination the account preauthorized, or blocked
//!   ([`firewall_action`]);
//! - an AccountSet may not disable the master key or make lines ripple by default; a SetRegularKey, a SignerListSet and a
//!   DelegateSet that grants something new need the counterparty's signature (`second.rs`); a trust line with a limit may
//!   not ripple on the account's side; a channel's payment and its funds ask about the channel's destination; a Payment
//!   may not go to the account itself, carry paths, or send another asset than it delivers;
//! - with FirewallLimits, what the transaction's own fields let out must fit the account's limit on the asset
//!   (`tefFIREWALL_LIMIT`), and an asset without a limit is refused when UnlistedAssets is 1.
//!
//! What leaves is measured once the transaction is applied, too (`chargeFirewallLimits`): `tecFIREWALL_LIMIT`, which takes
//! the fee, so it is no refusal here. Neither is any other `tec` of the Firewall's own types.
//!
//! The Firewall's own types' `preflight` is here too ([`preflight`]), and whether a FirewallLimitSet loosens a limit
//! ([`loosens`]). `docs/post-quantum/firewall-and-delegates-2026-12-23.md`.
//!
//! **Published, not on AlphaNet yet** ([`set_firewall_next`], off unless turned on; two branches of XRPLF of 5 December):
//! - `xrplf/firewall` (172270878b): the counterparty's signature lifts the fee cap on the types [`lifts_the_cap`] names, and
//!   nobody signs both sides ([`signs_both_sides`]);
//! - `xrplf/firewall-destination-limits` (c2f773ea82): what is sent to a destination (a Payment, an escrow, a channel or its
//!   funds, a check) is bound by that destination's own limits, on its WithdrawPreauth entry; and to one the account did not
//!   preauthorize, by what is left of the account's limit.

use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::HeldAsset;
use xrpl_ledger::tx::number::Rounding;
use xrpl_ledger::tx::st_number::Amount;

use super::super::alphanet_types::{
    applies, firewall_action, FirewallAction, COUNTERPARTY_SIGNATURE, FIREWALL_ID, TT_DELEGATE_SET, TT_FIREWALL_DELETE,
    TT_FIREWALL_LIMIT_SET, TT_FIREWALL_SET, TT_SET_REGULAR_KEY, TT_SIGNER_LIST_SET, TT_WITHDRAW_PREAUTH,
};
use super::super::amount::{amount, asset, illegal, issuer, more, number_rules};
use super::super::stobject::xrp_drops;
use super::second::{counterparty, delegate_key, firewall_key, has, id, key, signs, who, F};
use super::*;

static NEXT: AtomicBool = AtomicBool::new(false);

/// Judge firewalls by what XRPLF has published and AlphaNet's build `c755b98` does not have yet (off by default).
pub fn set_firewall_next(on: bool) {
    NEXT.store(on, Ordering::Relaxed);
}

pub(crate) fn next() -> bool {
    NEXT.load(Ordering::Relaxed)
}

const TT_PAYMENT: u16 = 0;
const TT_ESCROW_CREATE: u16 = 1;
const TT_ACCOUNT_SET: u16 = 3;
const TT_PAYCHAN_CREATE: u16 = 13;
const TT_PAYCHAN_FUND: u16 = 14;
const TT_PAYCHAN_CLAIM: u16 = 15;
const TT_CHECK_CREATE: u16 = 16;
pub(crate) const TT_TRUST_SET: u16 = 20;
const TT_NFTOKEN_CREATE_OFFER: u16 = 27;

const LT_RIPPLE_STATE: u16 = 0x0072;
const LT_PAYCHAN: u16 = 0x0078;
const LT_MPTOKEN: u16 = 0x007F;
const LT_FIREWALL: u16 = 0x0204;
pub(super) const LT_WITHDRAW_PREAUTH: u16 = 0x0205;

const ASF_DISABLE_MASTER: u32 = 4;
const ASF_DEFAULT_RIPPLE: u32 = 8;
const TF_SET_NO_RIPPLE: u32 = 0x0002_0000;
const TF_CLEAR_NO_RIPPLE: u32 = 0x0004_0000;
const TF_SELL_NFTOKEN: u32 = 1;
const LSF_LOW_NO_RIPPLE: u32 = 0x0010_0000;
const LSF_HIGH_NO_RIPPLE: u32 = 0x0020_0000;
pub(crate) const TF_LIMIT_DELETE: u32 = 1;
/// `kFirewallLimitMinPeriod`, `kFirewallLimitMaxPeriod`: a minute, 365 days.
const PERIODS: std::ops::RangeInclusive<u32> = 60..=31_536_000;

const ACCOUNT: F = (8, 1);
const DESTINATION: F = (8, 3);
const AUTHORIZE: F = (8, 5);
const UNAUTHORIZE: F = (8, 6);
const DELEGATE: F = (8, 12);
const COUNTERPARTY: F = (8, 26);
const SPONSOR: F = (8, 27);
const BACKUP: F = (8, 253);
const DESTINATION_TAG: F = (2, 14);
const SET_FLAG: F = (2, 33);
const PERMISSION_VALUE: F = (2, 52);
const START_DATE: F = (2, 54);
const SPONSOR_FLAGS: F = (2, 74);
const PERIOD: F = (2, 201);
const CHANNEL: F = (5, 22);
const AMOUNT: F = (6, 1);
const BALANCE: F = (6, 2);
const LIMIT_AMOUNT: F = (6, 3);
const FEE: F = (6, 8);
const SEND_MAX: F = (6, 9);
const MAX_FEE: F = (6, 33);
const SPENT: F = (6, 242);
const PERMISSIONS: F = (15, 29);
/// `DestinationLimits` on a WithdrawPreauth entry (next; not in AlphaNet's definitions), and how many it may hold
/// (`kFirewallDestinationLimitsMax`).
const DESTINATION_LIMITS: F = (15, 242);
const MAX_DESTINATION_LIMITS: usize = 8;
const UNLISTED_ASSETS: F = (16, 248);
const PATHS: F = (18, 1);
const ASSET: F = (24, 3);
/// `FirewallLimit` (an account root's, an MPToken's), `LowFirewallLimit`, `HighFirewallLimit` (a trust line's).
const LIMIT: F = (14, 247);
const LOW_LIMIT: F = (14, 246);
const HIGH_LIMIT: F = (14, 245);
const SPF_SPONSOR_FEE: u32 = 1;

fn u32_of(f: &[Field<'_>], n: F) -> Option<u32> {
    get(f, n.0, n.1).and_then(|x| be_u32(x.value))
}

fn amount_of(f: &[Field<'_>], n: F) -> Option<Amount> {
    get(f, n.0, n.1).and_then(|x| amount(x.value))
}

fn blocked() -> Stop {
    refuse("tefFIREWALL_BLOCK")
}

/// `keylet::withdrawPreauth`.
pub(crate) fn preauth_key(account: &[u8; 20], to: &[u8; 20], tag: u32) -> [u8; 32] {
    key(b'W', &[account, to, &tag.to_be_bytes()])
}

/// Whether the account preauthorized the destination with this tag.
pub(super) fn preauthorized(v: &View<'_>, account: &[u8; 20], to: &[u8; 20], tag: u32) -> bool {
    read(v.state, &preauth_key(account, to, tag), LT_WITHDRAW_PREAUTH).is_some()
}

/// Whether the firewall refuses an asset with no limit.
fn refuses_unlisted(wall: &[Field<'_>]) -> bool {
    get(wall, UNLISTED_ASSETS.0, UNLISTED_ASSETS.1).map(|x| x.value) == Some(&[1][..])
}

/// `Transactor::checkFirewall`.
pub(super) fn check(v: &View<'_>, top: &[Field<'_>], tt: u16, account: &[u8; 20]) -> Step {
    if !applies() || amendment_enabled("Firewall") == Some(false) {
        return Ok(());
    }
    // The cap of whoever pays the fee (`STTx::getFeePayerID`).
    let sponsor = who(top, SPONSOR).filter(|_| u32_of(top, SPONSOR_FLAGS).unwrap_or(0) & SPF_SPONSOR_FEE != 0);
    let payer = sponsor.or_else(|| who(top, DELEGATE)).unwrap_or(*account);
    let drops = |f: &[Field<'_>], n: F| get(f, n.0, n.1).and_then(|x| xrp_drops(x.value));
    let payers = read(v.state, &firewall_key(&payer), LT_FIREWALL);
    let cap = payers.as_deref().and_then(fields).and_then(|w| drops(&w, MAX_FEE));
    if cap.is_some_and(|cap| drops(top, FEE).unwrap_or(0) > cap) {
        if !(next() && payer == *account && lifts_the_cap(tt) && has(top, COUNTERPARTY_SIGNATURE)) {
            return Err(blocked());
        }
        // Judged here: the type's `preclaim` may answer with a `tec`, which takes the fee, before it does.
        signs(v, top, &counterparty(payers.as_deref().unwrap_or_default())?)?;
    }

    let Some(entry) = read(v.state, &firewall_key(account), LT_FIREWALL) else { return Ok(()) };
    let wall = fields(&entry).unwrap_or_default();
    let action = firewall_action(tt);
    if action == FirewallAction::Block {
        return Err(blocked());
    }
    match tt {
        TT_ACCOUNT_SET if matches!(u32_of(top, SET_FLAG), Some(ASF_DISABLE_MASTER | ASF_DEFAULT_RIPPLE)) => return Err(blocked()),
        TT_SET_REGULAR_KEY | TT_SIGNER_LIST_SET => return key_change(v, top, true, &entry),
        TT_DELEGATE_SET => match amendment_enabled("FirewallLimits") {
            Some(false) => {}
            None => {
                return Err(Stop::Unknown("a DelegateSet behind a firewall, and whether FirewallLimits is on is unknown".into()))
            }
            Some(true) => {
                let grants = grants(v, top, account);
                if grants || has(top, COUNTERPARTY_SIGNATURE) {
                    return key_change(v, top, grants, &entry);
                }
            }
        },
        TT_TRUST_SET if ripples(v, top, account) => return Err(blocked()),
        TT_PAYCHAN_CLAIM if has(top, BALANCE) => {
            // The source raising a channel's balance pays its destination.
            if let Some((from, to, tag)) = channel(v, top) {
                if from == *account && !preauthorized(v, account, &to, tag) {
                    return Err(blocked());
                }
            }
        }
        _ => {}
    }
    if action == FirewallAction::Allow {
        return within_limits(v, top, tt, account, &wall);
    }
    let route = if tt == TT_PAYCHAN_FUND {
        channel(v, top).map(|(_, to, tag)| (to, tag))
    } else {
        if tt == TT_PAYMENT {
            let sent = amount_of(top, SEND_MAX).map(|a| a.asset);
            let crosses = sent.is_some() && sent != amount_of(top, AMOUNT).map(|a| a.asset);
            if who(top, DESTINATION) == Some(*account) || has(top, PATHS) || crosses {
                return Err(blocked());
            }
        }
        who(top, DESTINATION).map(|to| (to, u32_of(top, DESTINATION_TAG).unwrap_or(0)))
    };
    let Some((to, tag)) = route else { return Err(blocked()) };
    let allowed = read(v.state, &preauth_key(account, &to, tag), LT_WITHDRAW_PREAUTH);
    if next() && routed(tt) {
        return match allowed {
            Some(entry) => within_destination_limits(top, tt, &wall, &fields(&entry).unwrap_or_default()),
            None => within_allowance(v, top, tt, account, &wall),
        };
    }
    if allowed.is_some() { within_limits(v, top, tt, account, &wall) } else { Err(blocked()) }
}

/// `isFirewallRoutedType`: the types that send value to a destination.
fn routed(tt: u16) -> bool {
    matches!(tt, TT_PAYMENT | TT_ESCROW_CREATE | TT_PAYCHAN_CREATE | TT_PAYCHAN_FUND | TT_CHECK_CREATE)
}

/// `firewallCounterpartyType` (`xrplf/firewall`).
fn lifts_the_cap(tt: u16) -> bool {
    matches!(tt, TT_FIREWALL_SET | TT_FIREWALL_DELETE | TT_WITHDRAW_PREAUTH | TT_SET_REGULAR_KEY | TT_SIGNER_LIST_SET)
}

/// `preflightCheckCounterpartySigners` (`xrplf/firewall`): whether an account or a key signs both the transaction and the
/// counterparty's signature. A signer counts as the account it signs for and as its key's account; the transaction's
/// account signs it.
fn signs_both_sides(top: &[Field<'_>]) -> bool {
    let side = |o: &[Field<'_>]| {
        let (mut accounts, mut keys) = (Vec::new(), Vec::new());
        let mut add = |f: &[Field<'_>], named: Option<[u8; 20]>| {
            accounts.extend(named);
            if let Some(k) = get(f, 7, 3).map(|k| k.value).filter(|k| !k.is_empty()) {
                keys.push(k.to_vec());
                accounts.extend(signer_of(k));
            }
        };
        add(o, None);
        for s in get(o, 15, 3).and_then(inner).unwrap_or_default() {
            let f = inner(&s).unwrap_or_default();
            add(&f, who(&f, ACCOUNT));
        }
        (accounts, keys)
    };
    let second = get(top, COUNTERPARTY_SIGNATURE.0, COUNTERPARTY_SIGNATURE.1).and_then(inner).unwrap_or_default();
    let ((mut ours, our_keys), (theirs, their_keys)) = (side(top), side(&second));
    ours.extend(who(top, ACCOUNT));
    ours.iter().any(|a| theirs.contains(a)) || our_keys.iter().any(|k| their_keys.contains(k))
}

/// `checkDestinationLimits`: a preauthorized destination is bound by its own limits, if it has any.
fn within_destination_limits(top: &[Field<'_>], tt: u16, wall: &[Field<'_>], entry: &[Field<'_>]) -> Step {
    let Some(limits) = get(entry, DESTINATION_LIMITS.0, DESTINATION_LIMITS.1).and_then(inner) else { return Ok(()) };
    if amendment_enabled("FirewallLimits") == Some(false) {
        return Ok(());
    }
    let Some(bound) = bound(top, tt, wall) else { return Ok(()) };
    match limit_among(&limits, &bound.asset) {
        Some(limit) if fits(&limit, &bound)? => Ok(()),
        _ => Err(refuse("tefFIREWALL_LIMIT")),
    }
}

/// `withinFirewallAllowance`: a destination the account did not preauthorize gets at most what is left of its limit.
fn within_allowance(v: &View<'_>, top: &[Field<'_>], tt: u16, account: &[u8; 20], wall: &[Field<'_>]) -> Step {
    if amendment_enabled("FirewallLimits") == Some(false) {
        return Err(blocked());
    }
    let Some(bound) = bound(top, tt, wall) else { return Err(blocked()) };
    let at = place(account, &bound.asset);
    let holding = at.as_ref().and_then(|p| read(v.state, &p.key, p.ty));
    let held = holding.as_deref().and_then(fields).unwrap_or_default();
    match at.and_then(|p| get(&held, p.field.0, p.field.1)).and_then(inner) {
        Some(limit) if fits(&limit, &bound)? => Ok(()),
        _ => Err(blocked()),
    }
}

/// `firewallDestinationLimit`: the limit on an asset among a destination's.
fn limit_among<'a>(limits: &[Field<'a>], of: &HeldAsset) -> Option<Vec<Field<'a>>> {
    limits.iter().filter_map(inner).find(|l| amount_of(l, LIMIT_AMOUNT).is_some_and(|a| a.asset == *of))
}

/// The counterparty's signature on a change of who may sign: `needed`, or judged when it is there.
fn key_change(v: &View<'_>, top: &[Field<'_>], needed: bool, wall: &[u8]) -> Step {
    if needed && !has(top, COUNTERPARTY_SIGNATURE) {
        return Err(blocked());
    }
    signs(v, top, &counterparty(wall)?)
}

/// The permissions a DelegateSet, or a Delegate entry, lists.
pub(super) fn permissions(f: &[Field<'_>]) -> Vec<u32> {
    let list = get(f, PERMISSIONS.0, PERMISSIONS.1).and_then(inner).unwrap_or_default();
    list.iter().filter_map(|p| u32_of(&inner(p)?, PERMISSION_VALUE)).collect()
}

/// `firewallDelegateGrants`: whether a DelegateSet names a permission the delegate does not have.
fn grants(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20]) -> bool {
    let entry = who(top, AUTHORIZE).and_then(|d| read(v.state, &delegate_key(account, &d), super::delegate::LT_DELEGATE));
    let held = entry.as_deref().and_then(fields).map(|f| permissions(&f)).unwrap_or_default();
    permissions(top).iter().any(|p| !held.contains(p))
}

/// Whether a TrustSet leaves a line with a limit that ripples on the account's side.
fn ripples(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20]) -> bool {
    let Some(limit) = amount_of(top, LIMIT_AMOUNT) else { return false };
    let HeldAsset::Iou { currency, issuer: peer } = limit.asset else { return false };
    if limit.is_zero() || flags(top) & TF_SET_NO_RIPPLE != 0 {
        return false;
    }
    if flags(top) & TF_CLEAR_NO_RIPPLE != 0 {
        return true;
    }
    let line = read(v.state, &keylet::ripple_state_key(account, &peer, &currency).0, LT_RIPPLE_STATE);
    let own = if *account > peer { LSF_HIGH_NO_RIPPLE } else { LSF_LOW_NO_RIPPLE };
    line.as_deref().and_then(fields).map_or(true, |l| flags(&l) & own == 0)
}

/// The channel a transaction names: its source, its destination and that one's tag.
fn channel(v: &View<'_>, top: &[Field<'_>]) -> Option<([u8; 20], [u8; 20], u32)> {
    let entry = read(v.state, &id(top, CHANNEL)?, LT_PAYCHAN)?;
    let c = fields(&entry)?;
    Some((who(&c, ACCOUNT)?, who(&c, DESTINATION)?, u32_of(&c, DESTINATION_TAG).unwrap_or(0)))
}

/// `firewallFieldBound`: the most the transaction's own fields let leave the account (None: nothing). What goes to the
/// backup is not counted (next: it is an allowed destination without limits).
fn bound(top: &[Field<'_>], tt: u16, wall: &[Field<'_>]) -> Option<Amount> {
    let most = match tt {
        TT_PAYMENT if !next() && who(top, DESTINATION) == who(wall, BACKUP) => None,
        TT_PAYMENT => amount_of(top, SEND_MAX).or_else(|| amount_of(top, AMOUNT)),
        TT_ESCROW_CREATE | TT_PAYCHAN_CREATE | TT_PAYCHAN_FUND => amount_of(top, AMOUNT),
        TT_CHECK_CREATE => amount_of(top, SEND_MAX),
        TT_NFTOKEN_CREATE_OFFER if flags(top) & TF_SELL_NFTOKEN == 0 => amount_of(top, AMOUNT),
        _ => None,
    };
    most.filter(|a| !a.is_zero() && !a.negative)
}

/// Where the account's limit on an asset is (`firewallLimitField`): its root, its side of the trust line, its MPToken; None
/// for what it issues itself.
pub(crate) struct Place {
    pub(crate) key: [u8; 32],
    pub(super) ty: u16,
    pub(super) field: F,
}

pub(crate) fn place(account: &[u8; 20], asset: &HeldAsset) -> Option<Place> {
    if issuer(asset) == Some(*account) {
        return None;
    }
    Some(match asset {
        HeldAsset::Xrp => Place { key: keylet::account_root_key(account).0, ty: LT_ACCOUNT_ROOT, field: LIMIT },
        HeldAsset::Iou { currency, issuer } => Place {
            key: keylet::ripple_state_key(account, issuer, currency).0,
            ty: LT_RIPPLE_STATE,
            field: if account < issuer { LOW_LIMIT } else { HIGH_LIMIT },
        },
        HeldAsset::Mpt(token) => {
            Place { key: keylet::mptoken_key(&keylet::mpt_issuance_key(token), account).0, ty: LT_MPTOKEN, field: LIMIT }
        }
    })
}

/// `checkFirewallLimits`.
fn within_limits(v: &View<'_>, top: &[Field<'_>], tt: u16, account: &[u8; 20], wall: &[Field<'_>]) -> Step {
    if amendment_enabled("FirewallLimits") == Some(false) {
        return Ok(());
    }
    let Some(bound) = bound(top, tt, wall) else { return Ok(()) };
    let at = place(account, &bound.asset);
    let holding = at.as_ref().and_then(|p| read(v.state, &p.key, p.ty));
    let held = holding.as_deref().and_then(fields).unwrap_or_default();
    let Some(limit) = at.and_then(|p| get(&held, p.field.0, p.field.1)).and_then(inner) else {
        return if refuses_unlisted(wall) { Err(refuse("tefFIREWALL_LIMIT")) } else { Ok(()) };
    };
    if fits(&limit, &bound)? { Ok(()) } else { Err(refuse("tefFIREWALL_LIMIT")) }
}

/// Whether `bound` more fits a limit beside what its period has spent.
fn fits(limit: &[Field<'_>], bound: &Amount) -> Result<bool, Stop> {
    let unread = || Stop::Unknown("a firewall limit without its LimitAmount or Spent".into());
    let most = amount_of(limit, LIMIT_AMOUNT).ok_or_else(unread)?;
    let spent = amount_of(limit, SPENT).ok_or_else(unread)?;
    let _rules = number_rules();
    let with = |spent: Amount| {
        let sum = spent.number().add(bound.number(), Rounding::ToNearest);
        sum.is_ok_and(|sum| sum <= most.number())
    };
    if with(spent) {
        return Ok(true);
    }
    // More than is left of this period: only the next one can make room (`firewallLimitPeriod`).
    if !with(Amount::zero(spent.asset)) {
        return Ok(false);
    }
    let Some(now) = super::super::confidential::parent_close_time() else {
        return Err(Stop::Unknown("more than is left of a firewall limit's period, and the parent close time is unknown".into()));
    };
    let (start, period) = (u32_of(limit, START_DATE).unwrap_or(0), u32_of(limit, PERIOD).unwrap_or(0));
    Ok(period != 0 && u64::from(now) >= u64::from(start) + u64::from(period))
}

/// `isLoosening`: whether a FirewallLimitSet lets more out than before, given the account's `limit` on the asset.
pub(super) fn loosens(top: &[Field<'_>], wall: &[u8], limit: Option<&[u8]>) -> bool {
    let refuses = fields(wall).is_some_and(|w| refuses_unlisted(&w));
    let Some(limit) = limit.and_then(fields) else {
        // Next: a new limit above nothing is an allowance for any destination too.
        let allowance = next() && amount_of(top, LIMIT_AMOUNT).is_some_and(|a| !a.is_zero() && !a.negative);
        return refuses || allowance;
    };
    if flags(top) & TF_LIMIT_DELETE != 0 {
        return !refuses;
    }
    eases(top, &limit)
}

/// Whether a FirewallLimitSet raises a limit's amount or shortens its period.
fn eases(top: &[Field<'_>], limit: &[Field<'_>]) -> bool {
    let raised = match (amount_of(top, LIMIT_AMOUNT), amount_of(limit, LIMIT_AMOUNT)) {
        (Some(new), Some(old)) => more(&new, &old),
        _ => false,
    };
    raised || u32_of(top, PERIOD) < u32_of(limit, PERIOD)
}

/// `FirewallLimitSet::preclaimDestination` (next): a limit for one destination, up to the second signature. None: a `tec`
/// comes first; else whether it lets more out (`isDestinationLoosening`): an entry without limits lets everything out, one
/// with them refuses what they do not name, so another asset and the last limit deleted both loosen.
pub(super) fn destination_loosens(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20], wall: &[u8]) -> Option<bool> {
    let to = who(top, DESTINATION)?;
    let tag = u32_of(top, DESTINATION_TAG).unwrap_or(0);
    let entry = read(v.state, &preauth_key(account, &to, tag), LT_WITHDRAW_PREAUTH)?;
    let wall = fields(wall)?;
    if who(&wall, BACKUP) == Some(to) && u32_of(&wall, DESTINATION_TAG).unwrap_or(0) == tag {
        return None;
    }
    let of = asset(get(top, ASSET.0, ASSET.1)?.value)?;
    let entry = fields(&entry)?;
    let limits = get(&entry, DESTINATION_LIMITS.0, DESTINATION_LIMITS.1).and_then(inner).unwrap_or_default();
    let deletes = flags(top) & TF_LIMIT_DELETE != 0;
    match limit_among(&limits, &of) {
        None if deletes || limits.len() >= MAX_DESTINATION_LIMITS => None,
        None => Some(!limits.is_empty()),
        Some(_) if deletes => Some(limits.len() == 1),
        Some(limit) => Some(eases(top, &limit)),
    }
}

/// The Firewall's own types' `preflight`, up to the second signature's key.
pub(crate) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), &'static str> {
    match tt {
        TT_FIREWALL_SET => firewall_set(top)?,
        TT_WITHDRAW_PREAUTH => withdraw_preauth(top)?,
        TT_FIREWALL_LIMIT_SET => limit_set(top)?,
        _ => {}
    }
    let twice = next() && lifts_the_cap(tt) && has(top, COUNTERPARTY_SIGNATURE) && signs_both_sides(top);
    if twice { Err("temMALFORMED") } else { Ok(()) }
}

fn firewall_set(top: &[Field<'_>]) -> Result<(), &'static str> {
    let account = who(top, ACCOUNT);
    let itself = |f: F| has(top, f) && who(top, f) == account;
    let signed = has(top, COUNTERPARTY_SIGNATURE);
    if has(top, FIREWALL_ID) {
        if has(top, BACKUP) || itself(COUNTERPARTY) {
            return Err("temMALFORMED");
        }
        if !signed && amendment_enabled("FirewallLimits") == Some(false) {
            return Err("temBAD_SIGNER");
        }
    } else if !has(top, COUNTERPARTY) || itself(COUNTERPARTY) || !has(top, BACKUP) || itself(BACKUP) || signed {
        return Err("temMALFORMED");
    }
    if get(top, UNLISTED_ASSETS.0, UNLISTED_ASSETS.1).is_some_and(|x| x.value > &[1][..]) {
        return Err("temMALFORMED");
    }
    match amount_of(top, MAX_FEE) {
        Some(cap) if cap.asset != HeldAsset::Xrp || illegal(&cap) => Err("temBAD_AMOUNT"),
        _ => Ok(()),
    }
}

fn withdraw_preauth(top: &[Field<'_>]) -> Result<(), &'static str> {
    let to = match (who(top, AUTHORIZE), who(top, UNAUTHORIZE)) {
        (Some(to), None) | (None, Some(to)) => to,
        _ => return Err("temMALFORMED"),
    };
    if to == [0; 20] {
        return Err("temINVALID_ACCOUNT_ID");
    }
    if has(top, AUTHORIZE) && who(top, ACCOUNT) == Some(to) {
        return Err("temCANNOT_PREAUTH_SELF");
    }
    if !next() {
        return Ok(());
    }
    // Next: allowed with a limit from the start.
    let (most, period) = match (amount_of(top, LIMIT_AMOUNT), u32_of(top, PERIOD)) {
        (None, None) => return Ok(()),
        (Some(most), Some(period)) if has(top, AUTHORIZE) => (most, period),
        _ => return Err("temMALFORMED"),
    };
    if illegal(&most) {
        return Err("temBAD_AMOUNT");
    }
    if own_token(&most.asset, top) {
        return Err("temBAD_ISSUER");
    }
    if PERIODS.contains(&period) { Ok(()) } else { Err("temMALFORMED") }
}

/// Whether the asset is an MPT the account issues: it holds no MPToken, so nothing it sends of it can be counted.
fn own_token(of: &HeldAsset, top: &[Field<'_>]) -> bool {
    matches!(of, HeldAsset::Mpt(_)) && issuer(of) == who(top, ACCOUNT)
}

fn limit_set(top: &[Field<'_>]) -> Result<(), &'static str> {
    let Some(of) = get(top, ASSET.0, ASSET.1).and_then(|x| asset(x.value)) else { return Ok(()) };
    // Next: a destination's limit is on its WithdrawPreauth entry, so it may be in an IOU the account issues.
    let for_one = next() && has(top, DESTINATION);
    if next() && has(top, DESTINATION_TAG) && !for_one {
        return Err("temMALFORMED");
    }
    if issuer(&of).is_some_and(|i| Some(i) == who(top, ACCOUNT)) && (!for_one || own_token(&of, top)) {
        return Err("temBAD_ISSUER");
    }
    let (most, period) = (amount_of(top, LIMIT_AMOUNT), u32_of(top, PERIOD));
    if flags(top) & TF_LIMIT_DELETE != 0 {
        return if most.is_some() || period.is_some() { Err("temMALFORMED") } else { Ok(()) };
    }
    let (Some(most), Some(period)) = (most, period) else { return Err("temMALFORMED") };
    if most.asset != of || illegal(&most) {
        return Err("temBAD_AMOUNT");
    }
    if PERIODS.contains(&period) { Ok(()) } else { Err("temMALFORMED") }
}

/// The account's limit on `Asset` (`Some(None)`: none), as `FirewallLimitSet::preclaim` finds it; None when the account
/// holds none of it, or its line is an AMM's, a vault's or a loan broker's (`tecNO_LINE`, `tecOBJECT_NOT_FOUND`,
/// `tecNO_PERMISSION`).
pub(super) fn limit_on(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20]) -> Option<Option<Vec<u8>>> {
    const LSF_LOW_RESERVE: u32 = 0x0001_0000;
    const LSF_HIGH_RESERVE: u32 = 0x0002_0000;
    let of = asset(get(top, ASSET.0, ASSET.1)?.value)?;
    let at = place(account, &of)?;
    let entry = read(v.state, &at.key, at.ty)?;
    let held = fields(&entry)?;
    if let HeldAsset::Iou { issuer, .. } = &of {
        let reserve = if at.field == LOW_LIMIT { LSF_LOW_RESERVE } else { LSF_HIGH_RESERVE };
        let pseudo = |r: &[Field<'_>]| PSEUDO.iter().any(|f| has(r, *f));
        if flags(&held) & reserve == 0 || root(v.state, issuer).as_deref().and_then(fields).is_some_and(|r| pseudo(&r)) {
            return None;
        }
    }
    Some(get(&held, at.field.0, at.field.1).map(|l| l.value.to_vec()))
}
