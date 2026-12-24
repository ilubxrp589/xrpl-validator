//! What moves from an older kind of key to a post-quantum one by a proof about the old key, which RISC Zero's machine makes and the node checks
//! ([`Receipts`]): who may sign for an account whose seed somebody proves to know (`QuantumRecover.cpp`, amendment `QuantumSunset`), and a balance
//! encrypted on an elliptic curve, which its holder encrypts again for the lattice (`ConfidentialMPTMigrate.cpp`, `ConfidentialMPTMigration`).
//! Both amendments are off on AlphaNet.

use std::sync::OnceLock;

use super::*;

type Id = [u8; 20];

/// A balance that moves: whose and of which token, what the ledger has of it, and what the transaction says.
pub struct Moved<'a> {
    pub by: &'a Id,
    pub token: &'a [u8; 24],
    pub sequence: u32,
    pub version: u32,
    /// The holder's key, the spending balance and the inbox, as the curve has them.
    pub old: [&'a [u8]; 3],
    pub issuer: &'a [u8],
    /// The holder's new key, and the balance under it and under the issuer's.
    pub key: &'a [u8],
    pub parts: [&'a [u8]; 2],
}

/// The proofs, as the node checks them.
pub trait Receipts: Sync {
    /// The account whose seed a proof is about; its seal is not checked.
    fn about(&self, proof: &[u8]) -> Option<Id>;
    /// Whether the proof holds, made so that `by`, with this transaction, may sign for `owner`.
    fn recovers(&self, owner: &Id, by: &Id, sequence: u32, proof: &[u8]) -> bool;
    /// Whether these are a key and two balances on the curve.
    fn on_curve(&self, old: &[&[u8]; 3]) -> bool;
    /// Whether the new key is the holder's own, and the new balance is the old one.
    fn moves(&self, moved: &Moved<'_>, proof: &[u8]) -> bool;
}

static RECEIPTS: OnceLock<&'static dyn Receipts> = OnceLock::new();

/// Give this crate the node's checks. The first ones stay.
pub fn set_receipts(r: &'static dyn Receipts) {
    let _ = RECEIPTS.set(r);
}

pub(super) fn receipts() -> Said<&'static dyn Receipts> {
    RECEIPTS.get().copied().ok_or(TxResult::Unsupported)
}

pub(super) const BAD_PROOF: TxResult = TxResult::Own("tecBAD_PROOF");
const NO_MASTER: u32 = 0x0010_0000;

fn proof(tx: &TxFields) -> Vec<u8> {
    tx.fields.get("ZKProof").and_then(|p| hex::decode(p.as_str()?).ok()).unwrap_or_default()
}

/// `authorityOf`: whether the account that the proof is about may sign for the owner, by the master key (true) or as the regular key.
fn by_master(owner: &Value, proven: &Id) -> Said<bool> {
    let master = account(owner, "Account") == Some(*proven);
    if master && flags(owner) & NO_MASTER == 0 {
        return Ok(true);
    }
    let other = TxResult::Own(if master { "tefMASTER_DISABLED" } else { "tefBAD_AUTH" });
    no(account(owner, "RegularKey") != Some(*proven), other).map(|_| false)
}

/// The owner's entry and what the proof is about, as both steps read them.
fn claimed(tx: &TxFields, sb: &Sandbox) -> Said<(Id, Value, bool)> {
    let owner = account(&tx.fields, "Owner").ok_or(TxResult::Malformed)?;
    let e = root(sb, &owner).ok_or(TxResult::NoTarget)?;
    let proven = receipts()?.about(&proof(tx)).ok_or(BAD_PROOF)?;
    let master = by_master(&e, &proven)?;
    Ok((owner, e, master))
}

pub(super) fn recover_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    // The sender's own key, for that is who may sign from now on: not a regular key, nor several.
    let key = tx.fields.get("SigningPubKey").and_then(|k| hex::decode(k.as_str()?).ok()).unwrap_or_default();
    no(xrpl_core::crypto::signing::public_key_to_account_id(&key) != tx.account, TxResult::Own("tefBAD_AUTH"))?;
    let (owner, ..) = claimed(tx, sb)?;
    no(!receipts()?.recovers(&owner, &tx.account, sequence(tx), &proof(tx)), BAD_PROOF)
}

