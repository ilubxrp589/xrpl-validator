//! Invariant checks ported from rippled 3.4.1 FreezeInvariant.cpp, DirectoryInvariant.cpp, PermissionedDEXInvariant.cpp, PermissionedDomainInvariant.cpp.
//! PLACEHOLDERS until ported: each passes everything and says so (`PORTED = false`).

#[allow(unused_imports)]
use super::util::*;
use super::{Change, Ctx, Invariant};

/// rippled `TransfersNotFrozen`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct TransfersNotFrozen;

impl Invariant for TransfersNotFrozen {
    const NAME: &'static str = "TransfersNotFrozen";
    const ABOUT: &'static str = "frozen tokens do not move";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidBookDirectory`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidBookDirectory;

impl Invariant for ValidBookDirectory {
    const NAME: &'static str = "ValidBookDirectory";
    const ABOUT: &'static str = "order-book directory pages are well formed";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidPermissionedDEX`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidPermissionedDEX;

impl Invariant for ValidPermissionedDEX {
    const NAME: &'static str = "ValidPermissionedDEX";
    const ABOUT: &'static str = "domain offers trade only inside their domain";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// rippled `ValidPermissionedDomain`. PLACEHOLDER: not ported yet.
#[derive(Default)]
pub struct ValidPermissionedDomain;

impl Invariant for ValidPermissionedDomain {
    const NAME: &'static str = "ValidPermissionedDomain";
    const ABOUT: &'static str = "permissioned domains hold valid, sorted credentials";
    const PORTED: bool = false;

    fn visit(&mut self, _change: &Change<'_>) {}

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        Ok(())
    }
}
