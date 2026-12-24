//! Payment channels of issued currencies and tokens (amendment `TokenPaychan`: `PaymentChannelCreate.cpp`, `…Fund.cpp`,
//! `…Claim.cpp`, `…Clawback.cpp`, `PaymentChannelHelpers.cpp`) and a channel's new key (`PaymentChannelRotate`). Channels of XRP are
//! `tx/pay_channel.rs`, which hands over here what is not theirs.

use super::*;
use crate::tx::pay_channel::{close_channel, is_channel_expired};

const KIND: &str = "PayChannel";
const RENEW: u32 = 0x0001_0000;
const CLOSE: u32 = 0x0002_0000;

pub(crate) fn enabled(rules: &Sandbox) -> bool {
    super::enabled(rules, "TokenPaychan")
}

fn token(v: &Value, f: &str) -> Option<Amount> {
    amount(v, f).filter(|a| a.asset != HeldAsset::Xrp)
}

/// A transaction whose `Amount` is of a token, where a channel may hold one.
pub(crate) fn of_token(tx: &TxFields, rules: &Sandbox) -> bool {
    token(&tx.fields, "Amount").is_some() && enabled(rules)
}

/// The transaction as if its tokens were XRP, for the checks that do not depend on what a channel holds.
pub(crate) fn as_xrp(tx: &TxFields) -> TxFields {
    let mut plain = tx.clone();
    for f in ["Amount", "Balance"] {
        if token(&tx.fields, f).is_some_and(|a| !a.negative && !a.is_zero()) {
            plain.fields[f] = json!("1");
        }
    }
    plain
}

fn channel(tx: &TxFields, sb: &Sandbox) -> Option<(Hash256, Value)> {
    let key = hash(&tx.fields, "Channel")?;
    Some((key, read(sb, &key, KIND)?))
}

/// Its owner, who it pays, what is in it, what it has paid.
fn parts(ch: &Value) -> Result<([u8; 20], [u8; 20], Amount, Amount), TxResult> {
    let who = account(ch, "Account").zip(account(ch, "Destination"));
    let what = amount(ch, "Amount").zip(amount(ch, "Balance"));
    who.zip(what).map(|((a, b), (c, d))| (a, b, c, d)).ok_or(TxResult::TefBadLedger)
}

fn over(sb: &Sandbox, ch: &Value) -> bool {
    ["CancelAfter", "Expiration"].iter().any(|f| is_channel_expired(sb, ch[*f].as_u64()))
}

/// `saturatingAdd(now, SettleDelay)`.
fn settled_at(sb: &Sandbox, ch: &Value) -> u32 {
    now(sb).saturating_add(u32_of(ch, "SettleDelay").unwrap_or(0))
}

/// `a + b`.
fn sum(a: &Amount, b: &Amount) -> Option<Amount> {
    match a.asset {
        HeldAsset::Iou { .. } => a.iou_add(*b, Rounding::ToNearest).ok(),
        _ => Some(Amount { mantissa: a.mantissa.checked_add(b.mantissa).filter(|s| *s <= i64::MAX as u64)?, ..*a }),
    }
}

/// `isExactSum(a, b)`.
fn exact_sum(a: &Amount, b: &Amount) -> bool {
    let back = |s: &Amount, x: &Amount| less(s, x).ok();
    match a.asset {
        HeldAsset::Iou { .. } => sum(a, b).is_some_and(|s| back(&s, a) == Some(*b) && back(&s, b) == Some(*a)),
        _ => sum(a, b).is_some(),
    }
}

/// `isExactDifference(a, b)`.
fn exact_difference(a: &Amount, b: &Amount) -> bool {
    match a.asset {
        HeldAsset::Iou { .. } => less(a, b).is_ok_and(|d| sum(&d, b) == Some(*a) && less(a, &d).is_ok_and(|r| r == *b)),
        _ => a.mantissa >= b.mantissa,
    }
}

/// `payChanLockPrecisionHelper`: an issued currency must leave the line exactly.
fn leaves_exactly(sb: &Sandbox, from: &[u8; 20], a: &Amount) -> Step {
    let iou = matches!(a.asset, HeldAsset::Iou { .. });
    no(iou && !exact_difference(&holding::account_holds(sb, from, &a.asset, false, false), a), TxResult::PrecisionLoss)
}

fn check_lock(sb: &Sandbox, from: &[u8; 20], to: &[u8; 20], a: &Amount) -> Step {
    no(issuer(&a.asset) == *from, TxResult::NoPermission)?;
    can_lock(sb, from, to, a, enabled_v11(sb))
}