pub(super) fn recover(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (owner, mut e, master) = claimed(tx, sb)?;
    e["RegularKey"] = tx.fields["Account"].clone();
    if master {
        e["Flags"] = json!(flags(&e) | NO_MASTER);
    }
    put_json(sb, keylet::account_root_key(&owner), &e);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::invariants::testkit::{put, state_with, tx};

    /// A stand-in: a proof is an account and a sequence, and holds when the sequence is the transaction's.
    struct Said;

    impl Receipts for Said {
        fn about(&self, proof: &[u8]) -> Option<Id> {
            proof.get(..20)?.try_into().ok()
        }
        fn recovers(&self, _: &Id, _: &Id, sequence: u32, proof: &[u8]) -> bool {
            proof[20..] == sequence.to_be_bytes()
        }
        fn on_curve(&self, _: &[&[u8]; 3]) -> bool {
            false
        }
        fn moves(&self, _: &Moved<'_>, _: &[u8]) -> bool {
            false
        }
    }

    const OWNER: Id = [0x11; 20];
    const OTHER: Id = [0x22; 20];

    /// What a QuantumRecover of `owner`'s says, with a proof about `about` for sequence `n`, and the owner's entry after it.
    fn says(owner: Value, about: &Id, n: u32, change: Value) -> (Result<(), TxResult>, Value) {
        set_receipts(&Said);
        let key = [0xF0; 40];
        let me = xrpl_core::crypto::signing::public_key_to_account_id(&key);
        let mut t = json!({"TransactionType": "QuantumRecover", "Account": hex::encode(me), "Owner": hex::encode(OWNER), "Fee": "200000", "Sequence": 10,
            "SigningPubKey": hex::encode(key), "ZKProof": hex::encode([&about[..], &n.to_be_bytes()].concat())});
        for (f, v) in change.as_object().unwrap() {
            t[f] = v.clone();
        }
        let mut st = state_with(&["QuantumSunset"]);
        put(&mut st, keylet::account_root_key(&OWNER), &owner);
        let mut sb = Sandbox::new(&st);
        let t = tx(t);
        let r = recover_preclaim(&t, &sb).and_then(|()| recover(&t, &mut sb));
        let after = root(&sb, &OWNER).unwrap();
        if r.is_ok() {
            assert_eq!(account(&after, "RegularKey"), Some(me));
        } else {
            assert_eq!(after, owner);
        }
        (r, after)
    }

    #[test]
    fn who_may_sign_moves_with_a_proof_of_the_seed() {
        let bare = json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(OWNER), "Flags": 0x20000, "Balance": "5"});
        let with = |f: u32, regular: &Id| {
            let mut e = bare.clone();
            e["Flags"] = json!(f);
            e["RegularKey"] = json!(hex::encode(regular));
            e
        };
        // By the master key: it is switched off, the other flags stay.
        let (r, after) = says(bare.clone(), &OWNER, 10, json!({}));
        assert_eq!((r, flags(&after)), (Ok(()), 0x20000 | NO_MASTER));
        // By the regular key: only that changes, whether the master key is off or not.
        for f in [0, NO_MASTER] {
            let (r, after) = says(with(f, &OTHER), &OTHER, 10, json!({}));
            assert_eq!((r, flags(&after)), (Ok(()), f));
        }
        // A master key that is off, but is the regular key too.
        assert_eq!(says(with(NO_MASTER, &OWNER), &OWNER, 10, json!({})).0, Ok(()));
        let no = |code| Err(TxResult::Own(code));
        assert_eq!(says(with(NO_MASTER, &OTHER), &OWNER, 10, json!({})).0, no("tefMASTER_DISABLED"));
        assert_eq!(says(bare.clone(), &OTHER, 10, json!({})).0, no("tefBAD_AUTH"));
        assert_eq!(says(bare.clone(), &OWNER, 11, json!({})).0, no("tecBAD_PROOF"));
        assert_eq!(says(bare.clone(), &OWNER, 10, json!({"ZKProof": "ABCD"})).0, no("tecBAD_PROOF"));
        assert_eq!(says(bare.clone(), &OWNER, 10, json!({"SigningPubKey": hex::encode([0xF1; 40])})).0, no("tefBAD_AUTH"));
        assert_eq!(says(bare.clone(), &OWNER, 10, json!({"Owner": hex::encode(OTHER)})).0, Err(TxResult::NoTarget));
        // A ticket stands for the sequence.
        assert_eq!(says(bare, &OWNER, 7, json!({"Sequence": 0, "TicketSequence": 7})).0, Ok(()));
    }
}
