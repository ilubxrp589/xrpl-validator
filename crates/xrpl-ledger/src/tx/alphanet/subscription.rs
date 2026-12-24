//! A payment again and again, which who gets it collects (amendment `Subscription`): `SubscriptionSet.cpp`,
//! `SubscriptionCancel.cpp`, `SubscriptionClaim.cpp`, `SubscriptionHelpers.h`.

use super::*;

const KIND: &str = "Subscription";
const ONCE: u32 = 0x0001_0000;

fn named(tx: &TxFields, sb: &Sandbox) -> Option<(Hash256, Value)> {
    let id = hash(&tx.fields, "SubscriptionID")?;
    Some((id, read(sb, &id, KIND)?))
}

pub(super) fn set_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const WANTS_TAG: u32 = 0x0002_0000;
    let a = amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?;
    let to = if has(&tx.fields, "SubscriptionID") {
        let (_, s) = named(tx, sb).ok_or(TxResult::NoEntry)?;
        no(account(&s, "Account") != Some(tx.account), TxResult::NoPermission)?;
        no(amount(&s, "Amount").map(|was| was.asset) != Some(a.asset), TxResult::WrongAsset)?;
        account(&s, "Destination")
    } else {
        let to = account(&tx.fields, "Destination");
        let dst = to.and_then(|to| root(sb, &to)).ok_or(TxResult::NoDst)?;
        no(crate::tx::misc::is_pseudo_account(sb, &to.unwrap_or_default()), TxResult::NoPermission)?;
        no(flags(&dst) & WANTS_TAG != 0 && !has(&tx.fields, "DestinationTag"), TxResult::DstTagNeeded)?;
        to
    };
    if a.asset == HeldAsset::Xrp {
        return Ok(());
    }
    can_pay(sb, &tx.account, &to.ok_or(TxResult::Malformed)?, &a, &a)
}

pub(super) fn set(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (f, now) = (&tx.fields, now(sb));
    let ends = u32_of(f, "Expiration");
    if let Some((id, mut s)) = named(tx, sb) {
        s["Amount"] = f["Amount"].clone();
        if let Some(every) = u32_of(f, "Frequency") {
            s["Frequency"] = json!(every);
            s["NextClaimTime"] = json!(now);
            s["Balance"] = f["Amount"].clone();
        }
        match ends {
            Some(0) => drop(s.as_object_mut().and_then(|s| s.remove("Expiration"))),
            Some(at) if at < now => return Err(TxResult::Expired),
            Some(at) => s["Expiration"] = json!(at),
            None => {}
        }
        put_json(sb, id, &s);
        return Ok(());
    }
    // The fee is taken already: this one counts the balance as it stands.
    no(balance(sb, &tx.account) < reserve(sb, &tx.account, 1), TxResult::InsufficientReserve)?;
    let to = account(f, "Destination").ok_or(TxResult::Malformed)?;
    let key = index(b'k', &[&tx.account, &to, &sequence(tx).to_be_bytes()]);
    let starts = u32_of(f, "StartTime").unwrap_or(now);
    no(starts < now, TxResult::NoPermission)?;
    no(ends.is_some_and(|at| at < now || at < starts), TxResult::Expired)?;
    let mut s = json!({"LedgerEntryType": KIND, "Flags": flags(f) & ONCE, "Account": hex::encode(tx.account), "Destination": hex::encode(to),
                       "Sequence": sequence(tx), "Amount": f["Amount"], "Balance": f["Amount"], "Frequency": f["Frequency"], "NextClaimTime": starts});
    for name in ["DestinationTag", "Expiration"] {
        if let Some(v) = f.get(name) {
            s[name] = v.clone();
        }
    }
    s["OwnerNode"] = listed(sb, &tx.account, &key);
    s["DestinationNode"] = listed(sb, &to, &key);
    owner_count_add(sb, &tx.account, 1);
    put_json(sb, key, &s);
    Ok(())
}

/// `deleteSubscription`.
fn delete(sb: &mut Sandbox, id: Hash256, s: &Value) -> Step {
    let (from, to) = account(s, "Account").zip(account(s, "Destination")).ok_or(TxResult::TefBadLedger)?;
    unlisted(sb, &from, &id, page(s, "OwnerNode"));
    unlisted(sb, &to, &id, page(s, "DestinationNode"));
    owner_count_add(sb, &from, -1);
    sb.delete(id);
    Ok(())
}