// ---- a new one, and more into it ------------------------------------------------------------------------------------

pub(crate) fn create_preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    told(may_create(tx, sb))
}

fn may_create(tx: &TxFields, sb: &Sandbox) -> Step {
    const TAG_NEEDED: u32 = 0x0002_0000;
    const NO_CHANNELS: u32 = 0x1000_0000;
    let f = &tx.fields;
    let (a, to) = amount(f, "Amount").zip(account(f, "Destination")).ok_or(TxResult::Malformed)?;
    if !super::enabled(sb, "Sponsor") {
        no(balance(sb, &tx.account) < reserve(sb, &tx.account, 1), TxResult::InsufficientReserve)?;
    }
    let theirs = root(sb, &to).ok_or(TxResult::NoDst)?;
    no(flags(&theirs) & NO_CHANNELS != 0, TxResult::NoPermission)?;
    no(flags(&theirs) & TAG_NEEDED != 0 && !has(f, "DestinationTag"), TxResult::DstTagNeeded)?;
    no(crate::tx::misc::is_pseudo_root(&theirs), TxResult::NoPermission)?;
    let by = issuer(&a.asset);
    no(matches!(a.asset, HeldAsset::Mpt(_)) && crate::tx::misc::is_pseudo_account(sb, &by), TxResult::WrongAsset)?;
    check_lock(sb, &tx.account, &to, &a)?;
    leaves_exactly(sb, &tx.account, &a)
}

pub(crate) fn create(tx: &TxFields, sb: &mut Sandbox) -> TxResult {
    told(created(tx, sb))
}

fn created(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    let (a, to) = amount(f, "Amount").zip(account(f, "Destination")).ok_or(TxResult::Malformed)?;
    no(is_channel_expired(sb, f["CancelAfter"].as_u64()), TxResult::Expired)?;
    if super::enabled(sb, "Sponsor") {
        sponsor::affords(sb, tx, 1, TxResult::InsufficientReserve)?;
    }
    let n = sequence(tx);
    let key = keylet::pay_channel_key(&me, &to, n);
    let mut ch = json!({"LedgerEntryType": KIND, "Flags": 0, "Account": hex::encode(me), "Destination": hex::encode(to), "Amount": a.to_json(),
                        "Balance": Amount::zero(a.asset).to_json(), "Sequence": n});
    for name in ["SettleDelay", "PublicKey", "CancelAfter", "SourceTag", "DestinationTag"] {
        if has(f, name) {
            ch[name] = f[name].clone();
        }
    }
    let rate = holding::asset_transfer_rate(sb, &a.asset);
    if rate != PARITY {
        ch["TransferRate"] = json!(rate);
    }
    ch["OwnerNode"] = listed(sb, &me, &key);
    ch["DestinationNode"] = listed(sb, &to, &key);
    let by = issuer(&a.asset);
    if by != me && by != to && matches!(a.asset, HeldAsset::Iou { .. }) {
        ch["IssuerNode"] = listed(sb, &by, &key);
    }
    let payer = sponsor::payer(tx, &me);
    sponsor::mark(&mut ch, "Sponsor", payer);
    put_json(sb, key, &ch);
    lock(sb, &me, &a)?;
    sponsor::owner_count(sb, &me, payer, 1);
    Ok(())
}

pub(crate) fn fund_preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    let Some((_, ch)) = channel(tx, sb) else { return TxResult::NoEntry };
    let of = |v: &Value| amount(v, "Amount").map(|a| a.asset);
    told(no(of(&tx.fields) != of(&ch), TxResult::WrongAsset))
}

/// What funding a channel of tokens comes to; None: it holds XRP, or is none.
pub(crate) fn fund(tx: &TxFields, sb: &mut Sandbox) -> Option<TxResult> {
    let (key, ch) = channel(tx, sb).filter(|(_, ch)| token(ch, "Amount").is_some())?;
    Some(told(funded(tx, sb, key, ch)))
}

