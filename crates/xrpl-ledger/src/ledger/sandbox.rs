//! Sandbox — transactional overlay view over a LedgerState.
//!
//! Allows tentative modifications without committing to the real state.
//! If a transaction succeeds, call `commit()` to apply changes.
//! If it fails, call `discard()` or just drop the sandbox.
//!
//! # DEAD CODE WARNING
//!
//! This module is **not called** by the live validator. Production transaction
//! application is delegated to rippled's C++ engine via FFI — see
//! `crates/xrpl-ffi/src/lib.rs` and `crates/xrpl-node/src/ffi_engine.rs`.
//!
//! This code is retained as a reference implementation / learning artifact.
//! Tests in this module prove the code works in isolation; they do NOT prove
//! the validator is correct.
//!
//! If you are adding a new amendment or tx type: add it to the FFI path,
//! not here. See `ffi/ARCHITECTURE.md` for the architectural decision record.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use xrpl_core::types::Hash256;

thread_local! {
    /// The base keys a transactor read or enumerated while the log was armed
    /// (`None` = off, the production default). The differential fuzzer arms
    /// it around our leg so a bundle's `pre` carries every object OUR walk
    /// consulted, not only libxrpl's reads — a bundle that lacks the book
    /// pages we step replays a different, narrower walk (fuzz #85 off
    /// 107009438: 64 mutations live, 4 from the bundle).
    static READ_LOG: RefCell<Option<HashSet<Hash256>>> = const { RefCell::new(None) };
}

/// Arm the read log for this thread (clears any earlier keys).
pub fn read_log_begin() {
    READ_LOG.with(|l| *l.borrow_mut() = Some(HashSet::new()));
}

/// Disarm the read log and hand back the keys it saw, sorted.
pub fn read_log_take() -> Vec<Hash256> {
    let mut v: Vec<Hash256> =
        READ_LOG.with(|l| l.borrow_mut().take()).map(|s| s.into_iter().collect()).unwrap_or_default();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

#[inline]
fn read_log_note(key: &Hash256) {
    READ_LOG.with(|l| {
        if let Some(set) = l.borrow_mut().as_mut() {
            set.insert(*key);
        }
    });
}

use super::state::LedgerState;
use crate::LedgerError;

/// What happened to a ledger object in this sandbox.
#[derive(Debug, Clone)]
pub enum SandboxEntry {
    /// New object created in this sandbox.
    Created(Vec<u8>),
    /// Existing object modified.
    Modified(Vec<u8>),
    /// Existing object deleted.
    Deleted,
}

/// A transactional overlay over a LedgerState.
///
/// Reads fall through to the base state if not modified.
/// Writes are buffered until `commit()` is called.
/// Reserved key for `aux_get`/`aux_set` (finding 165); no ledger object hashes to it.
pub const AUX_KEY: Hash256 = Hash256([0xFF; 32]);

/// A finished sandbox, as a transaction's metadata needs it (independence task 2.2).
#[derive(Debug, Default)]
pub struct SandboxChanges {
    /// What [`Sandbox::into_modifications`] returns.
    pub mods: HashMap<Hash256, SandboxEntry>,
    /// Each deleted object's content at its deletion, for the keys whose final entry is a deletion.
    pub deleted_final: HashMap<Hash256, Vec<u8>>,
    /// Keys the transactor wrote back unchanged (finding 335 drops them from `mods`). rippled still holds
    /// them in its table, which decides whether a threadOwners root gets FinalFields.
    pub unchanged: HashSet<Hash256>,
}

pub struct Sandbox<'a> {
    base: &'a LedgerState,
    modifications: HashMap<Hash256, SandboxEntry>,
    /// Independence task 2.2: each deleted object's content as this sandbox saw it at the moment of its
    /// deletion. rippled's DeletedNode FinalFields come from that version, not from the base: an offer
    /// consumed and then deleted shows the consumed amounts. Kept beside the modifications rather than
    /// inside `SandboxEntry::Deleted`, so snapshots stay as they are; the last deletion of a key wins.
    deleted_final: HashMap<Hash256, Vec<u8>>,
    /// Keys deleted since the last [`Self::erased_begin`], for a Batch inner's record: a key erased and then
    /// written again is a FRESH object to rippled (ApplyStateTable::insert over an erased item), and the
    /// modifications alone cannot show that. `restore_snapshot` drops the keys whose entry it changes, so a
    /// deletion a rollback undid is not reported.
    erased: Vec<Hash256>,
    /// Keys written since the last [`Self::erased_begin`], for a Batch inner's record: rippled's table for the
    /// inner holds an object it `update()`d as modified whatever the content, and the modifications cannot show
    /// a write of the very bytes an earlier inner left (Step 2 receipt #109310996). A rollback to a marked
    /// snapshot ([`Self::restore_snapshot_at`]) undoes exactly the writes logged since; an unmarked one
    /// ([`Self::restore_snapshot`]) cannot tell which writes it undoes and empties the log, so the log never
    /// names a write that was rolled back (the record then reads the entries alone, as it did before the log).
    written: Vec<Hash256>,
}

