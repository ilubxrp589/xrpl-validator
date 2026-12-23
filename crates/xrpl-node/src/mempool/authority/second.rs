//! Who must sign a transaction second, on AlphaNet's build `c755b98` (its profile): the `CounterpartySignature` of the
//! types other than LoanSet. The signature is judged as a sender's is (`check_one`), for the account named here:
//! - `LoanTransfer::checkSign`, right after the sender's: the `Counterparty`, or when none is named the owner of the loan
//!   broker the sender does not own;
//! - `Transactor::checkFirewall`, right after `checkSign`: an account behind a firewall changes its RegularKey or
//!   SignerList, or grants a delegate a permission it does not have (FirewallLimits), only with the signature of the
//!   counterparty its Firewall entry names (else `tefFIREWALL_BLOCK`);
//! - the Firewall's own types, in their `preclaim`, after the fee: the same counterparty, never one the transaction
//!   names. What `preclaim` answers before it with a `tec` takes the fee, so it is no refusal here.
//!
//! Not ported, and said so ([`super::authority_note`]): whether a FirewallLimitSet nobody else signed loosens a limit
//! (`temBAD_SIGNER`). Not ported, and not said: the rest of `checkFirewall` (the types a firewall blocks, its MaxFee, its
//! preauthorized destinations and limits), which is not about who signs.
//! `docs/post-quantum/second-signer-2026-12-23.md`.

use xrpl_ledger::ledger::keylet;

use super::super::alphanet_types::{
    applies, COUNTERPARTY_SIGNATURE, FIREWALL_ID, TT_DELEGATE_SET, TT_FIREWALL_DELETE, TT_FIREWALL_LIMIT_SET,
    TT_FIREWALL_SET, TT_LOAN_TRANSFER, TT_SET_REGULAR_KEY, TT_SIGNER_LIST_SET, TT_WITHDRAW_PREAUTH,
};
use super::super::stobject::mpt_of_issue;
use super::*;

const LT_RIPPLE_STATE: u16 = 0x0072;
const LT_MPTOKEN: u16 = 0x007F;
const LT_DELEGATE: u16 = 0x0083;
const LT_LOAN: u16 = 0x0089;
const LT_FIREWALL: u16 = 0x0204;
const LT_WITHDRAW_PREAUTH: u16 = 0x0205;
const LSF_LOW_RESERVE: u32 = 0x0001_0000;
const LSF_HIGH_RESERVE: u32 = 0x0002_0000;
const TF_LIMIT_DELETE: u32 = 1;

type F = (u8, u8);
const ACCOUNT: F = (8, 1);
const OWNER: F = (8, 2);
const AUTHORIZE: F = (8, 5);
const UNAUTHORIZE: F = (8, 6);
const COUNTERPARTY: F = (8, 26);
const DESTINATION_TAG: F = (2, 14);
const PERMISSION_VALUE: F = (2, 52);
const LOAN_BROKER_ID: F = (5, 37);
const LOAN_ID: F = (5, 38);
const MAX_FEE: F = (6, 33);
const PERMISSIONS: F = (15, 29);
const UNLISTED_ASSETS: F = (16, 248);
const ASSET: F = (24, 3);
/// `FirewallLimit` (an account root's, an MPToken's), `LowFirewallLimit`, `HighFirewallLimit` (a trust line's).
const LIMIT: F = (14, 247);
const LOW_LIMIT: F = (14, 246);
const HIGH_LIMIT: F = (14, 245);

