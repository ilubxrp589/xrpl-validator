//! XRPLF's `WitnessSeparation` (feature `pq`; `xrplf/quantum` @36d57223e9): a closed ledger keeps each transaction
//! without its top-level signing fields, under the ID of the full transaction (`Ledger::rawTxInsert`,
//! `Ledger.cpp:581-612`). A post-quantum signature is large; this leaves it out of the ledger's history.
//!
//! What changes for a reader of closed ledgers: a stored transaction no longer hashes to its ID, so the ID has to come
//! with it (the leaf's key), and its signature can no longer be checked. What is still certain: the header commits to the
//! ID, the stored bytes and the metadata.
//!
//! These are the rule's functions, with no caller in the live engine: the amendment is on no public network, and
//! `docs/post-quantum/witness-separation-2026-12-22.md` lists what wiring it in takes.

use xrpl_ledger::shamap::tx_tree::{compute_stored_tx_tree_root, tx_id};

use crate::mempool::{sign, stobject};

pub const AMENDMENT: &str = "WitnessSeparation";

/// Whether a ledger is built under the rule: its **parent's** Amendments (IDs, upper-case hex) hold the amendment.
/// (A ledger is built under its parent's rules: `Application.cpp:2034-2040`, `LedgerDeltaAcquire.cpp:220-233`.)
pub fn enabled_by(parent_amendments: &[String]) -> bool {
    let id = crate::amendment_guard::amendment_id(AMENDMENT);
    parent_amendments.iter().any(|a| a.eq_ignore_ascii_case(&id))
}

/// The transaction as a ledger under the rule stores it: its own bytes less the top-level fields no signature covers
/// (`STObject::addWithoutSigningFields`; the profile's list, PQKeySignature included). `None`: not readable.
pub fn stored_form(tx_blob: &[u8]) -> Option<Vec<u8>> {
    Some(stobject::signed_fields(&stobject::fields(tx_blob)?, &sign::not_signing()))
}

/// Why a closed ledger's transactions are not what its header commits to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mismatch {
    /// They do not make the header's `transaction_hash`.
    Root,
    /// Without the rule: this stored transaction does not hash to its key.
    Id([u8; 32]),
    /// Under the rule: this stored transaction still has a signing field, or cannot be read.
    NotSeparated([u8; 32]),
}

/// Check a closed ledger's `(ID, stored transaction, metadata)` against its header's `transaction_hash`, under the rules
/// that built it.
pub fn check(separated: bool, transaction_hash: &[u8; 32], leaves: &[([u8; 32], Vec<u8>, Vec<u8>)]) -> Result<(), Mismatch> {
    for (id, tx, _) in leaves {
        if separated {
            if stored_form(tx).as_deref() != Some(&tx[..]) {
                return Err(Mismatch::NotSeparated(*id));
            }
        } else if tx_id(tx).0 != *id {
            return Err(Mismatch::Id(*id));
        }
    }
    if compute_stored_tx_tree_root(leaves).0 != *transaction_hash {
        return Err(Mismatch::Root);
    }
    Ok(())
}

/// Whether `full`, a signed transaction the engine holds, is the one a ledger stores as `(id, stored)`.
pub fn is_stored_as(separated: bool, full: &[u8], id: &[u8; 32], stored: &[u8]) -> bool {
    tx_id(full).0 == *id && if separated { stored_form(full).as_deref() == Some(stored) } else { full == stored }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    type Leaves = Vec<([u8; 32], Vec<u8>, Vec<u8>)>;

    /// Ledgers an xrpld of `xrplf/quantum` @683bd971f0 closed with the amendment on, and the signed transactions sent to
    /// it (the SDK's fixture; its `source` says how it was made).
    fn fixture() -> (Vec<([u8; 32], Leaves)>, Value) {
        let v: Value = serde_json::from_str(include_str!("../tests/vectors/witness_separation_683bd97.json")).unwrap();
        let hex_of = |x: &Value| hex::decode(x.as_str().unwrap()).unwrap();
        let ledgers = v["ledgers"].as_array().unwrap().iter().map(|l| {
            let l = &l["ledger"];
            let header = hex_of(&l["ledger_data"]);
            let leaves = l["transactions"].as_array().unwrap().iter()
                .map(|t| (hex_of(&t["hash"]).try_into().unwrap(), hex_of(&t["tx_blob"]), hex_of(&t["meta_blob"]))).collect();
            (header[44..76].try_into().unwrap(), leaves)
        }).collect();
        (ledgers, v["submitted"].clone())
    }

    #[test]
    fn real_ledgers_pass_under_the_rule_and_fail_without_it() {
        let (ledgers, submitted) = fixture();
        assert_eq!(ledgers.len(), 20);
        let mut found = 0;
        for (root, leaves) in &ledgers {
            assert_eq!(check(true, root, leaves), Ok(()));
            assert!(!leaves.is_empty() && matches!(check(false, root, leaves), Err(Mismatch::Id(_))));
            for (id, stored, _) in leaves {
                if let Some(full) = submitted[hex::encode_upper(id)].as_str() {
                    let full = hex::decode(full).unwrap();
                    assert!(is_stored_as(true, &full, id, stored), "{}", hex::encode_upper(id));
                    assert!(!is_stored_as(false, &full, id, stored));
                    assert!(full.len() > stored.len());
                    found += 1;
                }
            }
        }
        assert_eq!(found, submitted.as_object().unwrap().len(), "every signed transaction we hold was stored");
    }

    #[test]
    fn a_changed_ledger_is_refused() {
        let (ledgers, submitted) = fixture();
        let (root, leaves) = &ledgers[0];
        let mut other_id = leaves.clone();
        other_id[0].0[31] ^= 1;
        assert_eq!(check(true, root, &other_id), Err(Mismatch::Root));
        let mut other_meta = leaves.clone();
        *other_meta[0].2.last_mut().unwrap() ^= 1;
        assert_eq!(check(true, root, &other_meta), Err(Mismatch::Root));
        assert_eq!(check(true, root, &leaves[1..]), Err(Mismatch::Root));
        // A leaf that kept its signature is not a leaf of such a ledger.
        let (id, full) = submitted.as_object().unwrap().iter().next().unwrap();
        let id: [u8; 32] = hex::decode(id).unwrap().try_into().unwrap();
        let signed = vec![(id, hex::decode(full.as_str().unwrap()).unwrap(), vec![])];
        assert_eq!(check(true, root, &signed), Err(Mismatch::NotSeparated(id)));
    }

    #[test]
    fn the_parents_amendments_decide() {
        let id = "83902CE3DEB63188704CA216B1B9FE5B1BE8399C472D5B529BA81EF89532BE28".to_string();
        assert!(enabled_by(&["00".repeat(32), id.to_lowercase()]) && !enabled_by(&["00".repeat(32)]) && !enabled_by(&[]));
    }
}
