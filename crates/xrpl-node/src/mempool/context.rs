//! What the mempool's checks read besides the transaction: the ledger state, the network ID, the amendments, and the
//! one local policy (the fee cap). The same in every build: before 2026-12-09 the state reader and the network ID were
//! feature `pq` only ([`crate::pq::set_state_reader`], [`crate::pq::set_network_id`], which now forward here), because
//! only the post-quantum checks read them; the fee floor, the account check and the network ID rule read them too.

use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::{OnceLock, RwLock};

// ---- ledger state ------------------------------------------------------------------------------------------------

/// A reader of current ledger state: an entry's bytes (binary STObject) by its 32-byte key.
pub type StateReader = dyn Fn(&[u8; 32]) -> Option<Vec<u8>> + Send + Sync;

fn state_reader() -> &'static RwLock<Option<Box<StateReader>>> {
    static READER: OnceLock<RwLock<Option<Box<StateReader>>>> = OnceLock::new();
    READER.get_or_init(|| RwLock::new(None))
}

/// Where the mempool reads ledger entries: `live_viewer` gives it the state the engine holds (its RocksDB, the newest
/// ledger it has applied); `examples/pq_mempool_check.rs` gives it another network's ledger over JSON-RPC. xrpld reads
/// its open ledger (`PeerImp.cpp:3194-3196`); the engine has none, so an entry created since the newest ledger it holds
/// is not found yet. `None` (the default) finds nothing, and with no `FeeSettings` the checks that need state are
/// skipped ([`crate::mempool::preclaim`]).
pub fn set_state_reader(reader: Option<Box<StateReader>>) {
    *state_reader().write().unwrap_or_else(|e| e.into_inner()) = reader;
}

/// One read through the reader [`set_state_reader`] installed (None without one).
pub fn read_state(key: &[u8; 32]) -> Option<Vec<u8>> {
    state_reader().read().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|r| r(key))
}

// ---- the network -------------------------------------------------------------------------------------------------

static NETWORK_ID: AtomicU32 = AtomicU32::new(0);

/// The network this node is on: xrpld's `[network_id]`. 0 (mainnet) unless set. It decides the `NetworkID` rule
/// (`preflight0`, `Transactor.cpp:77-99`: at or below 1024 a transaction may not carry the field, above it must carry
/// this value) and, with feature `pq`, the `SetManifest` envelope's shape and the AlphaNet profile.
pub fn set_network_id(id: u32) {
    NETWORK_ID.store(id, Ordering::Relaxed);
}

/// See [`set_network_id`].
pub fn network_id() -> u32 {
    NETWORK_ID.load(Ordering::Relaxed)
}

// ---- amendments --------------------------------------------------------------------------------------------------

/// The ID of an amendment: SHA-512Half of its name (`fixFoo` for an `XRPL_FIX(Foo)`).
pub fn amendment_id(name: &str) -> [u8; 32] {
    xrpl_core::crypto::signing::sha512_half(name.as_bytes())
}

fn forced_amendments() -> &'static RwLock<Option<Vec<[u8; 32]>>> {
    static FORCED: OnceLock<RwLock<Option<Vec<[u8; 32]>>>> = OnceLock::new();
    FORCED.get_or_init(|| RwLock::new(None))
}

/// For a test or a tool: the mempool's rules are exactly these amendments (`None`: follow the ledger again). The
/// post-quantum amendments keep their own switches ([`crate::pq::force_quantum`] and the rest), which decide first.
pub fn force_amendments(enabled: Option<Vec<[u8; 32]>>) {
    *forced_amendments().write().unwrap_or_else(|e| e.into_inner()) = enabled;
}

/// Whether the amendment `name` is enabled in the rules the mempool judges by, as xrpld's `rules.enabled(feature…)`:
/// the Amendments object the engine read last ([`crate::amendment_guard::enabled`]: the native shadow's ledger, or the
/// ledger `pq_mempool_check` pinned), or the set [`force_amendments`] gave. **None when the rules are unknown** (no
/// ledger read yet, as in a build without the native shadow): every check that turns on a rule is then skipped, so the
/// mempool never refuses for a rule it cannot see. With feature `pq`, Quantum, QuantumUOV, QuantumFalcon and
/// OnChainManifests answer as they always have ([`crate::pq::quantum_enabled`] and the rest: forced, the environment,
/// then the ledger; never None).
pub fn amendment_enabled(name: &str) -> Option<bool> {
    #[cfg(feature = "pq")]
    match name {
        "Quantum" => return Some(crate::pq::quantum_enabled()),
        "QuantumUOV" => return Some(crate::pq::quantum_uov_enabled()),
        "QuantumFalcon" => return Some(crate::pq::quantum_falcon_enabled()),
        "QuantumMLDSA65" => return Some(crate::pq::quantum_mldsa65_enabled()),
        "QuantumSphincs" => return Some(crate::pq::quantum_sphincs_enabled()),
        "QuantumShrincs" => return Some(crate::pq::quantum_shrincs_enabled()),
        "OnChainManifests" => return Some(crate::pq::on_chain_manifests_enabled()),
        _ => {}
    }
    let id = amendment_id(name);
    if let Some(set) = forced_amendments().read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return Some(set.contains(&id));
    }
    crate::amendment_guard::enabled().map(|(_, ids)| ids.contains(&id))
}