fn has(f: &[Field<'_>], n: F) -> bool {
    get(f, n.0, n.1).is_some()
}

fn id(f: &[Field<'_>], n: F) -> Option<[u8; 32]> {
    get(f, n.0, n.1).and_then(|x| <[u8; 32]>::try_from(x.value).ok())
}

fn who(f: &[Field<'_>], n: F) -> Option<[u8; 20]> {
    acct(f, n.0, n.1)
}

fn key(space: u8, parts: &[&[u8]]) -> [u8; 32] {
    sha512_half(&[&[0x00, space][..], &parts.concat()].concat())
}

/// `keylet::firewall`: one for each account.
pub(crate) fn firewall_key(owner: &[u8; 20]) -> [u8; 32] {
    key(b'U', &[owner])
}

/// `keylet::delegate`.
pub(crate) fn delegate_key(account: &[u8; 20], delegate: &[u8; 20]) -> [u8; 32] {
    key(b'E', &[account, delegate])
}

/// The second signature, when there is one, by `party`'s own rules.
pub(super) fn signs(v: &View<'_>, top: &[Field<'_>], party: &[u8; 20]) -> Step {
    let Some(second) = get(top, COUNTERPARTY_SIGNATURE.0, COUNTERPARTY_SIGNATURE.1).and_then(inner) else { return Ok(()) };
    if get(&second, 15, 3).is_none() && root(v.state, party).is_none() {
        return Err(Stop::Hold("terNO_ACCOUNT"));
    }
    check_one(v, party, &second, false)
}

/// `LoanTransfer::checkSign`'s second half.
pub(super) fn loan_transfer(v: &View<'_>, top: &[Field<'_>], tt: u16, account: &[u8; 20]) -> Step {
    if tt != TT_LOAN_TRANSFER || !applies() || !has(top, COUNTERPARTY_SIGNATURE) {
        return Ok(());
    }
    let entry_id = |key: Option<[u8; 32]>, ty, f| id(&fields(&read(v.state, &key?, ty)?)?, f);
    let owner = |key: Option<[u8; 32]>| who(&fields(&read(v.state, &key?, LT_LOAN_BROKER)?)?, OWNER);
    let other = || {
        let buying = owner(id(top, LOAN_BROKER_ID))?;
        let selling = owner(entry_id(id(top, LOAN_ID), LT_LOAN, LOAN_BROKER_ID))?;
        Some(if *account == selling { buying } else { selling })
    };
    // Not final: the open ledger may hold the loan or the broker already.
    let Some(party) = who(top, COUNTERPARTY).or_else(other) else { return Err(Stop::Hold("temBAD_SIGNER")) };
    signs(v, top, &party)
}

/// `Transactor::checkFirewall`, the three types that change who may sign.
pub(super) fn key_change(v: &View<'_>, top: &[Field<'_>], tt: u16, account: &[u8; 20]) -> Step {
    if !applies() || !matches!(tt, TT_SET_REGULAR_KEY | TT_SIGNER_LIST_SET | TT_DELEGATE_SET) {
        return Ok(());
    }
    if amendment_enabled("Firewall") == Some(false) {
        return Ok(());
    }
    let Some(wall) = read(v.state, &firewall_key(account), LT_FIREWALL) else { return Ok(()) };
    let signed = has(top, COUNTERPARTY_SIGNATURE);
    let needed = if tt == TT_DELEGATE_SET {
        match amendment_enabled("FirewallLimits") {
            Some(false) => return Ok(()),
            None => return Err(Stop::Unknown("a DelegateSet behind a firewall, and whether FirewallLimits is on is unknown".into())),
            Some(true) => grants(v, top, account),
        }
    } else {
        true
    };
    if needed && !signed {
        return Err(refuse("tefFIREWALL_BLOCK"));
    }
    signs(v, top, &counterparty(&wall)?)
}

fn counterparty(wall: &[u8]) -> Result<[u8; 20], Stop> {
    let named = fields(wall).and_then(|f| who(&f, COUNTERPARTY));
    named.ok_or_else(|| Stop::Unknown("a Firewall without its Counterparty".into()))
}

/// `firewallDelegateGrants`: whether a DelegateSet names a permission the delegate does not have.
fn grants(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20]) -> bool {
    let named = |f: &[Field<'_>]| -> Vec<u32> {
        let list = get(f, PERMISSIONS.0, PERMISSIONS.1).and_then(inner).unwrap_or_default();
        list.iter()
            .filter_map(|p| get(&inner(p)?, PERMISSION_VALUE.0, PERMISSION_VALUE.1).and_then(|x| be_u32(x.value)))
            .collect()
    };
    let entry = who(top, AUTHORIZE).and_then(|d| read(v.state, &delegate_key(account, &d), LT_DELEGATE));
    let held = entry.as_deref().and_then(fields).map(|f| named(&f)).unwrap_or_default();
    named(top).iter().any(|p| !held.contains(p))
}

/// The Firewall's own types: their `preclaim` up to the second signature, in its order. `Ok` where a `tec` comes first.
pub(super) fn own_types(v: &View<'_>, top: &[Field<'_>], tt: u16) -> Step {
    // With a Delegate `checkPermission` runs first; `judge` has said that it is not ported.
    if !applies() || get(top, 8, 12).is_some() {
        return Ok(());
    }
    let Some(account) = who(top, ACCOUNT) else { return Ok(()) };
    match tt {
        TT_FIREWALL_SET => firewall_set(v, top, &account),
        TT_FIREWALL_DELETE => match named_firewall(v, top, &account) {
            Some(wall) => signs(v, top, &counterparty(&wall)?),
            None => Ok(()),
        },
        TT_WITHDRAW_PREAUTH => withdraw_preauth(v, top, &account),
        TT_FIREWALL_LIMIT_SET => limit_set(v, top, &account),
        _ => Ok(()),
    }
}