/// Where a sandbox's logs of deletions and writes stand ([`Sandbox::log_mark`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogMark {
    erased: usize,
    written: usize,
}

impl<'a> Sandbox<'a> {
    /// Create a new sandbox over the given ledger state.
    pub fn new(base: &'a LedgerState) -> Self {
        Self {
            base,
            modifications: HashMap::new(),
            deleted_final: HashMap::new(),
            erased: Vec::new(),
            written: Vec::new(),
        }
    }

    /// Keys beginning with `prefix` as visible through this sandbox: base
    /// state keys plus keys written here, minus deletions. Sorted ascending.
    pub fn keys_with_prefix(&self, prefix: &[u8]) -> Vec<Hash256> {
        let mut keys = self.base.state_map.keys_with_prefix(prefix);
        for (k, e) in &self.modifications {
            if *k == AUX_KEY {
                continue;
            }
            if k.0.len() >= prefix.len() && &k.0[..prefix.len()] == prefix {
                if !matches!(e, SandboxEntry::Deleted) {
                    keys.push(*k);
                }
            }
        }
        keys.sort_by(|a, b| a.0.cmp(&b.0));
        keys.dedup();
        keys.retain(|k| !matches!(self.modifications.get(k), Some(SandboxEntry::Deleted)));
        for k in &keys {
            read_log_note(k);
        }
        keys
    }

    /// `ReadView::succ(after, before)`: the first key as visible through this sandbox that is above `after` and below `before`.
    pub fn succ(&self, after: &Hash256, before: &Hash256) -> Option<Hash256> {
        let gone = |k: &Hash256| matches!(self.modifications.get(k), Some(SandboxEntry::Deleted));
        let mut below = self.base.state_map.succ(after).filter(|k| k.0 < before.0);
        while let Some(k) = below.filter(gone) {
            below = self.base.state_map.succ(&k).filter(|k| k.0 < before.0);
        }
        let own = self.modifications.iter().filter(|(k, e)| **k != AUX_KEY && k.0 > after.0 && k.0 < before.0 && !matches!(e, SandboxEntry::Deleted));
        let found = own.map(|(k, _)| *k).chain(below).min_by_key(|k| k.0);
        if let Some(k) = &found {
            read_log_note(k);
        }
        found
    }

    /// Read an object by key. Checks modifications first, then falls through to base.
    /// Returns `None` if the object doesn't exist or was deleted.
    pub fn read(&self, key: &Hash256) -> Option<Vec<u8>> {
        match self.modifications.get(key) {
            Some(SandboxEntry::Created(data)) | Some(SandboxEntry::Modified(data)) => {
                Some(data.clone())
            }
            Some(SandboxEntry::Deleted) => None,
            None => self.read_base(key),
        }
    }

    /// The base ledger's entry, ignoring this sandbox's modifications: the "before" image of a key a snapshot
    /// does not hold. Decoded like every other read (`LedgerState::read_json`): state_replay keeps its leaves
    /// binary behind a `leaf_decoder`, and a raw `state_map.lookup` hands back bytes no JSON reader can parse
    /// (finding 395's class; `PaymentSandbox::af_read` and `settle_expired` read the base raw until p350/audits).
    pub fn read_base(&self, key: &Hash256) -> Option<Vec<u8>> {
        let r = self.base.read_json(key);
        if r.is_some() {
            read_log_note(key);
        }
        r
    }