/// The IDs [`amendment_enabled`] answers from (None when the rules are unknown).
#[cfg(feature = "pq")]
pub(crate) fn enabled_amendments() -> Option<Vec<[u8; 32]>> {
    let forced = forced_amendments().read().unwrap_or_else(|e| e.into_inner()).clone();
    forced.or_else(|| crate::amendment_guard::enabled().map(|(_, ids)| ids))
}

// ---- the fee cap: a local policy ---------------------------------------------------------------------------------

/// The mempool's default fee cap: 10 XRP. **A local policy, not an xrpld rule.** xrpld refuses a fee only when it is
/// not XRP, negative or above the legal maximum of 100 billion XRP (`temBAD_FEE`, `preflight1`, `Transactor.cpp:266-272`;
/// `isLegalAmount`); its only upper limits are on fees it fills in itself (`sign`/`submit` with a secret,
/// `fee_mult_max`, `TransactionSign.cpp`), never on a signed blob from a client or a peer. The engine's mempool has
/// refused fees above 10 XRP since it was written (commit 604c1c18, "fee sanity"); kept deliberately, as a guard
/// against relaying a fee the sender almost surely did not mean, and set by `XRPL_MEMPOOL_MAX_FEE_DROPS`.
pub const DEFAULT_MAX_FEE_DROPS: u64 = 10_000_000;

/// 0: follow `XRPL_MEMPOOL_MAX_FEE_DROPS`; 1: forced off; 2: forced to [`FORCED_CAP`].
static CAP_MODE: AtomicU8 = AtomicU8::new(0);
static FORCED_CAP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(DEFAULT_MAX_FEE_DROPS);

/// For a test or a tool: `Some(Some(n))` caps fees at `n` drops, `Some(None)` turns the cap off, `None` follows the
/// environment again.
pub fn set_max_fee_drops(cap: Option<Option<u64>>) {
    match cap {
        None => CAP_MODE.store(0, Ordering::Relaxed),
        Some(None) => CAP_MODE.store(1, Ordering::Relaxed),
        Some(Some(n)) => {
            FORCED_CAP.store(n, Ordering::Relaxed);
            CAP_MODE.store(2, Ordering::Relaxed);
        }
    }
}

/// The fee cap in drops, or None for no cap: [`set_max_fee_drops`], else `XRPL_MEMPOOL_MAX_FEE_DROPS` (a number of
/// drops, or `off`), else [`DEFAULT_MAX_FEE_DROPS`]. A value that does not parse keeps the default (and says so once).
pub fn max_fee_drops() -> Option<u64> {
    match CAP_MODE.load(Ordering::Relaxed) {
        1 => return None,
        2 => return Some(FORCED_CAP.load(Ordering::Relaxed)),
        _ => {}
    }
    static ENV: OnceLock<Option<u64>> = OnceLock::new();
    *ENV.get_or_init(|| match std::env::var("XRPL_MEMPOOL_MAX_FEE_DROPS") {
        Err(_) => Some(DEFAULT_MAX_FEE_DROPS),
        Ok(v) if v.eq_ignore_ascii_case("off") => None,
        Ok(v) => v.trim().parse().map(Some).unwrap_or_else(|_| {
            tracing::warn!("[mempool] XRPL_MEMPOOL_MAX_FEE_DROPS={v} is neither drops nor off: the default cap stays");
            Some(DEFAULT_MAX_FEE_DROPS)
        }),
    })
}

/// The reason the mempool gives a fee above its cap. It names the policy, so no one reads it as an xrpld rule.
pub fn fee_cap_reason(fee: u64, cap: u64) -> String {
    format!("fee too high: {fee} drops (local policy: the mempool's cap is {cap} drops, XRPL_MEMPOOL_MAX_FEE_DROPS)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amendment_ids_are_sha512_half_of_the_name() {
        assert_eq!(
            hex::encode_upper(amendment_id("fixCleanup3_4_0")),
            crate::amendment_guard::amendment_id("fixCleanup3_4_0")
        );
        assert_eq!(hex::encode_upper(amendment_id("BatchV1_1")), "9F287AED3CDB50A7BD1ACEC24296A30C9B5230CCD136219317AC790E3B884377");
    }

    #[test]
    fn the_fee_cap_reason_names_the_policy() {
        let r = fee_cap_reason(10_000_001, DEFAULT_MAX_FEE_DROPS);
        assert!(r.starts_with("fee too high: 10000001 drops") && r.contains("local policy"));
    }
}
