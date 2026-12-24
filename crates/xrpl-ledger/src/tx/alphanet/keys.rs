//! A post-quantum key published in the ledger, which other accounts' signatures may then name by its id (`PQKeySet.cpp`, amendment
//! `QuantumUOV`). Who may sign with it, and that the key is one, is the mempool check's.

use super::*;

const KIND: &str = "PQPublicKey";

/// `pq::calcAccountID`: a key's id, by the bytes of its form (two for its kind, then the key).
pub(super) fn id_of(form: &[u8]) -> [u8; 20] {
    xrpl_core::crypto::signing::public_key_to_account_id(form)
}

pub(super) fn key(id: &[u8; 20]) -> Hash256 {
    index(b'8', &[id])
}

fn form(tx: &TxFields) -> Option<Vec<u8>> {
    hex::decode(tx.fields.get("PQPublicKey")?.as_str()?).ok().filter(|k| k.len() > 2)
}

fn named(tx: &TxFields) -> Result<Hash256, TxResult> {
    let id = tx.fields["PQKeyID"].as_str().and_then(|s| hex::decode(s).ok()).and_then(|b| <[u8; 20]>::try_from(b).ok());
    id.map(|id| key(&id)).ok_or(TxResult::Malformed)
}

pub(super) fn set_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    if let Some(form) = form(tx) {
        return no(sb.exists(&key(&id_of(&form))), TxResult::Duplicate);
    }
    let e = read(sb, &named(tx)?, KIND).ok_or(TxResult::NoEntry)?;
    no(account(&e, "Owner") != Some(tx.account), TxResult::NoPermission)
}

pub(super) fn set(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let me = tx.account;
    if has(&tx.fields, "PQKeyID") {
        let k = named(tx)?;
        let e = read(sb, &k, KIND).ok_or(TxResult::TecInternal)?;
        crate::ledger::directory::owner_dir_remove(sb, &me, &k, page(&e, "OwnerNode"), false);
        owner_count_add(sb, &me, -1);
        sb.delete(k);
        return Ok(());
    }
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    no(prior < reserve(sb, &me, 1), TxResult::InsufficientReserve)?;
    let form = form(tx).ok_or(TxResult::Malformed)?;
    let k = key(&id_of(&form));
    let node = listed(sb, &me, &k);
    let e = json!({"LedgerEntryType": KIND, "Flags": 0, "PQPublicKeyType": form[1], "PQPublicKeyData": hex::encode_upper(&form[2..]),
                   "Owner": hex::encode(me), "OwnerNode": node});
    put_json(sb, k, &e);
    owner_count_add(sb, &me, 1);
    Ok(())
}