    /// Write an object. If it exists in base, records as Modified; otherwise Created.
    pub fn write(&mut self, key: Hash256, data: Vec<u8>) {
        let entry = if self.base.state_map.lookup(&key).is_some() {
            // Check if we already created it in this sandbox
            match self.modifications.get(&key) {
                Some(SandboxEntry::Created(_)) => SandboxEntry::Created(data),
                _ => SandboxEntry::Modified(data),
            }
        } else {
            // Not in base — check if we previously created it in this sandbox
            match self.modifications.get(&key) {
                Some(SandboxEntry::Created(_)) => SandboxEntry::Created(data),
                Some(SandboxEntry::Modified(_)) => SandboxEntry::Modified(data),
                _ => SandboxEntry::Created(data),
            }
        };
        self.modifications.insert(key, entry);
        self.written.push(key);
    }

    /// Mark an object as deleted.
    /// Drop any modification recorded for `key`, reverting reads to the base
    /// state — for in-flight intermediates that must leave no trace.
    pub fn forget(&mut self, key: &Hash256) {
        self.modifications.remove(key);
    }

    pub fn delete(&mut self, key: Hash256) {
        // An entry CREATED in this same apply and then deleted nets to
        // nothing — rippled's meta never carries a create-then-delete node
        // (e.g. an intermediate trust line auto-created and fully consumed in
        // one payment strand). Only a base-existing entry yields a Deleted.
        if matches!(self.modifications.get(&key), Some(SandboxEntry::Created(_)))
            && self.base.state_map.lookup(&key).is_none()
        {
            // Still its content at the deletion: a Batch shares one sandbox across its inners, and an object an
            // earlier inner created is, to the inner deleting it, a DeletedNode with these FinalFields (mainnet
            // #107646681 361A074C: a Payment inner deleting the line a TrustSet inner made, Balance 0; we wrote the
            // created version's). A single transaction's `into_changes` drops it, as the key has no modification.
            if let Some(SandboxEntry::Created(last)) = self.modifications.remove(&key) {
                self.deleted_final.insert(key, last);
                self.erased.push(key);
            }
        } else {
            // Read without the read log: the delete is not a read of the transactor's.
            let last = match self.modifications.get(&key) {
                Some(SandboxEntry::Created(d)) | Some(SandboxEntry::Modified(d)) => Some(d.clone()),
                Some(SandboxEntry::Deleted) => None,
                None => self.base.read_json(&key),
            };
            if let Some(last) = last {
                self.deleted_final.insert(key, last);
                self.erased.push(key);
            }
            self.modifications.insert(key, SandboxEntry::Deleted);
        }
    }

    /// The content `key` had when this sandbox last deleted it (independence task 2.2).
    pub fn deleted_content(&self, key: &Hash256) -> Option<&[u8]> {
        self.deleted_final.get(key).map(Vec::as_slice)
    }

    /// Check if a key exists (in modifications or base, and not deleted).
    pub fn exists(&self, key: &Hash256) -> bool {
        match self.modifications.get(key) {
            Some(SandboxEntry::Created(_)) | Some(SandboxEntry::Modified(_)) => true,
            Some(SandboxEntry::Deleted) => false,
            None => self.base.state_map.lookup(key).is_some(),
        }
    }

    /// Take a snapshot of the current modifications (for partial rollback).
    ///
    /// Returns a clone of the modifications map at this point in time.
    /// Use `restore_snapshot` to revert to this state.
    pub fn snapshot(&self) -> HashMap<Hash256, SandboxEntry> {
        self.modifications.clone()
    }

    /// Restore modifications to a previously-saved snapshot.
    ///
    /// Any modifications made after the snapshot was taken are discarded.
    pub fn restore_snapshot(&mut self, snapshot: HashMap<Hash256, SandboxEntry>) {
        // A logged deletion is kept only where the rollback leaves the key's entry as it is: where the entry
        // changes, the deletion may be among what is undone (or the object was touched after it), and the
        // record then falls back to reading the object as modified in place.
        let same = |a: Option<&SandboxEntry>, b: Option<&SandboxEntry>| match (a, b) {
            (None, None) | (Some(SandboxEntry::Deleted), Some(SandboxEntry::Deleted)) => true,
            (Some(SandboxEntry::Created(x)), Some(SandboxEntry::Created(y)))
            | (Some(SandboxEntry::Modified(x)), Some(SandboxEntry::Modified(y))) => x == y,
            _ => false,
        };
        let now = &self.modifications;
        self.erased.retain(|k| same(now.get(k), snapshot.get(k)));
        self.written.clear();
        self.modifications = snapshot;
    }

    /// Where the logs of deletions and writes stand: taken beside a [`Self::snapshot`], for
    /// [`Self::restore_snapshot_at`].
    pub fn log_mark(&self) -> LogMark {
        LogMark { erased: self.erased.len(), written: self.written.len() }
    }

