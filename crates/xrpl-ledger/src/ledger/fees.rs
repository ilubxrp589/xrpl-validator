//! Fee/reserve schedule — read the network's owner-reserve parameters from the
//! `FeeSettings` singleton and compute `accountReserve(ownerCount)`.
//!
//! rippled reference: `Fees::accountReserve()` = `reserve_base + reserve_inc *
//! ownerCount`. Both the base and the per-owned-object increment are voted
//! network parameters carried in the `FeeSettings` ledger object; the harness
//! replays each ledger under its own captured values (see the payment reserve
//! guard, #105035381 D21350B6, which pinned the modern 1-XRP base).
//!
//! This is the single source used by every transactor that enforces an owner
//! reserve (Payment funding guard, TicketCreate, TrustSet, …) so the schedule
//! never drifts between call sites.

use super::keylet;
use super::sandbox::Sandbox;

/// `(reserve_base, reserve_increment)` in drops from a FeeSettings object's
/// engine JSON, in either field form (legacy `ReserveBase`/`ReserveIncrement`
/// numbers, XRPFees `ReserveBaseDrops`/`ReserveIncrementDrops` strings).
/// `None` when the object does not parse; a missing field takes the modern
/// default (1 XRP base, 0.2 XRP increment, the 2024 vote).
pub fn reserves_of_object(bytes: &[u8]) -> Option<(u64, u64)> {
    let v = serde_json::from_slice::<serde_json::Value>(bytes).ok()?;
    let field = |legacy: &str, drops: &str, dflt: u64| -> u64 {
        v.get(legacy)
            .and_then(|r| r.as_u64())
            .or_else(|| v.get(drops).and_then(|r| r.as_str()).and_then(|s| s.parse::<u64>().ok()))
            .unwrap_or(dflt)
    };
    Some((
        field("ReserveBase", "ReserveBaseDrops", 1_000_000),
        field("ReserveIncrement", "ReserveIncrementDrops", 200_000),
    ))
}

/// The owner reserves of the ledger being built: the PARENT's, frozen with the
/// ledger's rules (`LedgerState::freeze_rules`, rippled `fees_(prevLedger.fees_)`,
/// Ledger.cpp:258) when a pipeline took them; else the FeeSettings object as the
/// sandbox sees it — the parent itself for a single transaction over pre-images.
fn reserves(sandbox: &Sandbox) -> (u64, u64) {
    if let Some(r) = sandbox.base().rules.as_ref().and_then(|r| r.reserves) {
        return r;
    }
    sandbox
        .read(&keylet::fee_settings_key())
        .and_then(|data| reserves_of_object(&data))
        .unwrap_or((1_000_000, 200_000))
}

/// Base reserve (drops), defaulting to the modern 1 XRP.
pub fn reserve_base(sandbox: &Sandbox) -> u64 {
    reserves(sandbox).0
}

/// Per-owned-object reserve increment (drops), defaulting to the modern 0.2 XRP.
pub fn reserve_inc(sandbox: &Sandbox) -> u64 {
    reserves(sandbox).1
}

/// The XRP (drops) an account must hold to own `owner_count` objects:
/// `reserve_base + reserve_inc * owner_count`. Mirrors rippled
/// `Fees::accountReserve(std::size_t ownerCount)`.
pub fn account_reserve(sandbox: &Sandbox, owner_count: u64) -> u64 {
    reserve_base(sandbox).saturating_add(reserve_inc(sandbox).saturating_mul(owner_count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::state::LedgerState;
    use xrpl_core::types::Hash256;

    fn state_with_fees(base: &str, inc: &str) -> LedgerState {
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
        let mut state = LedgerState::new_unverified(header);
        state.state_map.insert(keylet::fee_settings_key(), fee_object(base, inc)).unwrap();
        state
    }

    fn fee_object(base: &str, inc: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "LedgerEntryType": "FeeSettings", "Flags": 0, "BaseFeeDrops": "10",
            "ReserveBaseDrops": base, "ReserveIncrementDrops": inc,
        }))
        .unwrap()
    }

    /// Ledger.cpp:258 (`fees_(prevLedger.fees_)`) and :328 (`setup()` only at
    /// `setImmutable`): every transaction of a ledger is judged against the
    /// PARENT's reserves. A SetFee settled into the state mid-ledger — and a
    /// later transaction's sandbox — sees the old reserves until the ledger
    /// closes; the next ledger gets the new ones.
    #[test]
    fn a_setfee_moves_no_reserve_until_the_next_ledger() {
        let mut state = state_with_fees("1000000", "200000");
        assert_eq!(account_reserve(&Sandbox::new(&state), 3), 1_600_000, "unfrozen: the state answers");

        state.freeze_rules();
        // The SetFee pseudo-transaction (flag ledger + 1) lands in the base ...
        state.state_map.insert(keylet::fee_settings_key(), fee_object("2000000", "500000")).unwrap();
        {
            // ... and a later transaction even writes FeeSettings in its own sandbox.
            let mut sb = Sandbox::new(&state);
            sb.write(keylet::fee_settings_key(), fee_object("3000000", "700000"));
            assert_eq!(reserve_base(&sb), 1_000_000);
            assert_eq!(reserve_inc(&sb), 200_000);
            assert_eq!(account_reserve(&sb, 3), 1_600_000, "the parent's reserves for the whole ledger");
        }
        // The ledger closes: the next one is built on the new schedule.
        state.thaw_rules();
        state.freeze_rules();
        let sb = Sandbox::new(&state);
        assert_eq!((reserve_base(&sb), reserve_inc(&sb)), (2_000_000, 500_000));
    }

    /// Both FeeSettings forms parse; an object without the fields takes the
    /// modern defaults; a state without FeeSettings does too, frozen or not.
    #[test]
    fn reserves_read_both_field_forms_and_default() {
        let legacy = serde_json::to_vec(&serde_json::json!({
            "LedgerEntryType": "FeeSettings", "ReserveBase": 20_000_000u64, "ReserveIncrement": 5_000_000u64,
        }))
        .unwrap();
        assert_eq!(reserves_of_object(&legacy), Some((20_000_000, 5_000_000)));
        assert_eq!(reserves_of_object(br#"{"LedgerEntryType":"FeeSettings"}"#), Some((1_000_000, 200_000)));
        assert_eq!(reserves_of_object(b"not json"), None);
        let mut state = state_with_fees("1000000", "200000");
        state.state_map.delete(&keylet::fee_settings_key()).unwrap();
        state.freeze_rules();
        assert_eq!(account_reserve(&Sandbox::new(&state), 0), 1_000_000);
    }
}
