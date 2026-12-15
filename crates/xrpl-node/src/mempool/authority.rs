//! Feature `pq`, behind a switch ([`set_signing_authority`], off unless turned on): who may sign, as xrpld 5f17c29's
//! `Transactor::checkSign` judges it after the signatures themselves verified. L8 red: the switch and the note exist,
//! the check does not yet (`docs/post-quantum/signing-authority-2026-12-15.md`).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use super::preflight::Refusal;
use super::sign::State;
use super::stobject::Field;

static ON: AtomicBool = AtomicBool::new(false);

thread_local! {
    static NOTE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Turn the signing-authority check on or off.
pub fn set_signing_authority(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Why this thread's last check could not decide who may sign.
pub fn authority_note() -> Option<String> {
    NOTE.with(|n| n.borrow().clone())
}

/// The check, where `preclaim` runs `checkSign`: not yet.
pub(crate) fn check(_top: &[Field<'_>], _tt: u16, _state: State<'_>) -> Result<(), Refusal> {
    NOTE.with(|n| *n.borrow_mut() = None);
    let _ = ON.load(Ordering::Relaxed);
    Ok(())
}