    /// [`Self::restore_snapshot`] for a snapshot taken when the logs stood at `mark` ([`Self::log_mark`]):
    /// exactly the deletions and writes logged since are undone, and every earlier one stands.
    /// Without the mark the rollback can only compare entries, and it dropped an EARLIER deletion's note when the
    /// rolled-back part had written the same key again: Step 2 receipt #109310618 (Batch 464BFBDF4FBB), where a
    /// payment's kept round deleted the line 517C8E57 and made it again, and its next round wrote the line and
    /// was discarded. The inner's record then left the line out (rippled: a ModifiedNode with FinalFields and no
    /// threading, ApplyStateTable.cpp:152 `*curNode == *origNode` is false for the fresh SLE), and the line kept
    /// the first inner's PreviousTxnID in our state.
    pub fn restore_snapshot_at(&mut self, snapshot: HashMap<Hash256, SandboxEntry>, mark: LogMark) {
        self.erased.truncate(mark.erased);
        self.written.truncate(mark.written);
        self.modifications = snapshot;
    }

    /// Start new logs of deletions and writes (a Batch calls it before each inner).
    pub fn erased_begin(&mut self) {
        self.erased.clear();
        self.written.clear();
    }

    /// The keys written since [`Self::erased_begin`] that hold an object: what a Batch inner wrote, a write of
    /// the bytes the key already held included.
    pub fn written(&self) -> HashSet<Hash256> {
        self.written
            .iter()
            .filter(|k| **k != AUX_KEY && matches!(self.modifications.get(*k), Some(SandboxEntry::Created(_)) | Some(SandboxEntry::Modified(_))))
            .copied()
            .collect()
    }

    /// The keys deleted since [`Self::erased_begin`] that hold an object again: erased, then written anew.
    pub fn recreated(&self) -> HashSet<Hash256> {
        self.erased
            .iter()
            .filter(|k| matches!(self.modifications.get(*k), Some(SandboxEntry::Created(_)) | Some(SandboxEntry::Modified(_))))
            .copied()
            .collect()
    }

    /// Extract all modifications, consuming the sandbox.
    /// This drops the borrow on base so the caller can then mutate the state.
    pub fn into_modifications(self) -> HashMap<Hash256, SandboxEntry> {
        self.into_changes().mods
    }

    /// [`Self::into_modifications`], plus what a transaction's metadata also needs (independence task 2.2).
    pub fn into_changes(self) -> SandboxChanges {
        let Sandbox { base, modifications, mut deleted_final, .. } = self;
        let (mods, unchanged) = Self::changed_only(base, modifications);
        deleted_final.retain(|k, _| matches!(mods.get(k), Some(SandboxEntry::Deleted)));
        SandboxChanges { mods, deleted_final, unchanged }
    }

    fn changed_only(
        base: &LedgerState,
        modifications: HashMap<Hash256, SandboxEntry>,
    ) -> (HashMap<Hash256, SandboxEntry>, HashSet<Hash256>) {
        let mut m = modifications;
        let mut unchanged = HashSet::new();
        m.remove(&AUX_KEY);
        // Finding 335: rippled's ApplyStateTable emits a modified node only
        // when `*curNode != *origNode` (ApplyStateTable.cpp:155) — a
        // transactor that writes an object back unchanged has changed
        // nothing. Testnet 20863999 0DF65AD75341 re-filed the same credential
        // list on its domain: libxrpl's set had the root alone, ours the root
        // and the domain. The comparison is `threading::semantically_equal`,
        // the one the stamp already applies.
        m.retain(|k, e| match e {
            SandboxEntry::Modified(b) => match base.read_json(k) {
                Some(pre) if super::threading::semantically_equal(&pre, b) => {
                    unchanged.insert(*k);
                    false
                }
                _ => true,
            },
            _ => true,
        });
        (m, unchanged)
    }

    /// Finding 165 — transaction-scoped bookkeeping that must roll back with
    /// the sandbox (rippled keeps its deferred-credits table inside the
    /// PaymentSandbox for the same reason). Stored under a reserved key so
    /// every `snapshot`/`restore_snapshot` carries it; never a ledger object.
    pub fn aux_get(&self) -> Option<Vec<u8>> {
        match self.modifications.get(&AUX_KEY) {
            Some(SandboxEntry::Modified(d)) | Some(SandboxEntry::Created(d)) => Some(d.clone()),
            _ => None,
        }
    }

