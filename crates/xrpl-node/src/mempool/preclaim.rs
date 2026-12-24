//! The part of xrpld's `preclaim` that decides whether a transaction is refused for now, against the ledger state the
//! mempool reads: the account must exist, a used sequence is final, a reference must resolve, and the fee must meet
//! the minimum and be payable. In `invokePreclaim`'s order (`applySteps.cpp:157-213`): `checkSeqProxy`
//! (`Transactor.cpp:704-786`), `checkSign` (its reference rule, `:988-1025`), then `calculateBaseFee` and `checkFee`
//! (`:455-626`). Citations are `file:line` in XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22; rippled 3.5.0 has the
//! same rules for classic transactions.
//!
//! **The state is the newest ledger the engine holds, not an open ledger** (it has none). So:
//! - what only grows is exact: a sequence below the account's is `tefPAST_SEQ` in the open ledger too;
//! - what may have changed since is not final, and is held: an account created, a key published or funds received in
//!   the open ledger are not seen yet (`terNO_ACCOUNT`, `terNO_PQ_KEY`, `terINSUF_FEE_B`: `Held`);
//! - a sequence above the account's (`terPRE_SEQ` in xrpld only when the open ledger has not used it yet) is not
//!   checked: the open ledger may hold the transactions before it.
//!
//! **The fee floor is xrpld's at the base load**: `minimumFee` scales `calculateBaseFee` by the load factor
//! (`Transactor.cpp:513-520`, `scaleFeeLoad`), which is 1 on an idle server; the engine tracks no load, and its open
//! ledger fee escalation (`TxQ`) does not apply to a mempool without consensus. A transaction above the base floor but
//! below a loaded xrpld's is `Valid` here (xrpld would queue it, `terQUEUED`, and relay it, or refuse it only under
//! load). The floor never refuses what an idle xrpld accepts.
//!
//! **No `FeeSettings` in the state means no ledger** (every ledger since genesis holds it; a busy engine reads as not
//! found): these checks are then skipped, except that an unresolved reference still holds the transaction.

use super::preflight::Refusal;
use super::sign::{State, TT_BATCH};
use super::stobject::{account20, be_u32, fields, get, inner, xrp_drops, Field};
use super::ter;

/// The ledger's fees (`FeeSettings`): with XRPFees `BaseFeeDrops` (6,22), `ReserveBaseDrops` (6,23) and
/// `ReserveIncrementDrops` (6,24), before it `BaseFee` (UInt64 5), `ReserveBase` (UInt32 31) and `ReserveIncrement`
/// (UInt32 32).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Fees {
    pub base: u64,
    pub reserve: u64,
    pub increment: u64,
    /// Millionths of a drop for each unit of a contract's gas (`GasPrice`; `kDefaultGasPrice`, a drop, where the entry has
    /// none, as AlphaNet's has not).
    pub gas_price: u64,
}

pub(crate) fn read_fees(state: State<'_>) -> Option<Fees> {
    let sle = state(&xrpl_ledger::ledger::keylet::fee_settings_key().0)?;
    let f = fields(&sle)?;
    let base = match get(&f, 6, 22) {
        Some(d) => xrp_drops(d.value)?,
        None => u64::from_be_bytes(get(&f, 3, 5)?.value.try_into().ok()?),
    };
    let drops = |new: u8, old: u8| match get(&f, 6, new) {
        Some(d) => xrp_drops(d.value).unwrap_or(0),
        None => get(&f, 2, old).and_then(|x| be_u32(x.value)).map(u64::from).unwrap_or(0),
    };
    Some(Fees { base, reserve: drops(23, 31), increment: drops(24, 32), gas_price: get(&f, 2, 83).and_then(|x| be_u32(x.value)).map_or(1_000_000, u64::from) })
}

/// An account's root, as far as these checks read it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AccountRoot {
    pub sequence: u32,
    pub flags: u32,
    pub balance: u64,
}

pub(crate) fn read_account(state: State<'_>, id: &[u8; 20]) -> Option<AccountRoot> {
    let sle = state(&xrpl_ledger::ledger::keylet::account_root_key(id).0)?;
    let f = fields(&sle)?;
    // An entry of another type at the keylet is no account (xrpld's typed read returns nothing).
    if get(&f, 1, 1).map(|x| x.value) != Some(&[0x00, 0x61][..]) {
        return None;
    }
    Some(AccountRoot {
        sequence: get(&f, 2, 4).and_then(|x| be_u32(x.value)).unwrap_or(0),
        flags: get(&f, 2, 2).and_then(|x| be_u32(x.value)).unwrap_or(0),
        balance: get(&f, 6, 2).and_then(|x| xrp_drops(x.value)).unwrap_or(0),
    })
}

