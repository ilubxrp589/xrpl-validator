//! Invariant checks ported from rippled 3.4.1 InvariantCheck.cpp (first half).
//! PLACEHOLDERS until ported: each passes everything and says so (`PORTED = false`).

#[allow(unused_imports)]
use super::util::*;
use super::{Change, Ctx, Invariant};

/// rippled `TransactionFeeCheck`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct TransactionFeeCheck;

impl Invariant for TransactionFeeCheck {
    const NAME: &'static str = "TransactionFeeCheck";
    const ABOUT: &'static str = "the fee charged is valid and no more than the tx offered";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `XRPNotCreated`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct XRPNotCreated;

impl Invariant for XRPNotCreated {
    const NAME: &'static str = "XRPNotCreated";
    const ABOUT: &'static str = "XRP is never created; it falls only by the fee burned";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `XRPBalanceChecks`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct XRPBalanceChecks;

impl Invariant for XRPBalanceChecks {
    const NAME: &'static str = "XRPBalanceChecks";
    const ABOUT: &'static str = "no account's XRP balance is negative or impossibly large";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `NoBadOffers`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct NoBadOffers;

impl Invariant for NoBadOffers {
    const NAME: &'static str = "NoBadOffers";
    const ABOUT: &'static str = "offers hold positive amounts and never trade XRP for XRP";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `NoZeroEscrow`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct NoZeroEscrow;

impl Invariant for NoZeroEscrow {
    const NAME: &'static str = "NoZeroEscrow";
    const ABOUT: &'static str = "escrows hold a positive, valid amount";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `AccountRootsNotDeleted`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct AccountRootsNotDeleted;

impl Invariant for AccountRootsNotDeleted {
    const NAME: &'static str = "AccountRootsNotDeleted";
    const ABOUT: &'static str = "accounts are deleted only by the txs allowed to";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `AccountRootsDeletedClean`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct AccountRootsDeletedClean;

impl Invariant for AccountRootsDeletedClean {
    const NAME: &'static str = "AccountRootsDeletedClean";
    const ABOUT: &'static str = "a deleted account leaves nothing it owned behind";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `LedgerEntryTypesMatch`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct LedgerEntryTypesMatch;

impl Invariant for LedgerEntryTypesMatch {
    const NAME: &'static str = "LedgerEntryTypesMatch";
    const ABOUT: &'static str = "objects never change type; only known types exist";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}
