//! Invariant checks ported from rippled 3.4.1 InvariantCheck.cpp (second half).
//! PLACEHOLDERS until ported: each passes everything and says so (`PORTED = false`).

#[allow(unused_imports)]
use super::util::*;
use super::{Change, Ctx, Invariant};

/// rippled `NoXRPTrustLines`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct NoXRPTrustLines;

impl Invariant for NoXRPTrustLines {
    const NAME: &'static str = "NoXRPTrustLines";
    const ABOUT: &'static str = "no trust line is ever for XRP";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `NoDeepFreezeTrustLinesWithoutFreeze`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct NoDeepFreezeTrustLinesWithoutFreeze;

impl Invariant for NoDeepFreezeTrustLinesWithoutFreeze {
    const NAME: &'static str = "NoDeepFreezeTrustLinesWithoutFreeze";
    const ABOUT: &'static str = "a deep-frozen trust line is also frozen";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidNewAccountRoot`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidNewAccountRoot;

impl Invariant for ValidNewAccountRoot {
    const NAME: &'static str = "ValidNewAccountRoot";
    const ABOUT: &'static str = "new accounts come only from allowed txs, set up right";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidClawback`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidClawback;

impl Invariant for ValidClawback {
    const NAME: &'static str = "ValidClawback";
    const ABOUT: &'static str = "clawback takes from one holder only, never XRP";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidPseudoAccounts`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidPseudoAccounts;

impl Invariant for ValidPseudoAccounts {
    const NAME: &'static str = "ValidPseudoAccounts";
    const ABOUT: &'static str = "pseudo-accounts (AMM, vault...) stay locked down";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `NoModifiedUnmodifiableFields`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct NoModifiedUnmodifiableFields;

impl Invariant for NoModifiedUnmodifiableFields {
    const NAME: &'static str = "NoModifiedUnmodifiableFields";
    const ABOUT: &'static str = "fields that must never change stay unchanged";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidAmounts`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidAmounts;

impl Invariant for ValidAmounts {
    const NAME: &'static str = "ValidAmounts";
    const ABOUT: &'static str = "every amount is a valid, in-range value";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ObjectHasPseudoAccount`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ObjectHasPseudoAccount;

impl Invariant for ObjectHasPseudoAccount {
    const NAME: &'static str = "ObjectHasPseudoAccount";
    const ABOUT: &'static str = "objects that need a pseudo-account have one";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}