/// `lsfPasswordSpent`: the account has used its one free SetRegularKey.
const LSF_PASSWORD_SPENT: u32 = 0x0001_0000;

/// The account a SigningPubKey speaks for (`pq::signingKeyAccountID`): a key's own account ID, an account reference's
/// key id; none for an empty key (multi-signed).
pub(crate) fn signing_key_account(key: &[u8]) -> Option<[u8; 20]> {
    if key.is_empty() {
        return None;
    }
    #[cfg(feature = "pq")]
    if crate::pq::is_account_reference(key) || crate::pq::is_validator_reference(key) {
        return crate::pq::is_account_reference(key).then(|| key[1..].try_into().unwrap_or_default());
    }
    Some(xrpl_core::crypto::signing::public_key_to_account_id(key))
}

/// The number of signatures in a signature object: its Signers, or 1 when it signs itself.
fn signers_in(obj: &[Field<'_>]) -> u64 {
    match get(obj, 15, 3).and_then(inner) {
        Some(s) => s.len() as u64,
        None => u64::from(get(obj, 7, 4).is_some()),
    }
}

/// `calculateBaseFee` (`Transactor.cpp:455-480` and each type's override), in drops, unscaled. `account` is the
/// transaction account's root when the state has it (SetRegularKey's free key reads its flags).
pub(crate) fn base_fee(top: &[Field<'_>], tt: u16, fees: Fees, account: Option<&AccountRoot>) -> u64 {
    let base = fees.base;
    let signers = get(top, 15, 3).and_then(inner).map_or(0, |s| s.len() as u64);
    let sponsor_signers = get(top, 14, 38)
        .and_then(inner)
        .and_then(|o| get(&o, 15, 3).and_then(inner).map(|s| s.len() as u64))
        .unwrap_or(0);
    let default = base.saturating_mul(1 + signers + sponsor_signers);
    #[cfg(feature = "pq")]
    if tt == crate::pq::numbers().pq_key_set {
        // A published key pays for its bytes: AUF one drop per key-form byte (`PQKeySet.cpp:50-60`); xrplf/quantum
        // one base fee per 10 bytes (`PQKeySet.cpp:46-61` there, kPQKeySetBytesPerBaseFee = 10).
        let n = crate::pq::numbers();
        let bytes = get(top, n.pq_public_key.0, n.pq_public_key.1).map_or(0, |k| k.value.len() as u64);
        return match crate::pq::profile() {
            crate::pq::Profile::AlphaNet => default.saturating_add(bytes),
            crate::pq::Profile::Quantum => default.saturating_add(base.saturating_mul(bytes) / 10),
        };
    }
    // With `pq`, on AlphaNet's profile: the confidential types' multipliers, 9 or 34 base fees more (xrpld 5f17c29,
    // `confidential::fee_multiplier`; `docs/post-quantum/lether-l2-2026-12-14.md` §4).
    #[cfg(feature = "pq")]
    if let Some(m) = super::confidential::fee_multiplier(top, tt) {
        return default.saturating_add(base.saturating_mul(m));
    }
    // AlphaNet `c755b98`: QuantumRecover costs one owner reserve (`QuantumRecover::calculateBaseFee`,
    // `calculateOwnerReserveFee`), as AccountDelete does.
    #[cfg(feature = "pq")]
    if tt == super::key_moves::TT_QUANTUM_RECOVER && super::key_moves::applies() {
        return fees.increment;
    }
    // Each signer of a second party's signature adds a base fee, on every type that takes one (`LoanSet.cpp:190-215`;
    // on AlphaNet `calculateCounterpartyFee`, `LoanTransfer::calculateBaseFee`).
    let second = base.saturating_mul(get(top, 14, 37).and_then(inner).map_or(0, |o| signers_in(&o)));
    #[cfg(feature = "pq")]
    if let Some(fee) = super::alphanet_types::base_fee(top, tt, default, fees) {
        return fee.saturating_add(second);
    }
    let own = match tt {
        // AccountDelete, AMMCreate, LedgerStateFix: one owner reserve, in place of the base fee
        // (`calculateOwnerReserveFee`, `Transactor.cpp:492-510`).
        21 | 35 | 53 => fees.increment,
        // EscrowFinish with a fulfillment: base × (32 + bytes / 16) more (`EscrowFinish.cpp:162-181`).
        2 => default.saturating_add(get(top, 7, 16).map_or(0, |f| base.saturating_mul(32 + f.value.len() as u64 / 16))),
        // SetRegularKey: free once, signed by the master key, while lsfPasswordSpent is clear (`SetRegularKey.cpp:17-35`).
        5 => {
            let spk = get(top, 7, 3).map(|f| f.value).unwrap_or_default();
            let acct = get(top, 8, 1).and_then(|f| account20(f.value));
            match account {
                Some(a) if acct.is_some() && signing_key_account(spk) == acct && a.flags & LSF_PASSWORD_SPENT == 0 => 0,
                _ => default,
            }
        }
        // Batch: a base fee for the batch, its own, each inner transaction's, and one per batch signature
        // (`Batch.cpp:65-176`).
        TT_BATCH => {
            let mut total = base.saturating_add(default);
            for m in get(top, 15, 30).and_then(inner).unwrap_or_default() {
                let stx = inner(&m).unwrap_or_default();
                let itt = super::preflight::tx_type(&stx).unwrap_or(u16::MAX);
                total = total.saturating_add(base_fee(&stx, itt, fees, None));
            }
            let batch_sigs: u64 = get(top, 15, 31)
                .and_then(inner)
                .unwrap_or_default()
                .iter()
                .map(|m| inner(m).map_or(0, |o| signers_in(&o)))
                .sum();
            total.saturating_add(base.saturating_mul(batch_sigs))
        }
        _ => default,
    };
    own.saturating_add(second)
}

/// What preclaim needs besides the fields.
pub(crate) struct PreclaimCtx<'a> {
    pub tx_type: u16,
    pub state: State<'a>,
    /// A reference the signature checks could not resolve.
    pub deferred: bool,
    /// The fee is pinned by its own rule (a `SetManifest` envelope's canonical fee), not floored.
    pub fee_pinned: bool,
    /// The account's sequence is not read (a `SetManifest` under OnChainManifests, `Transactor.cpp:718-722`).
    pub sequence_free: bool,
}

/// The held answer for an unresolved reference (the profile's words with `pq`).
fn held_no_key() -> Refusal {
    #[cfg(feature = "pq")]
    {
        Refusal::Held(super::pq_tx::held_no_pq_key().into())
    }
    #[cfg(not(feature = "pq"))]
    {
        Refusal::Held("terNO_PQ_KEY".into())
    }
}

/// A Sponsorship entry's type, and `spfSponsorFee` in SponsorFlags.
const LT_SPONSORSHIP: [u8; 2] = [0x00, 0x90];
const SPF_SPONSOR_FEE: u32 = 1;

/// The key of the Sponsorship between two accounts (`keylet::sponsorship`: namespace `>`).
pub(crate) fn sponsorship_key(sponsor: &[u8; 20], sponsee: &[u8; 20]) -> [u8; 32] {
    xrpl_core::crypto::signing::sha512_half(&[&[0x00, 0x3E][..], &sponsor[..], &sponsee[..]].concat())
}

/// The drops that may pay the transaction's fee (`getFeePayer`, `checkFee`): the initiator's balance (the Delegate's when
/// there is one, `STTx::getFeePayerID`); or, when a sponsor pays the fee, what a Sponsorship between the two holds
/// (FeeAmount, at most MaxFee), even if the sponsor signed; or without one the sponsor's balance above its reserve.
/// `root` is the root of the transaction's account, `id`.
fn fee_funds(top: &[Field<'_>], id: &[u8; 20], root: &AccountRoot, state: State<'_>, fees: Fees) -> Result<u64, Refusal> {
    let no_account = || Refusal::Held(ter::reason("terNO_ACCOUNT"));
    let delegate = get(top, 8, 12).and_then(|f| account20(f.value));
    let pays = get(top, 2, 74).and_then(|x| be_u32(x.value)).unwrap_or(0) & SPF_SPONSOR_FEE != 0;
    let Some(sponsor) = get(top, 8, 27).and_then(|f| account20(f.value)).filter(|_| pays) else {
        return match delegate {
            Some(d) => read_account(state, &d).map(|r| r.balance).ok_or_else(no_account),
            None => Ok(root.balance),
        };
    };
    if let Some(sle) = state(&sponsorship_key(&sponsor, &delegate.unwrap_or(*id))) {
        let f = fields(&sle).unwrap_or_default();
        if get(&f, 1, 1).map(|x| x.value) == Some(&LT_SPONSORSHIP[..]) {
            let drops = |n: u8| get(&f, 6, n).and_then(|x| xrp_drops(x.value));
            let amount = drops(32).unwrap_or(0);
            return Ok(drops(33).map_or(amount, |most| amount.min(most)));
        }
    }
    let payer = read_account(state, &sponsor).ok_or_else(no_account)?;
    let sle = state(&xrpl_ledger::ledger::keylet::account_root_key(&sponsor).0).ok_or_else(no_account)?;
    let f = fields(&sle).unwrap_or_default();
    Ok(payer.balance.saturating_sub(account_reserve(&f, fees, 0)))
}

/// `accountReserve` with Sponsor on, of an account's root, with `more` entries beside the ones it owns: OwnerCount less
/// SponsoredOwnerCount plus SponsoringOwnerCount; and the account itself unless another sponsors it, plus
/// SponsoringAccountCount.
pub(crate) fn account_reserve(root: &[Field<'_>], fees: Fees, more: u64) -> u64 {
    let count = |n: u8| get(root, 2, n).and_then(|x| be_u32(x.value)).map(u64::from).unwrap_or(0);
    let objects = (count(13) + count(71) + more).saturating_sub(count(70));
    let accounts = u64::from(get(root, 8, 27).is_none()) + count(72);
    fees.reserve.saturating_mul(accounts).saturating_add(fees.increment.saturating_mul(objects))
}

/// The preclaim subset, in xrpld's order.
pub(crate) fn preclaim(top: &[Field<'_>], ctx: &PreclaimCtx<'_>) -> Result<(), Refusal> {
    let Some(fees) = read_fees(ctx.state) else {
        return if ctx.deferred { Err(held_no_key()) } else { Ok(()) };
    };
    // checkSeqProxy: the account, then the sequence (`Transactor.cpp:704-786`).
    let Some(id) = get(top, 8, 1).and_then(|f| account20(f.value)) else { return Ok(()) };
    let Some(root) = read_account(ctx.state, &id) else { return Err(Refusal::Held(ter::reason("terNO_ACCOUNT"))) };
    let seq = get(top, 2, 4).and_then(|f| be_u32(f.value)).unwrap_or(0);
    if !ctx.sequence_free && seq != 0 {
        if get(top, 2, 41).is_some() {
            return Err(Refusal::Invalid(ter::reason("temSEQ_AND_TICKET")));
        }
        if seq < root.sequence {
            return Err(Refusal::Invalid(ter::reason("tefPAST_SEQ")));
        }
    }
    // checkSign: a reference that resolves nowhere (`checkPQKeyReferences`, `Transactor.cpp:988-1025`).
    if ctx.deferred {
        return Err(held_no_key());
    }
    // checkSign's authority half, with `pq` and switched on: who may sign (`authority.rs`).
    #[cfg(feature = "pq")]
    super::authority::check(top, ctx.tx_type, ctx.state)?;
    // checkFee (`Transactor.cpp:522-626`): the minimum at the base load, then the payer's balance.
    let fee = get(top, 6, 8).and_then(|f| xrp_drops(f.value)).unwrap_or(0);
    #[allow(unused_mut)]
    let mut least = base_fee(top, ctx.tx_type, fees, Some(&root));
    // LoanPay: a base fee for each five instalments the amount pays (`LoanPay::calculateBaseFee`).
    #[cfg(feature = "pq")]
    if let Some(more) = super::known_types::loan_pay_fee(top, ctx.tx_type, ctx.state, fees.base) {
        least = least.max(more);
    }
    if !ctx.fee_pinned && fee < least {
        return Err(Refusal::Held(ter::reason("telINSUF_FEE_P")));
    }
    if fee != 0 && fee_funds(top, &id, &root, ctx.state, fees)? < fee {
        return Err(Refusal::Held(ter::reason("terINSUF_FEE_B")));
    }
    // The type's own preclaim: a second signature the Firewall's types check there (`authority/second.rs`).
    #[cfg(feature = "pq")]
    super::authority::check_after_fee(top, ctx.tx_type, ctx.state)?;
    // The rest of it for AlphaNet's own types, where it refuses (`own_rules.rs`); what it takes the fee for is predicted.
    #[cfg(feature = "pq")]
    super::own_rules::refusal(top, ctx.tx_type, ctx.state)?;
    // And for the types the main network has (`known_types/refused.rs`).
    #[cfg(feature = "pq")]
    super::known_types::refusal(top, ctx.state)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tx(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn the_default_fee_counts_every_signer() {
        let fees = Fees { base: 10, reserve: 1_000_000, increment: 200_000, gas_price: 0 };
        // A Payment (type 0) with two Signers: base × 3.
        let signer = |b: u8| tx(&[&[0xE0, 0x10], &[0x81, 0x14], &[b; 20], &[0xE1]]);
        let blob = tx(&[&[0x12, 0x00, 0x00], &[0xF3], &signer(1), &signer(2), &[0xF1]]);
        let f = fields(&blob).expect("reads");
        assert_eq!(base_fee(&f, 0, fees, None), 30);
        // AccountDelete: the owner reserve, signers or not.
        assert_eq!(base_fee(&f, 21, fees, None), 200_000);
        // EscrowFinish with a 40-byte fulfillment: base + base × (32 + 40 / 16).
        let blob = tx(&[&[0x12, 0x00, 0x02], &[0x70, 0x10, 40], &[7; 40]]);
        assert_eq!(base_fee(&fields(&blob).unwrap(), 2, fees, None), 10 + 340);
    }
}
