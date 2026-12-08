//! Transaction mempool — validation, queuing, and relay.
//!
//! Validates incoming transactions, maintains a fee-priority queue,
//! deduplicates, and relays to connected peers.

pub mod queue;
pub mod relay;
pub mod validate;
/// Feature `pq`: account references, `PQKeySet` and the `SetManifest` envelope, read from the bytes.
#[cfg(feature = "pq")]
pub mod pq_tx;

pub use queue::TransactionQueue;
pub use relay::RelayFilter;
pub use validate::{validate_transaction, TxFields, ValidationResult};