pub(super) fn cancel_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (_, s) = named(tx, sb).ok_or(TxResult::NoEntry)?;
    let one_of_them = [account(&s, "Account"), account(&s, "Destination")].contains(&Some(tx.account));
    no(!expired(sb, u32_of(&s, "Expiration")) && !one_of_them, TxResult::NoPermission)
}

pub(super) fn cancel(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, s) = named(tx, sb).ok_or(TxResult::TecInternal)?;
    delete(sb, id, &s)
}

/// What is left to collect, and since when: a period that is over with a part of it left makes room for the next
/// (`periodEnded`, `nextPeriodStart`).
fn due(s: &Value, now: u32) -> Option<(Amount, u32)> {
    let (each, left) = amount(s, "Amount").zip(amount(s, "Balance"))?;
    let (next, every) = u32_of(s, "NextClaimTime").zip(u32_of(s, "Frequency"))?;
    let over = u64::from(now) >= u64::from(next) + u64::from(every);
    Some(if over && left != each { (each, next.saturating_add(every)) } else { (left, next) })
}

pub(super) fn claim_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (_, s) = named(tx, sb).ok_or(TxResult::NoEntry)?;
    let (from, to) = account(&s, "Account").zip(account(&s, "Destination")).ok_or(TxResult::TefBadLedger)?;
    no(to != tx.account, TxResult::NoPermission)?;
    no(from == to, TxResult::TecInternal)?;
    no(root(sb, &from).is_none() || root(sb, &to).is_none(), TxResult::NoEntry)?;
    let (a, each) = amount(&tx.fields, "Amount").zip(amount(&s, "Amount")).ok_or(TxResult::Malformed)?;
    no(a.asset != each.asset, TxResult::WrongAsset)?;
    no(a.number() > each.number(), TxResult::LimitExceeded)?;
    let (left, _) = due(&s, now(sb)).ok_or(TxResult::TefBadLedger)?;
    no(a.number() > left.number(), TxResult::InsufficientFunds)?;
    if a.asset == HeldAsset::Xrp {
        no(holding::xrp_liquid(sb, &from) < a.mantissa, TxResult::InsufficientFunds)?;
    } else {
        // `subscriptionClaimCost`: with the issuer's fee, unless one of them is the issuer.
        let by = issuer(&a.asset);
        let rate = holding::asset_transfer_rate(sb, &a.asset);
        let cost = if by == from || by == to { a } else { holding::add_transfer_fee(&a, rate).map_err(|_| TxResult::TefException)? };
        can_pay(sb, &from, &to, &a, &cost)?;
    }
    no(expired(sb, u32_of(&s, "Expiration")), TxResult::Expired)?;
    no(!expired(sb, u32_of(&s, "NextClaimTime")), TxResult::TooSoon)
}

pub(super) fn claim(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, mut s) = named(tx, sb).ok_or(TxResult::TecInternal)?;
    let from = account(&s, "Account").ok_or(TxResult::TefBadLedger)?;
    let (a, each) = amount(&tx.fields, "Amount").zip(amount(&s, "Amount")).ok_or(TxResult::Malformed)?;
    let (left, next) = due(&s, now(sb)).ok_or(TxResult::TefBadLedger)?;
    s["NextClaimTime"] = json!(next);
    s["Balance"] = left.to_json();
    no(a.number() > left.number(), TxResult::TecInternal)?;
    let prior = balance(sb, &tx.account).saturating_add(tx.account_fee());
    pay(sb, &from, &tx.account, &a, prior)?;
    let every = u32_of(&s, "Frequency").unwrap_or(0);
    if every != 0 {
        let rest = less(&left, &a)?;
        if rest.is_zero() {
            s["NextClaimTime"] = json!(next.saturating_add(every));
            s["Balance"] = each.to_json();
        } else {
            s["Balance"] = rest.to_json();
        }
    }
    if flags(&s) & ONCE != 0 {
        return delete(sb, id, &s);
    }
    put_json(sb, id, &s);
    Ok(())
}