    pub fn aux_set(&mut self, data: Vec<u8>) {
        self.modifications.insert(AUX_KEY, SandboxEntry::Modified(data));
    }

    /// Drop the aux slot, leaving every ledger key untouched.
    ///
    /// The table is TRANSACTION-scoped (rippled keeps its deferred-credits
    /// table in the PaymentSandbox, which lives for one transaction), but a
    /// `Batch` applies several transactions on ONE sandbox: rippled gives each
    /// inner a fresh per-tx view, so an inner must never read the previous
    /// inner's deferred credits. `tx::batch::do_apply` calls this before each
    /// inner. Without it the second inner's `deferred_cap` reads the FIRST
    /// inner's "original holding" for a party and caps it there — an account
    /// paid by inner 1 could not spend that credit in inner 2.
    pub fn aux_clear(&mut self) {
        self.modifications.remove(&AUX_KEY);
    }

    /// Discard all modifications (no-op, just consumes self).
    pub fn discard(self) {
        // Modifications are dropped
    }

    /// Get an iterator over all modifications (for metadata generation).
    pub fn modifications(&self) -> &HashMap<Hash256, SandboxEntry> {
        &self.modifications
    }

    /// Number of modifications in this sandbox.
    pub fn modification_count(&self) -> usize {
        self.modifications.len()
    }

    /// Access the base ledger state (read-only).
    pub fn base(&self) -> &LedgerState {
        self.base
    }

    /// [`Self::base`] for as long as the ledger lives, not the sandbox (a view built over the same base and kept
    /// beside this sandbox, `PaymentSandbox::af_sandbox`).
    pub fn base_ref(&self) -> &'a LedgerState {
        self.base
    }
}

