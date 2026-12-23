//! Who must sign a transaction second, on AlphaNet's build `c755b98` (its profile): the `CounterpartySignature` of the
//! types other than LoanSet. The signature is judged as a sender's is (`check_one`), for the account named here:
//! - `LoanTransfer::checkSign`, right after the sender's: the `Counterparty`, or when none is named the owner of the loan
//!   broker the sender does not own;
//! - `Transactor::checkFirewall`'s three types that change who may sign, right after `checkSign` (`firewall.rs`);
//! - the Firewall's own types, in their `preclaim`, after the fee: the counterparty the ledger's Firewall entry names,
//!   never one the transaction names. What `preclaim` answers before it with a `tec` takes the fee, so it is no refusal here.
//!
//! `docs/post-quantum/second-signer-2026-12-23.md`.

use super::super::alphanet_types::{
    applies, COUNTERPARTY_SIGNATURE, FIREWALL_ID, TT_FIREWALL_DELETE, TT_FIREWALL_LIMIT_SET, TT_FIREWALL_SET,
    TT_LOAN_TRANSFER, TT_WITHDRAW_PREAUTH,
};
use super::firewall::{destination_loosens, limit_on, loosens, next, preauthorized, TF_LIMIT_DELETE};
use super::*;

const LT_LOAN: u16 = 0x0089;
const LT_FIREWALL: u16 = 0x0204;

/// A field: its type and its number.
pub(super) type F = (u8, u8);
const ACCOUNT: F = (8, 1);
const OWNER: F = (8, 2);
const DESTINATION: F = (8, 3);
const AUTHORIZE: F = (8, 5);
const UNAUTHORIZE: F = (8, 6);
const COUNTERPARTY: F = (8, 26);
const DESTINATION_TAG: F = (2, 14);
const LOAN_BROKER_ID: F = (5, 37);
const LOAN_ID: F = (5, 38);
const MAX_FEE: F = (6, 33);
const UNLISTED_ASSETS: F = (16, 248);

pub(super) fn has(f: &[Field<'_>], n: F) -> bool {
    get(f, n.0, n.1).is_some()
}

pub(super) fn id(f: &[Field<'_>], n: F) -> Option<[u8; 32]> {
    get(f, n.0, n.1).and_then(|x| <[u8; 32]>::try_from(x.value).ok())
}

pub(super) fn who(f: &[Field<'_>], n: F) -> Option<[u8; 20]> {
    acct(f, n.0, n.1)
}

pub(super) fn key(space: u8, parts: &[&[u8]]) -> [u8; 32] {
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

/// Who signs for a change behind the firewall.
pub(super) fn counterparty(wall: &[u8]) -> Result<[u8; 20], Stop> {
    let named = fields(wall).and_then(|f| who(&f, COUNTERPARTY));
    named.ok_or_else(|| Stop::Unknown("a Firewall without its Counterparty".into()))
}

/// The Firewall's own types: their `preclaim` up to the second signature, in its order. `Ok` where a `tec` comes first.
pub(super) fn own_types(v: &View<'_>, top: &[Field<'_>], tt: u16) -> Step {
    if !applies() {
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
    let tag = get(top, DESTINATION_TAG.0, DESTINATION_TAG.1).and_then(|x| be_u32(x.value)).unwrap_or(0);
    let there = |to: &[u8; 20]| preauthorized(v, account, to, tag);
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
    if next() && has(top, DESTINATION) {
        return match destination_loosens(v, top, account, &wall) {
            None => Ok(()),
            Some(true) if !has(top, COUNTERPARTY_SIGNATURE) => Err(refuse("temBAD_SIGNER")),
            Some(_) => signs(v, top, &counterparty(&wall)?),
        };
    }
    let Some(limit) = limit_on(v, top, account) else { return Ok(()) };
    // tecNO_ENTRY.
    if flags(top) & TF_LIMIT_DELETE != 0 && limit.is_none() {
        return Ok(());
    }
    if !has(top, COUNTERPARTY_SIGNATURE) {
        return if loosens(top, &wall, limit.as_deref()) { Err(refuse("temBAD_SIGNER")) } else { Ok(()) };
    }
    signs(v, top, &counterparty(&wall)?)
}
