//! Invariant checks ported from rippled 3.4.1 MPTInvariant.cpp, SponsorshipInvariant.cpp.
//! PLACEHOLDERS until ported: each passes everything and says so (`PORTED = false`).

#[allow(unused_imports)]
use super::util::*;
use super::{Change, Ctx, Invariant};

/// rippled `ValidMPTIssuance`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidMPTIssuance;

impl Invariant for ValidMPTIssuance {
    const NAME: &'static str = "ValidMPTIssuance";
    const ABOUT: &'static str = "MPT issuances and holdings appear and go correctly";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidMPTBalanceChanges`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidMPTBalanceChanges;

impl Invariant for ValidMPTBalanceChanges {
    const NAME: &'static str = "ValidMPTBalanceChanges";
    const ABOUT: &'static str = "MPT amounts moved add up";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidConfidentialMPToken`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidConfidentialMPToken;

impl Invariant for ValidConfidentialMPToken {
    const NAME: &'static str = "ValidConfidentialMPToken";
    const ABOUT: &'static str = "confidential MPT balances stay consistent";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidMPTTransfer`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidMPTTransfer;

impl Invariant for ValidMPTTransfer {
    const NAME: &'static str = "ValidMPTTransfer";
    const ABOUT: &'static str = "MPT transfers respect the issuance's rules";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `SponsorshipOwnerCountsMatch`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct SponsorshipOwnerCountsMatch;

impl Invariant for SponsorshipOwnerCountsMatch {
    const NAME: &'static str = "SponsorshipOwnerCountsMatch";
    const ABOUT: &'static str = "sponsored owner counts add up";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `SponsorshipAccountCountMatchesField`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct SponsorshipAccountCountMatchesField;

impl Invariant for SponsorshipAccountCountMatchesField {
    const NAME: &'static str = "SponsorshipAccountCountMatchesField";
    const ABOUT: &'static str = "sponsored-account counts match their field";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}
