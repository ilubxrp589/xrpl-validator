//! Feature `pq`, AlphaNet's profile: the confidential MPT transactions (XLS-96) with `ConfidentialTransferLattice`
//! ("Lether"). Red-phase stub (`docs/post-quantum/lether-l2-2026-12-14.md`): the API only, no rule yet.

use super::sign::State;
use super::stobject::Field;

/// What the engine predicts xrpld's result will be for a transaction it calls `Valid` (E6's plumbing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prediction {
    /// Not a confidential transaction (or the profile is not AlphaNet's): nothing predicted.
    None,
    /// The code xrpld will apply, with why.
    Code(String),
    /// The engine stops before the result.
    Unknown(String),
}

/// Red-phase stub: predicts nothing.
pub(crate) fn predict(_top: &[Field<'_>], _tt: u16, _state: State<'_>) -> Prediction {
    Prediction::None
}
