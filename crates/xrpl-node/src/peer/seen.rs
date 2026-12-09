//! The live node's duplicate filter for peer messages: a message heard from several peers is handled once.
//!
//! xrpld suppresses a message by its hash (`HashRouter`) so that a copy from a second peer is not handled again. It
//! does not suppress every message, though: a validation whose validator reference (`F2`) named no key is parsed again
//! when a copy arrives, because its manifest may have arrived since (`xrplf/quantum` @ab28517, commit a5c67f8:
//! `HashRouterFlags::UNRESOLVED`, `PeerImp.cpp:3239`, `:3252`, `:3343`), and a proposal is checked before its suppression
//! at all. Until 2026-12-09 `live_viewer` remembered every message for up to 30 s before looking at it, so a
//! validation that came a moment before its validator's manifest was never counted: its copies from other peers,
//! which would have resolved, were dropped as duplicates. The caller now hands back a message xrpld would parse again
//! ([`SeenMessages::parse_again`]; which ones: [`crate::consensus::sig_verify::ValidationCheck::copy_parsed_again`] and
//! [`crate::consensus::sig_verify::proposal_copy_parsed_again`]).

use dashmap::DashMap;

use super::message::PeerMessage;
use crate::consensus::sig_verify::{self, SigOutcome, ValidationCheck};

/// The keys of the messages handled since the last [`SeenMessages::clear`].
#[derive(Debug, Default)]
pub struct SeenMessages {
    seen: DashMap<u64, ()>,
}

impl SeenMessages {
    pub fn new() -> Self {
        Self::default()
    }

    /// A message's key: a hash of its protobuf bytes, so byte-identical copies share it.
    pub fn key(msg: &PeerMessage) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        msg.encode_to_vec().hash(&mut h);
        h.finish()
    }

    /// True the first time a key is offered (and again after [`Self::parse_again`] or [`Self::clear`]); false for a
    /// copy, which the caller skips. One atomic insert, so two peers' copies arriving together cannot both be first.
    pub fn first_copy(&self, key: u64) -> bool {
        self.seen.insert(key, ()).is_none()
    }

    /// Forget a message that was handled without being checked, so that its next copy is handled again: xrpld's
    /// `UNRESOLVED` flag, or a message it drops before its suppression step.
    pub fn parse_again(&self, key: u64) {
        self.seen.remove(&key);
    }

    /// A validation that passed [`Self::first_copy`]: checked ([`sig_verify::check_validation_blob`]), and handed back
    /// when xrpld would parse a later copy of it again ([`ValidationCheck::copy_parsed_again`]).
    pub fn check_validation(&self, key: u64, blob: &[u8]) -> ValidationCheck {
        let check = sig_verify::check_validation_blob(blob);
        if check.copy_parsed_again() {
            self.parse_again(key);
        }
        check
    }

    /// A proposal that passed [`Self::first_copy`], checked with this outcome: handed back when xrpld would parse a
    /// later copy again ([`sig_verify::proposal_copy_parsed_again`]).
    pub fn after_proposal(&self, key: u64, outcome: SigOutcome) {
        if sig_verify::proposal_copy_parsed_again(outcome) {
            self.parse_again(key);
        }
    }

    /// Whether a key is remembered.
    pub fn contains(&self, key: u64) -> bool {
        self.seen.contains_key(&key)
    }

    /// Forget everything (`live_viewer` does this every 30 s).
    pub fn clear(&self) {
        self.seen.clear();
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::protocol;

    fn validation(bytes: &[u8]) -> PeerMessage {
        PeerMessage::Validation(protocol::TmValidation { validation: bytes.to_vec(), ..Default::default() })
    }

    #[test]
    fn a_copy_is_skipped_until_it_is_handed_back() {
        let seen = SeenMessages::new();
        let (a, b) = (SeenMessages::key(&validation(b"one")), SeenMessages::key(&validation(b"two")));
        assert_eq!(a, SeenMessages::key(&validation(b"one")), "byte-identical copies share a key");
        assert_ne!(a, b);
        assert!(seen.first_copy(a));
        assert!(!seen.first_copy(a), "a copy");
        assert!(seen.first_copy(b));
        seen.parse_again(a);
        assert!(!seen.contains(a) && seen.contains(b));
        assert!(seen.first_copy(a), "handed back: the next copy is handled again");
        assert!(!seen.first_copy(a), "and the one after that is a copy again");
        seen.clear();
        assert!(seen.is_empty() && seen.first_copy(b));
    }
}
