//! # xrpl-node
//!
//! XRPL validator node — peer protocol, consensus, and RPC server.
//!
//! This crate implements a full XRPL network participant capable of:
//! - Connecting to peers via the XRPL/2.0 protocol
//! - Following ledger progression (Observer/Follower mode)
//! - Participating in consensus (Validator mode)
//! - Serving JSON-RPC queries
//!
//! ## Modes
//!
//! - **Observer** — connect and log, no state storage
//! - **Follower** — sync ledger state, serve RPC, no consensus
//! - **Validator** — full consensus participation with validation signing

#[cfg(feature = "pq")]
pub mod alphanet_code;
#[cfg(feature = "pq")]
pub mod alphanet_curve;
#[cfg(feature = "pq")]
pub mod alphanet_exam;
#[cfg(feature = "pq")]
pub mod alphanet_lattice;
#[cfg(feature = "pq")]
pub mod alphanet_receipts;
pub mod native_apply;
pub mod meta_check;
pub mod invariant_watch;
pub mod native_meta;
pub mod native_order;
/// The numbering (codes of types, fields, transactions, results) the engine reads a transaction's bytes with.
pub mod numbering;
pub mod independence_days;
pub mod own_hash;
pub mod own_validated;
#[cfg(feature = "pq")]
pub mod pq;
#[cfg(feature = "pq")]
pub mod witness_separation;
#[cfg(feature = "pq")]
pub mod manifests;
pub mod ledger_source;
pub mod peer_fetch;
pub mod peer_ledgers;
pub mod fast_resume;
pub mod skip_list;
pub mod fast_cold;
pub mod peer_cache;
pub mod witness;
pub mod observe;
pub mod cold_start;
pub mod peer_source;
pub mod peer_state;
#[cfg(feature = "ffi")]
pub mod native_shadow;
pub mod amendments;
pub mod amendment_guard;
pub mod bulk_sync;
pub mod clock_check;
pub mod rippled_client;
pub mod rpc_select;
pub mod startup;
pub mod config;
pub mod consensus;
pub mod consensus_engine;
pub mod consensus_record;
pub mod engine;
pub mod history;
pub mod incremental_sync;
pub mod ledger_close;
pub mod lockstep;
pub mod error;
pub mod mempool;
pub mod nft_pages;
pub mod node;
pub mod offer_books;
pub mod overlay;
pub mod paths;
pub mod resume;
pub mod peer;
pub mod rpc;
pub mod state_hash;
pub mod sync_stop;
pub mod succ_walk;
pub mod unl_fetch;
pub mod unl_refresh;
pub mod unl_verify;
pub mod validation;
pub mod version;
pub mod ws_sync;

pub mod fuzz_mutants;
#[cfg(feature = "ffi")]
pub mod ffi_engine;
#[cfg(feature = "ffi")]
pub mod tx_fuzz;

#[cfg(feature = "ffi")]
pub mod ffi_verifier;

#[cfg(feature = "ffi")]
pub mod stage3;

pub use config::{NodeConfig, NodeMode};
pub use error::NodeError;
