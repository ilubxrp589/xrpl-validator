//! Transaction mempool — validation, queuing, and relay.
//!
//! Validates incoming transactions, maintains a fee-priority queue,
//! deduplicates, and relays to connected peers.
//!
//! Validation ([`validate::validate_transaction`]) follows xrpld's order for a submitted or relayed transaction:
//! ingress (`checkValidity`: every signature, [`sign`]; the local checks), `preflight` ([`preflight`]), and the part of
//! `preclaim` that reads the account and the fees ([`preclaim`]), against the state [`context`] reads. The mapping from
//! xrpld's results to the three verdicts is in [`ter`].

pub mod context;
pub(crate) mod preclaim;
pub(crate) mod preflight;
pub mod queue;
pub mod relay;
pub(crate) mod sign;
pub(crate) mod stobject;
pub mod ter;
pub mod validate;
/// Feature `pq`: account references, `PQKeySet` and the `SetManifest` envelope, read from the bytes.
#[cfg(feature = "pq")]
pub mod pq_tx;
/// Feature `pq`, AlphaNet's profile: P-256 keys and passkey (WebAuthn) signatures, and the Passkey gates.
#[cfg(feature = "pq")]
pub(crate) mod passkey;
/// Feature `pq`, AlphaNet's profile: the confidential MPT transactions with and without `ConfidentialTransferLattice`
/// (template, gates, preflight, fees, the state checks behind the predicted result, and since L4 the lattice proofs);
/// ConfidentialVoting's ballot types up to their first proof (`docs/post-quantum/ballots-2026-12-17.md`).
#[cfg(feature = "pq")]
pub(crate) mod confidential;
/// Feature `pq`, AlphaNet's profile: AlphaNet `c755b98`'s key moves (PaymentChannelRotate, QuantumRecover) and
/// QuantumSunset (`docs/post-quantum/key-moves-2026-12-21.md`).
#[cfg(feature = "pq")]
pub(crate) mod key_moves;
/// Feature `pq`, behind a switch: who may sign (xrpld 5f17c29's `checkSingleSign` and `checkMultiSign`;
/// `docs/post-quantum/signing-authority-2026-12-15.md`).
#[cfg(feature = "pq")]
pub(crate) mod authority;
/// Feature `pq`, behind a switch: what the engine judged that no validated ledger holds yet (L9's option A;
/// `docs/post-quantum/open-ledger-2026-12-15.md`).
#[cfg(feature = "pq")]
pub(crate) mod in_flight;
/// Feature `pq`: escrow conditions, and escrows that a key releases (XRPLF's `xrplf/escrow-key-condition`;
/// `docs/post-quantum/escrow-key-condition-2026-12-23.md`).
#[cfg(feature = "pq")]
pub(crate) mod escrow_key;
/// Feature `pq`, AlphaNet's profile: the types of AlphaNet's build the engine has no rules of its own for
/// (`docs/post-quantum/second-signer-2026-12-23.md`).
#[cfg(feature = "pq")]
pub(crate) mod alphanet_types;
/// Feature `pq`, AlphaNet's profile: the fields a transaction of a type may and must have, from the network's own answer.
#[cfg(feature = "pq")]
pub(crate) mod templates;
/// Feature `pq`, AlphaNet's profile: the own rules of the types above, a family at a time
/// (`docs/post-quantum/alphanet-own-rules-2026-12-23.md`).
#[cfg(feature = "pq")]
pub(crate) mod own_rules;
/// Feature `pq`, AlphaNet's profile: the first checks of the types the main network has too (`known_types.rs`).
#[cfg(feature = "pq")]
pub(crate) mod known_types;
/// Feature `pq`: an amount and an asset read from their bytes.
#[cfg(feature = "pq")]
pub(crate) mod amount;
/// Feature `pq`, AlphaNet's profile, with the in-flight overlay on: the entries the confidential predictions read, as
/// the pending transactions leave them (the Lether half of option B; `docs/post-quantum/open-ledger-2026-12-15.md` §10).
#[cfg(feature = "pq")]
pub(crate) mod ledger_overlay;

pub use queue::TransactionQueue;
pub use relay::RelayFilter;
pub use validate::{validate_transaction, validate_transaction_with_state, TxFields, ValidationResult, BAD_SIGNATURE};
#[cfg(feature = "pq")]
pub use authority::firewall::set_firewall_next;
#[cfg(feature = "pq")]
pub use authority::{authority_note, set_signing_authority};
#[cfg(feature = "pq")]
pub use in_flight::{
    in_flight_count, in_flight_note, note_in_flight, prune_in_flight, set_in_flight, set_in_flight_considered,
    set_in_flight_overlay,
};
#[cfg(feature = "pq")]
pub use ledger_overlay::{overlay_entry, OverlayEntry};
#[cfg(feature = "pq")]
pub use confidential::{set_parent_close_time, verify_timing as lattice_verify_timing, Prediction, VerifyTiming};
#[cfg(feature = "pq")]
pub use validate::{predict_unchecked, validate_transaction_predicted};
#[cfg(feature = "pq")]
pub use key_moves::{image_ids, RETIRED_BY_SUNSET};
#[cfg(feature = "lab-image-ids")]
pub use key_moves::set_lab_image_ids;

/// Feature `pq`: whether a key of any kind signed this message (xrpld's `verify(PublicKey, …)`), whatever the rules: what a
/// contract's or an escrow's code asks. A reference to a published key signs nothing here.
#[cfg(feature = "pq")]
pub(crate) fn verify_with_key(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    use crate::pq;
    if pq::is_dilithium_key(key) {
        return pq::verify(key, message, signature);
    }
    if pq::is_falcon_key(key) {
        return pq::falcon_verify(key, message, signature);
    }
    if pq::Algo::of(key).is_some() {
        return pq::algo_verify(key, message, signature) == Some(true);
    }
    matches!(sign::verify_classic(key, message, signature), sign::KeyCheck::Good)
}
