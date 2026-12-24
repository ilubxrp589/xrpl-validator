//! Who may sign for an account that has been silent (amendment `Beneficiary`): `BeneficiarySet.cpp`, and the time of its last
//! word that `Transactor::apply` keeps.

use super::*;

const KIND: &str = "Beneficiary";

fn key(id: &[u8; 20]) -> Hash256 {
    index(b'F', &[id])
}

pub(super) fn set_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    match account(&tx.fields, "Beneficiary") {
        None => no(read(sb, &key(&tx.account), KIND).is_none(), TxResult::NoEntry),
        Some(who) => no(root(sb, &who).is_none(), TxResult::NoTarget),
    }
}

pub(super) fn set(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (f, id, root_key) = (&tx.fields, key(&tx.account), keylet::account_root_key(&tx.account));
    let old = read(sb, &id, KIND);
    if !has(f, "Beneficiary") {
        let old = old.ok_or(TxResult::TecInternal)?;
        unlisted(sb, &tx.account, &id, page(&old, "OwnerNode"));
        owner_count_add(sb, &tx.account, -1);
        sb.delete(id);
        let mut me = root(sb, &tx.account).ok_or(TxResult::TefInternal)?;
        me.as_object_mut().map(|o| o.remove("LastInteraction"));
        put_json(sb, root_key, &me);
        return Ok(());
    }
    let who = account(f, "Beneficiary").ok_or(TxResult::Malformed)?;
    if let Some(mut b) = old {
        b["Beneficiary"] = json!(hex::encode(who));
        b["TimeLock"] = f["TimeLock"].clone();
        put_json(sb, id, &b);
        return Ok(());
    }
    // The balance as it stands, the fee taken.
    no(balance(sb, &tx.account) < reserve(sb, &tx.account, 1), TxResult::InsufficientReserve)?;
    let node = listed(sb, &tx.account, &id);
    let b = json!({"LedgerEntryType": KIND, "Flags": 0, "Account": hex::encode(tx.account), "Beneficiary": hex::encode(who), "TimeLock": f["TimeLock"], "OwnerNode": node});
    put_json(sb, id, &b);
    owner_count_add(sb, &tx.account, 1);
    let mut me = root(sb, &tx.account).ok_or(TxResult::TefInternal)?;
    me["LastInteraction"] = json!(now(sb));
    put_json(sb, root_key, &me);
    Ok(())
}

/// The account's last word is now, unless its beneficiary spoke for it (`signedByBeneficiary`). An account without a
/// beneficiary has no such field, and nothing happens.
pub(crate) fn spoke(tx: &TxFields, sb: &Sandbox, me: &mut Value) {
    const MASTER_OFF: u32 = 0x0010_0000;
    if !has(me, "LastInteraction") || !enabled(sb, "Beneficiary") {
        return;
    }
    let signer = tx.fields["SigningPubKey"].as_str().and_then(|k| hex::decode(k).ok()).filter(|k| !k.is_empty());
    let signer = signer.map(|k| xrpl_core::crypto::signing::public_key_to_account_id(&k));
    let by_owner = signer == account(me, "RegularKey") || (flags(me) & MASTER_OFF == 0 && signer == Some(tx.account));
    let named = read(sb, &key(&tx.account), KIND).and_then(|b| account(&b, "Beneficiary"));
    if by_owner || signer.is_none() || named != signer {
        me["LastInteraction"] = json!(now(sb));
    }
}
