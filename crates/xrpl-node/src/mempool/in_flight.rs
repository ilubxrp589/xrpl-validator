//! Feature `pq`: L9's option A (`docs/post-quantum/open-ledger-2026-12-15.md`), its switches only: nothing is
//! recorded or consulted yet.

use std::sync::atomic::{AtomicBool, Ordering};

use super::sign::State;

static ON: AtomicBool = AtomicBool::new(false);

/// Turn the in-flight record on (off by default).
pub fn set_in_flight(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Whether the checks consult the record.
pub fn set_in_flight_considered(_on: bool) {}

/// The number of transactions in flight.
pub fn in_flight_count() -> usize {
    0
}

/// Why this thread's last check named an in-flight transaction.
pub fn in_flight_note() -> Option<String> {
    None
}

/// Record a transaction the engine judged and kept.
pub fn note_in_flight(_tx_blob: &[u8]) -> bool {
    ON.load(Ordering::Relaxed)
}

/// Forget what a validated ledger settled.
pub fn prune_in_flight(_validated: u32, _state: State<'_>) {}