fn funded(tx: &TxFields, sb: &mut Sandbox, key: Hash256, mut ch: Value) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    let (owner, to, all, paid) = parts(&ch)?;
    if over(sb, &ch) {
        return close(sb, key, &ch, tx);
    }
    no(owner != me, TxResult::NoPermission)?;
    if let Some(ends) = u32_of(f, "Expiration") {
        let soonest = settled_at(sb, &ch).min(u32_of(&ch, "Expiration").unwrap_or(u32::MAX));
        no(ends < soonest, TxResult::NoPermission)?;
        ch["Expiration"] = json!(ends);
    }
    let more = amount(f, "Amount").ok_or(TxResult::Malformed)?;
    no(root(sb, &to).is_none(), TxResult::NoDst)?;
    check_lock(sb, &me, &to, &more)?;
    leaves_exactly(sb, &me, &more)?;
    // At a higher fee than the channel's own, who is paid would get less than agreed.
    let rate = u32_of(&ch, "TransferRate").map_or(PARITY, u64::from);
    no(to != issuer(&more.asset) && rate < holding::asset_transfer_rate(sb, &more.asset), TxResult::NoPermission)?;
    no(!exact_sum(&all, &more), TxResult::PrecisionLoss)?;
    let total = sum(&all, &more).ok_or(TxResult::PrecisionLoss)?;
    no(!exact_difference(&total, &paid), TxResult::PrecisionLoss)?;
    lock(sb, &me, &more)?;
    ch["Amount"] = total.to_json();
    put_json(sb, key, &ch);
    Ok(())
}

// ---- out of it ------------------------------------------------------------------------------------------------------

pub(crate) fn claim_preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    told(may_claim(tx, sb))
}

fn may_claim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (_, ch) = channel(tx, sb).ok_or(TxResult::NoTarget)?;
    let (_, to, all, _) = parts(&ch)?;
    let other = |f| amount(&tx.fields, f).is_some_and(|a| a.asset != all.asset);
    no(other("Balance") || other("Amount"), TxResult::WrongAsset)?;
    if has(&tx.fields, "Balance") { can_release(sb, &to, &all, true) } else { Ok(()) }
}

/// Whether a claim's key is the channel's: the one it has, or the one before while that still counts.
pub(crate) fn key_of(sb: &Sandbox, ch: &Value, key: &str) -> bool {
    let is = |f: &str| ch[f].as_str().is_some_and(|k| k.eq_ignore_ascii_case(key));
    is("PublicKey") || (is("PreviousPublicKey") && ch["PreviousKeyExpiration"].as_u64().is_some_and(|t| !is_channel_expired(sb, Some(t))))
}

/// What a claim on a channel of tokens comes to; None: it holds XRP, or is none.
pub(crate) fn claim(tx: &TxFields, sb: &mut Sandbox) -> Option<TxResult> {
    let (key, ch) = channel(tx, sb).filter(|(_, ch)| token(ch, "Amount").is_some())?;
    Some(told(claimed(tx, sb, key, ch)))
}

fn claimed(tx: &TxFields, sb: &mut Sandbox, key: Hash256, mut ch: Value) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    let (owner, to, all, mut paid) = parts(&ch)?;
    if over(sb, &ch) {
        return close(sb, key, &ch, tx);
    }
    no(me != owner && me != to, TxResult::NoPermission)?;
    if let Some(wanted) = amount(f, "Balance") {
        let signed = has(f, "Signature");
        no(me == to && !signed, TxResult::NoPermission)?;
        no(signed && !key_of(sb, &ch, f["PublicKey"].as_str().unwrap_or("")), TxResult::NoPermission)?;
        no(wanted.number() > all.number() || wanted.number() <= paid.number(), TxResult::UnfundedPayment)?;
        no(!exact_difference(&all, &wanted) || !exact_difference(&wanted, &paid), TxResult::PrecisionLoss)?;
        let theirs = root(sb, &to).ok_or(TxResult::NoDst)?;
        step(crate::tx::misc::verify_deposit_preauth(sb, tx, &me, &to, &theirs))?;
        let rate = u32_of(&ch, "TransferRate").map_or(PARITY, u64::from);
        let prior = balance(sb, &me).saturating_add(tx.account_fee());
        release_to(sb, &owner, &to, &less(&wanted, &paid)?, rate, (me == to).then_some(prior))?;
        paid = wanted;
        ch["Balance"] = paid.to_json();
    }
    if flags(f) & RENEW != 0 {
        no(owner != me, TxResult::NoPermission)?;
        if let Some(all) = ch.as_object_mut() {
            all.remove("Expiration");
        }
    }
    if flags(f) & CLOSE != 0 {
        if to == me || paid == all {
            return close(sb, key, &ch, tx);
        }
        let ends = settled_at(sb, &ch);
        if u32_of(&ch, "Expiration").is_none_or(|was| was > ends) {
            ch["Expiration"] = json!(ends);
        }
    }
    put_json(sb, key, &ch);
    Ok(())
}

