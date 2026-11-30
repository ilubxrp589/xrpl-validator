//! Invariant checks ported from rippled 3.4.1 VaultInvariant.cpp, LoanBrokerInvariant.cpp, LoanInvariant.cpp.
//! PLACEHOLDERS until ported: each passes everything and says so (`PORTED = false`).

#[allow(unused_imports)]
use super::util::*;
use super::{Change, Ctx, Invariant};

/// rippled `ValidVault`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidVault;

impl Invariant for ValidVault {
    const NAME: &'static str = "ValidVault";
    const ABOUT: &'static str = "vault assets and shares stay in step";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidLoanBroker`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidLoanBroker;

impl Invariant for ValidLoanBroker {
    const NAME: &'static str = "ValidLoanBroker";
    const ABOUT: &'static str = "loan brokers keep valid cover and debt";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidLoan`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidLoan;

impl Invariant for ValidLoan {
    const NAME: &'static str = "ValidLoan";
    const ABOUT: &'static str = "loans keep valid balances and schedules";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}