/// Apply sandbox modifications to a LedgerState's SHAMap.
/// Call this after `sandbox.into_modifications()` to commit changes.
pub fn apply_modifications(
    state: &mut LedgerState,
    mods: HashMap<Hash256, SandboxEntry>,
) -> Result<(), LedgerError> {
    for (key, entry) in mods {
        match entry {
            SandboxEntry::Created(data) | SandboxEntry::Modified(data) => {
                state.state_map.insert(key, data)?;
            }
            SandboxEntry::Deleted => {
                state.state_map.delete(&key)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;

    fn test_state() -> LedgerState {
        let header = LedgerHeader {
            sequence: 1,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 10,
            close_time_resolution: 10,
            close_flags: 0,
        };
        LedgerState::new_unverified(header)
    }

    fn key(n: u8) -> Hash256 {
        let mut h = [0u8; 32];
        h[0] = n;
        Hash256(h)
    }

    #[test]
    fn read_through_to_base() {
        let mut state = test_state();
        let k = key(1);
        state.state_map.insert(k, vec![0xAA, 0xBB]).unwrap();

        let sandbox = Sandbox::new(&state);
        assert_eq!(sandbox.read(&k), Some(vec![0xAA, 0xBB]));
    }

    #[test]
    fn read_nonexistent_returns_none() {
        let state = test_state();
        let sandbox = Sandbox::new(&state);
        assert_eq!(sandbox.read(&key(99)), None);
    }

    #[test]
    fn write_overrides_base() {
        let mut state = test_state();
        let k = key(1);
        state.state_map.insert(k, vec![0xAA]).unwrap();

        let mut sandbox = Sandbox::new(&state);
        sandbox.write(k, vec![0xBB]);
        assert_eq!(sandbox.read(&k), Some(vec![0xBB]));

        // Base is untouched
        assert_eq!(state.state_map.lookup(&k), Some([0xAA].as_slice()));
    }

    #[test]
    fn delete_hides_base_entry() {
        let mut state = test_state();
        let k = key(1);
        state.state_map.insert(k, vec![0xAA]).unwrap();

        let mut sandbox = Sandbox::new(&state);
        sandbox.delete(k);
        assert_eq!(sandbox.read(&k), None);
        assert!(!sandbox.exists(&k));

        // Base still has it
        assert!(state.state_map.lookup(&k).is_some());
    }

    #[test]
    fn a_deleted_object_keeps_its_content_at_the_deletion() {
        // Independence task 2.2: a DeletedNode's FinalFields come from the object as the transaction last
        // left it, so a modify-then-delete keeps the modified bytes, and a plain delete the base bytes.
        let mut state = test_state();
        let (kept, changed, fresh) = (key(1), key(2), key(3));
        state.state_map.insert(kept, br#"{"v":1}"#.to_vec()).unwrap();
        state.state_map.insert(changed, br#"{"v":2}"#.to_vec()).unwrap();
        let mut sb = Sandbox::new(&state);
        sb.delete(kept);
        sb.write(changed, br#"{"v":20}"#.to_vec());
        sb.delete(changed);
        sb.write(fresh, br#"{"v":3}"#.to_vec());
        sb.delete(fresh); // created and deleted in one apply: nothing at all
        let SandboxChanges { mods: m, deleted_final: finals, .. } = sb.into_changes();
        assert!(matches!(m.get(&kept), Some(SandboxEntry::Deleted)));
        assert!(m.get(&fresh).is_none());
        assert_eq!(finals.get(&kept).map(Vec::as_slice), Some(&br#"{"v":1}"#[..]));
        assert_eq!(finals.get(&changed).map(Vec::as_slice), Some(&br#"{"v":20}"#[..]));
        assert_eq!(finals.len(), 2);
    }

    #[test]
    fn an_object_created_then_deleted_keeps_its_content_for_a_batch_view() {
        // A Batch's inners share one sandbox: inner 1 creates the line, inner 2 deletes it, and inner 2's
        // DeletedNode needs the line as inner 2 left it (mainnet #107646681 361A074C). The transaction's own
        // changes still carry nothing for it.
        let state = test_state();
        let fresh = key(3);
        let mut sb = Sandbox::new(&state);
        sb.write(fresh, br#"{"v":3}"#.to_vec());
        sb.write(fresh, br#"{"v":0}"#.to_vec());
        sb.delete(fresh);
        assert_eq!(sb.deleted_content(&fresh), Some(&br#"{"v":0}"#[..]));
        let SandboxChanges { mods: m, deleted_final: finals, .. } = sb.into_changes();
        assert!(m.get(&fresh).is_none());
        assert!(finals.is_empty());
    }

    #[test]
    fn a_key_erased_and_written_again_is_reported_as_recreated() {
        // Step 2 receipt #108499447: a Batch inner emptied an owner directory root an earlier inner had
        // created (erase) and filled it again (insert).
        let mut state = test_state();
        let (in_base, made_here, only_deleted, in_place) = (key(1), key(2), key(3), key(4));
        for k in [in_base, only_deleted, in_place] {
            state.state_map.insert(k, br#"{"v":1}"#.to_vec()).unwrap();
        }
        let mut sb = Sandbox::new(&state);
        sb.write(made_here, br#"{"v":2}"#.to_vec());
        sb.delete(in_base); // before the log starts: an earlier inner's
        sb.write(in_base, br#"{"v":9}"#.to_vec());
        sb.erased_begin();
        assert!(sb.recreated().is_empty());
        sb.delete(in_base);
        sb.write(in_base, br#"{"v":10}"#.to_vec());
        sb.delete(made_here);
        sb.write(made_here, br#"{"v":20}"#.to_vec());
        sb.delete(only_deleted);
        sb.write(in_place, br#"{"v":40}"#.to_vec());
        assert_eq!(sb.recreated(), HashSet::from([in_base, made_here]));
        sb.erased_begin();
        assert!(sb.recreated().is_empty(), "the next inner starts clean");
    }

    #[test]
    fn a_deletion_a_rollback_undid_is_not_reported_as_recreated() {
        let state = test_state();
        let k = key(2);
        let mut sb = Sandbox::new(&state);
        sb.write(k, br#"{"v":2}"#.to_vec());
        sb.erased_begin();
        let snap = sb.snapshot();
        sb.delete(k);
        sb.write(k, br#"{"v":3}"#.to_vec());
        sb.restore_snapshot(snap); // the attempt is rolled back
        sb.write(k, br#"{"v":4}"#.to_vec()); // then the object is modified in place
        assert!(sb.recreated().is_empty());
        // A rollback that leaves the key alone keeps the report.
        sb.delete(k);
        sb.write(k, br#"{"v":5}"#.to_vec());
        let snap = sb.snapshot();
        sb.write(key(7), br#"{"v":7}"#.to_vec());
        sb.restore_snapshot(snap);
        assert_eq!(sb.recreated(), HashSet::from([k]));
    }

    /// The case receipt #109310618's fix must leave alone: a PLAIN transaction (no Batch) that erases a line and
    /// makes it again with the same content. Its fresh copy carries no threading, so it differs from the ledger's
    /// threaded one and stays among the changes (rippled: a ModifiedNode with FinalFields and no PreviousTxnID),
    /// whether or not a rollback ran in between.
    #[test]
    fn a_plain_transaction_that_makes_a_line_again_unchanged_still_changes_it() {
        let mut state = test_state();
        let line = key(1);
        state.state_map.insert(line, br#"{"LedgerEntryType":"RippleState","Flags":0,"PreviousTxnID":"AA","PreviousTxnLgrSeq":1}"#.to_vec()).unwrap();
        let fresh = br#"{"LedgerEntryType":"RippleState","Flags":0}"#.to_vec();
        let mut sb = Sandbox::new(&state);
        sb.delete(line);
        sb.write(line, fresh.clone());
        let snap = sb.snapshot();
        sb.write(line, br#"{"LedgerEntryType":"RippleState","Flags":1}"#.to_vec());
        sb.restore_snapshot(snap); // a round that was thrown away
        let SandboxChanges { mods: m, deleted_final: finals, unchanged } = sb.into_changes();
        assert!(matches!(m.get(&line), Some(SandboxEntry::Modified(b)) if *b == fresh));
        assert!(finals.is_empty() && unchanged.is_empty());
    }

    /// Step 2 receipt #109310996: the log of an inner's writes names a write of the same bytes, and follows
    /// rollbacks: a marked one undoes the writes made since, an unmarked one empties the log.
    #[test]
    fn the_write_log_names_what_was_written_and_follows_rollbacks() {
        let mut state = test_state();
        let (same, rolled_back, deleted, earlier) = (key(1), key(2), key(3), key(4));
        for k in [same, rolled_back, deleted, earlier] {
            state.state_map.insert(k, br#"{"v":1}"#.to_vec()).unwrap();
        }
        let mut sb = Sandbox::new(&state);
        sb.write(earlier, br#"{"v":1}"#.to_vec()); // an earlier inner's
        sb.write(same, br#"{"v":1}"#.to_vec());
        sb.erased_begin();
        assert!(sb.written().is_empty());
        sb.write(same, br#"{"v":1}"#.to_vec()); // the very bytes the entry holds
        sb.write(deleted, br#"{"v":2}"#.to_vec());
        sb.delete(deleted);
        let (snap, mark) = (sb.snapshot(), sb.log_mark());
        sb.write(rolled_back, br#"{"v":1}"#.to_vec());
        sb.restore_snapshot_at(snap, mark);
        assert_eq!(sb.written(), HashSet::from([same]));
        let snap = sb.snapshot();
        sb.restore_snapshot(snap);
        assert!(sb.written().is_empty(), "an unmarked rollback cannot tell which writes it undid");
    }

    #[test]
    fn a_deletion_undone_by_a_snapshot_leaves_no_final() {
        let mut state = test_state();
        let k = key(1);
        state.state_map.insert(k, br#"{"v":1}"#.to_vec()).unwrap();
        let mut sb = Sandbox::new(&state);
        let snap = sb.snapshot();
        sb.delete(k);
        sb.restore_snapshot(snap);
        let SandboxChanges { mods: m, deleted_final: finals, .. } = sb.into_changes();
        assert!(m.is_empty());
        assert!(finals.is_empty(), "the key is not deleted, so it has no final content");
    }

    #[test]
    fn an_unchanged_write_back_is_reported_beside_the_changes() {
        let mut state = test_state();
        let (same, other) = (key(1), key(2));
        state.state_map.insert(same, br#"{"v":1}"#.to_vec()).unwrap();
        state.state_map.insert(other, br#"{"v":2}"#.to_vec()).unwrap();
        let mut sb = Sandbox::new(&state);
        sb.write(same, br#"{"v":1}"#.to_vec());
        sb.write(other, br#"{"v":3}"#.to_vec());
        let c = sb.into_changes();
        assert!(!c.mods.contains_key(&same) && c.mods.contains_key(&other));
        assert_eq!(c.unchanged.into_iter().collect::<Vec<_>>(), vec![same]);
    }

    #[test]
    fn commit_applies_changes() {
        let mut state = test_state();
        let k1 = key(1);
        let k2 = key(2);
        let k3 = key(3);
        state.state_map.insert(k1, vec![0x01]).unwrap();
        state.state_map.insert(k3, vec![0x03]).unwrap();

        let mods = {
            let mut sandbox = Sandbox::new(&state);
            sandbox.write(k1, vec![0xFF]); // modify
            sandbox.write(k2, vec![0x02]); // create
            sandbox.delete(k3);            // delete
            sandbox.into_modifications()
        };
        // Sandbox dropped — state is no longer borrowed
        apply_modifications(&mut state, mods).unwrap();

        assert_eq!(state.state_map.lookup(&k1), Some([0xFF].as_slice()));
        assert_eq!(state.state_map.lookup(&k2), Some([0x02].as_slice()));
        assert_eq!(state.state_map.lookup(&k3), None);
    }

    #[test]
    fn discard_loses_changes() {
        let mut state = test_state();
        let k = key(1);
        state.state_map.insert(k, vec![0xAA]).unwrap();

        let mut sandbox = Sandbox::new(&state);
        sandbox.write(k, vec![0xFF]);
        sandbox.discard();

        // State unchanged
        assert_eq!(state.state_map.lookup(&k), Some([0xAA].as_slice()));
    }

    #[test]
    fn exists_checks_correctly() {
        let mut state = test_state();
        let k1 = key(1);
        state.state_map.insert(k1, vec![0x01]).unwrap();

        let mut sandbox = Sandbox::new(&state);
        assert!(sandbox.exists(&k1));
        assert!(!sandbox.exists(&key(99)));

        // Create new
        let k2 = key(2);
        sandbox.write(k2, vec![0x02]);
        assert!(sandbox.exists(&k2));

        // Delete existing
        sandbox.delete(k1);
        assert!(!sandbox.exists(&k1));
    }

    #[test]
    fn modification_count() {
        let state = test_state();
        let mut sandbox = Sandbox::new(&state);
        assert_eq!(sandbox.modification_count(), 0);

        sandbox.write(key(1), vec![0x01]);
        sandbox.write(key(2), vec![0x02]);
        sandbox.delete(key(3));
        assert_eq!(sandbox.modification_count(), 3);
    }

    /// `aux_clear` drops the aux slot and nothing else — the per-inner reset a
    /// `Batch` needs so each inner starts with an empty deferred-credits table.
    #[test]
    fn aux_clear_drops_only_the_aux_slot() {
        let state = test_state();
        let mut sandbox = Sandbox::new(&state);
        sandbox.write(key(1), vec![0x01]);
        sandbox.aux_set(vec![0xAA, 0xBB]);
        assert_eq!(sandbox.aux_get(), Some(vec![0xAA, 0xBB]));
        assert_eq!(sandbox.modification_count(), 2);

        sandbox.aux_clear();
        assert_eq!(sandbox.aux_get(), None);
        assert_eq!(sandbox.modification_count(), 1, "the ledger key survives");
        assert_eq!(sandbox.read(&key(1)), Some(vec![0x01]));

        // Idempotent: clearing an already-empty slot is a no-op.
        sandbox.aux_clear();
        assert_eq!(sandbox.modification_count(), 1);
    }
}

#[cfg(test)]
mod unchanged_write_tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::state::LedgerState;

    #[test]
    fn a_write_back_equal_to_the_base_is_not_a_modification() {
        let header = LedgerHeader {
            sequence: 1,
            total_coins: 0,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 0,
            close_time_resolution: 10,
            close_flags: 0,
        };
        let mut state = LedgerState::new_unverified(header);
        let k = Hash256([7; 32]);
        let obj = br#"{"LedgerEntryType":"PermissionedDomain","Owner":"08F93A124EDA9FA269D6BD7557873350B7522ABC","PreviousTxnID":"AABBCCDD","PreviousTxnLgrSeq":1}"#;
        let _ = state.state_map.insert(k, obj.to_vec());
        let mut sb = Sandbox::new(&state);
        sb.write(k, br#"{"LedgerEntryType":"PermissionedDomain","Owner":"08f93a124eda9fa269d6bd7557873350b7522abc","PreviousTxnID":"aabbccdd","PreviousTxnLgrSeq":1}"#.to_vec());
        assert!(sb.into_modifications().is_empty(), "an unchanged write-back is dropped");
        let mut sb2 = Sandbox::new(&state);
        sb2.write(k, br#"{"LedgerEntryType":"PermissionedDomain","Owner":"08F93A124EDA9FA269D6BD7557873350B7522ABC","PreviousTxnID":"AABBCCDD","PreviousTxnLgrSeq":1,"Data":"00"}"#.to_vec());
        assert_eq!(sb2.into_modifications().len(), 1, "a real change survives");
    }
}
