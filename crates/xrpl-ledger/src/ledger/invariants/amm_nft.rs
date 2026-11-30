//! Invariant checks ported from rippled 3.4.1 AMMInvariant.cpp, NFTInvariant.cpp.
//! PLACEHOLDERS until ported: each passes everything and says so (`PORTED = false`).

#[allow(unused_imports)]
use super::util::*;
use super::{Change, Ctx, Invariant};

/// rippled `ValidAMM`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidAMM;

impl Invariant for ValidAMM {
    const NAME: &'static str = "ValidAMM";
    const ABOUT: &'static str = "AMM pools never lose value against their LP tokens";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidNFTokenPage`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidNFTokenPage;

impl Invariant for ValidNFTokenPage {
    const NAME: &'static str = "ValidNFTokenPage";
    const ABOUT: &'static str = "NFT pages are linked, sorted and sized correctly";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `NFTokenCountTracking`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct NFTokenCountTracking;

impl Invariant for NFTokenCountTracking {
    const NAME: &'static str = "NFTokenCountTracking";
    const ABOUT: &'static str = "minted and burned NFT counts move only as they should";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}
