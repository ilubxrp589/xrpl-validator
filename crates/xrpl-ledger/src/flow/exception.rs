//! A C++ exception inside rippled's flow, and the one transaction rule the
//! Quality arithmetic reads from the thread.
//!
//! rippled's steps signal a failed strand with `FlowException` (caught per
//! strand, StrandFlow.h; this port's `FlowError`). Anything else they throw —
//! an STAmount out of range, an overflow in Quality's `ceil_out` / `ceil_in` —
//! unwinds out of `flow()` altogether: RippleCalc turns it into tecINTERNAL
//! without applying the flow's view (3.4.1 RippleCalc.cpp:95-103), and so does
//! OfferCreate's crossing (OfferCreate.cpp:577-581). Here the throwing site
//! calls [`throw`] and carries on with a placeholder; the strand loop stops at
//! the next strand boundary, and [`payment_flow::flow`] answers tecINTERNAL
//! with nothing applied and no offers removed.
//!
//! The exception's C++ type is kept ([`Thrown`]) because a few rippled sites
//! catch `std::overflow_error` and nothing else (3.5.0 BookStep.cpp:636-656,
//! :1031-1046; AMMLiquidity.cpp:214-223 catches everything). [`catching`] is
//! that `try`: it runs a block, reports what the block threw, and leaves the
//! thread's flag as it was, so the caller either swallows the exception or
//! [`rethrow`]s it.
//!
//! The rule is fixCleanup3_5_0, which 3.5.0-rc1's `tryMulRound` reads with
//! `isFeatureEnabled(fixCleanup3_5_0, /*resultIfNoRules*/ true)`
//! (Quality.cpp:110): the ledger's, while a flow runs; true with no rules.
//!
//! [`payment_flow::flow`]: super::payment_flow::flow
use std::cell::Cell;

/// The C++ type of what was thrown, as far as a catch site tells them apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Thrown {
    /// `std::overflow_error`: IOUAmount's exponent past kMaxOffset
    /// (IOUAmount.cpp:58-68), `Number`'s range, a 128-bit `muldiv` past 64 bits.
    Overflow,
    /// Any other `std::exception` (a `std::runtime_error` such as "Native
    /// currency amount out of range" or "division by zero").
    Other,
}

thread_local! {
    static THROWN: Cell<Option<Thrown>> = const { Cell::new(None) };
    static FIX_CLEANUP_3_5_0: Cell<Option<bool>> = const { Cell::new(None) };
}

/// The flow threw (not an overflow): rippled has left `flow()`.
pub fn throw() {
    throw_kind(Thrown::Other);
}

/// The flow threw `std::overflow_error`.
pub fn throw_overflow() {
    throw_kind(Thrown::Overflow);
}

/// The flow threw what an STAmount operation that failed with `e` throws.
pub fn throw_st(e: super::st_amount::StError) {
    throw_kind(match e {
        super::st_amount::StError::Overflow => Thrown::Overflow,
        super::st_amount::StError::DivideByZero | super::st_amount::StError::OutOfRange => Thrown::Other,
    });
}

/// The first exception wins: once the flow is unwinding, a later placeholder
/// computation that "throws" again does not change what was thrown.
fn throw_kind(kind: Thrown) {
    THROWN.with(|t| {
        if t.get().is_none() {
            t.set(Some(kind));
        }
    });
}

/// Re-raise what a [`catching`] block reported.
pub fn rethrow(kind: Thrown) {
    throw_kind(kind);
}

/// Whether the running flow has thrown.
pub fn thrown() -> bool {
    THROWN.with(|t| t.get().is_some())
}

/// `try { f() } catch (...)`: runs `f` with a clean flag and returns what it
/// threw, if anything; the thread's flag is restored to what it was before,
/// so the caller decides whether to swallow the exception or [`rethrow`] it.
pub fn catching<T>(f: impl FnOnce() -> T) -> (T, Option<Thrown>) {
    let before = THROWN.with(|t| t.replace(None));
    let v = f();
    let inner = THROWN.with(|t| t.replace(before));
    (v, inner)
}

/// Whether a `flow()` is running on this thread ([`FlowGuard`] held). Code
/// shared with the model engine throws only here; outside a flow it keeps
/// the model's behaviour.
pub fn in_flow() -> bool {
    FIX_CLEANUP_3_5_0.with(|f| f.get()).is_some()
}

/// `isFeatureEnabled(fixCleanup3_5_0, /*resultIfNoRules*/ true)`.
pub fn fix_cleanup_3_5_0() -> bool {
    FIX_CLEANUP_3_5_0.with(|f| f.get()).unwrap_or(true)
}

/// Held for one `flow()`: installs the ledger's fixCleanup3_5_0 and a clean
/// exception flag, and restores both when dropped.
#[must_use = "the flow's state is restored when the guard is dropped"]
pub struct FlowGuard {
    thrown: Option<Thrown>,
    fix: Option<bool>,
}

impl FlowGuard {
    pub fn enter(fix_cleanup_3_5_0: bool) -> FlowGuard {
        FlowGuard {
            thrown: THROWN.with(|t| t.replace(None)),
            fix: FIX_CLEANUP_3_5_0.with(|f| f.replace(Some(fix_cleanup_3_5_0))),
        }
    }
}

impl Drop for FlowGuard {
    fn drop(&mut self) {
        THROWN.with(|t| t.set(self.thrown));
        FIX_CLEANUP_3_5_0.with(|f| f.set(self.fix));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catching_reports_and_restores() {
        let _g = FlowGuard::enter(false);
        let (v, k) = catching(|| {
            throw_overflow();
            7
        });
        assert_eq!((v, k), (7, Some(Thrown::Overflow)));
        assert!(!thrown(), "a caught exception leaves the flow clean");
        rethrow(Thrown::Overflow);
        assert!(thrown());
        // Already unwinding: a nested block sees a clean flag, and the outer
        // exception is still there afterwards.
        let (_, k) = catching(|| throw());
        assert_eq!(k, Some(Thrown::Other));
        assert!(thrown());
        assert!(in_flow());
    }

    #[test]
    fn the_first_exception_is_the_one_thrown() {
        let _g = FlowGuard::enter(true);
        let (_, k) = catching(|| {
            throw_overflow();
            throw();
        });
        assert_eq!(k, Some(Thrown::Overflow));
    }

    #[test]
    fn the_guard_restores_the_outer_state() {
        assert!(!in_flow());
        {
            let _g = FlowGuard::enter(false);
            throw_overflow();
            assert!(thrown() && in_flow() && !fix_cleanup_3_5_0());
        }
        assert!(!in_flow());
        assert!(fix_cleanup_3_5_0(), "no rules: true");
    }
}