/// `closeChannel`: what it has not paid goes back to its owner.
fn close(sb: &mut Sandbox, key: Hash256, ch: &Value, tx: &TxFields) -> Step {
    let (owner, to, all, paid) = parts(ch)?;
    if all.asset == HeldAsset::Xrp {
        return step(close_channel(sb, &key, ch));
    }
    let prior = balance(sb, &tx.account).saturating_add(tx.account_fee());
    unlisted(sb, &owner, &key, page(ch, "OwnerNode"));
    if has(ch, "DestinationNode") {
        unlisted(sb, &to, &key, page(ch, "DestinationNode"));
    }
    holding::decrease_owner_count_for_object(sb, &owner, ch, 1);
    let rest = less(&all, &paid)?;
    if !rest.is_zero() {
        can_release(sb, &owner, &rest, false)?;
        release_to(sb, &owner, &owner, &rest, PARITY, (owner == tx.account).then_some(prior))?;
    }
    if has(ch, "IssuerNode") {
        unlisted(sb, &issuer(&all.asset), &key, page(ch, "IssuerNode"));
    }
    // As it ends: a claim may have paid out of it first.
    put_json(sb, key, ch);
    sb.delete(key);
    Ok(())
}

// ---- the issuer takes it back, the owner changes its key ------------------------------------------------------------

pub(super) fn clawback_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const CLAWS: u32 = 0x8000_0000;
    const NO_FREEZE: u32 = 0x0020_0000;
    let (_, ch) = channel(tx, sb).ok_or(TxResult::NoTarget)?;
    let (owner, _, all, _) = parts(&ch)?;
    let by = issuer(&all.asset);
    no(all.asset == HeldAsset::Xrp || by != tx.account, TxResult::NoPermission)?;
    no(owner == by, TxResult::TecInternal)?;
    no(amount(&tx.fields, "Amount").is_some_and(|a| a.asset != all.asset), TxResult::WrongAsset)?;
    let may = match &all.asset {
        HeldAsset::Mpt(id) => {
            let issuance = json_at(sb, &keylet::mpt_issuance_key(id)).ok_or(TxResult::TecInternal)?;
            flags(&issuance) & crate::tx::mpt::LSF_MPT_CAN_CLAWBACK as u32 != 0
        }
        _ => {
            let f = flags(&root(sb, &by).ok_or(TxResult::TecInternal)?);
            f & CLAWS != 0 && f & NO_FREEZE == 0
        }
    };
    no(!may, TxResult::NoPermission)
}

pub(super) fn clawback(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (key, mut ch) = channel(tx, sb).ok_or(TxResult::TecInternal)?;
    let (owner, _, all, paid) = parts(&ch)?;
    let rest = less(&all, &paid)?;
    no(rest.is_zero() || rest.negative, TxResult::TecInternal)?;
    let some = amount(&tx.fields, "Amount").filter(|a| a.number() < rest.number());
    let (left, taken) = match &some {
        Some(a) => (less(&all, a)?, *a),
        None => (paid, rest),
    };
    let exact = some.is_none() || (exact_difference(&all, &taken) && exact_difference(&left, &paid));
    no(!exact, TxResult::PrecisionLoss)?;
    // An issued currency came back to its issuer when it was locked.
    if let HeldAsset::Mpt(_) = all.asset {
        release(sb, &owner, &tx.account, &taken, PARITY)?;
    }
    ch["Amount"] = left.to_json();
    if some.is_none() {
        return close(sb, key, &ch, tx);
    }
    put_json(sb, key, &ch);
    Ok(())
}

pub(super) fn rotate(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (key, mut ch) = channel(tx, sb).ok_or(TxResult::NoEntry)?;
    if over(sb, &ch) {
        return close(sb, key, &ch, tx);
    }
    no(account(&ch, "Account") != Some(tx.account), TxResult::NoPermission)?;
    let new = tx.fields["PublicKey"].as_str().ok_or(TxResult::Malformed)?;
    no(ch["PublicKey"].as_str().is_some_and(|k| k.eq_ignore_ascii_case(new)), TxResult::Duplicate)?;
    // One key before this one, and only when the time to claim with it is over.
    let waits = has(&ch, "PreviousPublicKey") && !is_channel_expired(sb, ch["PreviousKeyExpiration"].as_u64());
    no(waits, TxResult::TooSoon)?;
    ch["PreviousPublicKey"] = ch["PublicKey"].clone();
    ch["PreviousKeyExpiration"] = json!(settled_at(sb, &ch));
    ch["PublicKey"] = json!(new);
    put_json(sb, key, &ch);
    Ok(())
}