/// The firewall `FirewallID` names, if it is `account`'s (else `tecNO_TARGET`, `tecNO_PERMISSION`).
fn named_firewall(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20]) -> Option<Vec<u8>> {
    let wall = read(v.state, &id(top, FIREWALL_ID)?, LT_FIREWALL)?;
    (who(&fields(&wall)?, OWNER) == Some(*account)).then_some(wall)
}

fn firewall_set(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20]) -> Step {
    if !has(top, FIREWALL_ID) {
        return Ok(());
    }
    if !has(top, COUNTERPARTY_SIGNATURE) {
        // The owner alone may start to refuse unlisted assets, once FirewallLimits is on, and change nothing else.
        let refuses = get(top, UNLISTED_ASSETS.0, UNLISTED_ASSETS.1).map(|x| x.value) == Some(&[1][..]);
        let more = [COUNTERPARTY, MAX_FEE, DESTINATION_TAG].iter().any(|f| has(top, *f));
        let alone = refuses && !more && amendment_enabled("FirewallLimits") != Some(false);
        return if alone { Ok(()) } else { Err(refuse("temBAD_SIGNER")) };
    }
    let Some(wall) = named_firewall(v, top, account) else { return Ok(()) };
    let now = counterparty(&wall)?;
    // tecDUPLICATE, tecNO_DST.
    if who(top, COUNTERPARTY).is_some_and(|new| new == now || root(v.state, &new).is_none()) {
        return Ok(());
    }
    signs(v, top, &now)
}

fn withdraw_preauth(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20]) -> Step {
    let tag = get(top, DESTINATION_TAG.0, DESTINATION_TAG.1).and_then(|x| be_u32(x.value)).unwrap_or(0).to_be_bytes();
    let there = |to: &[u8; 20]| read(v.state, &key(b'W', &[account, to, &tag]), LT_WITHDRAW_PREAUTH).is_some();
    // tecNO_TARGET, tecDUPLICATE; tecNO_ENTRY.
    let first = match (who(top, AUTHORIZE), who(top, UNAUTHORIZE)) {
        (Some(to), _) => root(v.state, &to).is_none() || there(&to),
        (None, Some(to)) => !there(&to),
        (None, None) => true,
    };
    // tecNO_TARGET, tecNO_PERMISSION.
    let wall = read(v.state, &firewall_key(account), LT_FIREWALL).filter(|_| id(top, FIREWALL_ID) == Some(firewall_key(account)));
    match wall.filter(|_| !first) {
        Some(wall) => signs(v, top, &counterparty(&wall)?),
        None => Ok(()),
    }
}

fn limit_set(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20]) -> Step {
    let Some(wall) = read(v.state, &firewall_key(account), LT_FIREWALL) else { return Ok(()) };
    let Some(limited) = has_limit(v, top, account) else { return Ok(()) };
    // tecNO_ENTRY.
    if flags(top) & TF_LIMIT_DELETE != 0 && !limited {
        return Ok(());
    }
    if !has(top, COUNTERPARTY_SIGNATURE) {
        return Err(Stop::Unknown("a FirewallLimitSet nobody else signed: whether it loosens a limit is not ported".into()));
    }
    signs(v, top, &counterparty(&wall)?)
}

/// Whether the account has a limit on `Asset` (`firewallLimitField`); None when it holds none of it, or its line is an
/// AMM's, a vault's or a loan broker's (`tecNO_LINE`, `tecOBJECT_NOT_FOUND`, `tecNO_PERMISSION`).
fn has_limit(v: &View<'_>, top: &[Field<'_>], account: &[u8; 20]) -> Option<bool> {
    let asset = get(top, ASSET.0, ASSET.1)?.value;
    if asset.len() == 20 {
        return Some(has(&fields(&root(v.state, account)?)?, LIMIT));
    }
    if let Some(token) = mpt_of_issue(asset) {
        let holding = read(v.state, &keylet::mptoken_key(&keylet::mpt_issuance_key(&token), account).0, LT_MPTOKEN)?;
        return Some(has(&fields(&holding)?, LIMIT));
    }
    let currency = <[u8; 20]>::try_from(asset.get(..20)?).ok()?;
    let issuer = <[u8; 20]>::try_from(asset.get(20..40)?).ok()?;
    let line = read(v.state, &keylet::ripple_state_key(account, &issuer, &currency).0, LT_RIPPLE_STATE)?;
    let line = fields(&line)?;
    let (reserve, limit) = if *account < issuer { (LSF_LOW_RESERVE, LOW_LIMIT) } else { (LSF_HIGH_RESERVE, HIGH_LIMIT) };
    let pseudo = root(v.state, &issuer).as_deref().and_then(fields).is_some_and(|r| PSEUDO.iter().any(|f| has(&r, *f)));
    (flags(&line) & reserve != 0 && !pseudo).then(|| has(&line, limit))
}
