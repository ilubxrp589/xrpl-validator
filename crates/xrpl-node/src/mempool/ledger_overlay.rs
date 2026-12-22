//! Feature `pq`: the entries the confidential predictions read, as the pending transactions leave them (the Lether half
//! of option B; `docs/post-quantum/open-ledger-2026-12-15.md`). Not built yet: `tests/mempool_lether_overlay.rs` says
//! what it must do.

/// An entry as the overlay holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayEntry {
    /// Its bytes; None: a pending transaction deletes it.
    pub bytes: Option<Vec<u8>>,
    /// The pending transactions that wrote it, in order.
    pub by: Vec<String>,
    /// Why it is not known, when a pending transaction may write it in a way that is not certain.
    pub unclear: Option<String>,
}

/// The entry at `key` when a pending transaction writes it, or may.
pub fn overlay_entry(_key: &[u8; 32], _state: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>) -> Option<OverlayEntry> {
    None
}
