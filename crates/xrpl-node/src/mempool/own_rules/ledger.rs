//! The ledger as these types' rules read it: an entry by its key and type, and the transactors' own helpers for balances
//! and freezes (`xrpl_ledger::tx::holding`), run over the mempool's reader.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Value};
use xrpl_core::types::Hash256;
use xrpl_ledger::ledger::amendments::LedgerRules;
use xrpl_ledger::ledger::header::LedgerHeader;
use xrpl_ledger::ledger::keylet;
use xrpl_ledger::ledger::sandbox::{miss_log_begin, miss_log_take, Sandbox};
use xrpl_ledger::ledger::state::LedgerState;
use xrpl_ledger::tx::holding;
use xrpl_ledger::tx::mpt::{AuthType, HeldAsset};
use xrpl_ledger::tx::number::{Number, Rounding};
use xrpl_ledger::tx::st_number::Amount;

use super::super::amount::{issuer, more};
use super::super::context;
use super::super::preclaim::{account_reserve, read_fees};
use super::super::sign::State;
use super::super::stobject::{account20, be_u16, be_u32, fields, get, inner, xrp_drops, Field};
use super::{after_fee, index, value, BALANCE, EXPIRATION, F, FLAGS, OWNER, SPF_SPONSOR_RESERVE, SPONSOR_FLAGS};

const LT_ACCOUNT_ROOT: u16 = 0x0061;
const LT_TOKEN_ISSUANCE: u16 = 0x0202;
const LT_DIRECTORY: u16 = 0x0064;
const LT_PERMISSIONED_DOMAIN: u16 = 0x0082;
const ACCEPTED_CREDENTIALS: F = (15, 28);
const ISSUER: F = (8, 4);
const CREDENTIAL_TYPE: F = (7, 31);
const LSF_ACCEPTED: u32 = 0x0001_0000;
const INDEXES: F = (19, 1);
const INDEX_NEXT: F = (3, 1);
/// `lsfTokenLocked`.
const LSF_TOKEN_LOCKED: u32 = 1;
/// The fields that say that an account is a pseudo-account (`SField::kSmdPseudoAccount`): AMMID, VaultID, LoanBrokerID,
/// LoanID, ContractID, OptionPairID, VaultManagerID, PerpExchangeID.
const PSEUDO: [F; 8] = [(5, 14), (5, 35), (5, 37), (5, 38), (5, 44), (5, 240), (5, 243), (5, 244)];

/// A ledger entry's bytes.
pub(super) struct Entry(Vec<u8>);

impl Entry {
    pub(super) fn bytes(&self) -> &[u8] {
        &self.0
    }
    pub(super) fn value(&self, f: F) -> Option<&[u8]> {
        value(&fields(&self.0)?, f)
    }
    pub(super) fn number(&self, f: F) -> Option<u32> {
        self.value(f).and_then(be_u32)
    }
    pub(super) fn account(&self, f: F) -> Option<[u8; 20]> {
        self.value(f).and_then(account20)
    }
    pub(super) fn flags(&self) -> u32 {
        self.number(FLAGS).unwrap_or(0)
    }
    /// An `STNumber`: its mantissa and exponent; an absent one is zero.
    pub(super) fn decimal(&self, f: F) -> Option<Number> {
        self.value(f).map_or(Some(Number::ZERO), decimal)
    }
    pub(super) fn long(&self, f: F) -> u64 {
        self.value(f).and_then(|v| v.try_into().ok()).map_or(0, u64::from_be_bytes)
    }
    pub(super) fn has(&self, f: F) -> bool {
        self.value(f).is_some()
    }
    pub(super) fn is_pseudo_account(&self) -> bool {
        PSEUDO.iter().any(|f| self.has(*f))
    }
    /// `LedgerEntryType`.
    pub(super) fn kind(&self) -> u16 {
        self.value((1, 1)).and_then(be_u16).unwrap_or(0)
    }
}

pub(super) struct Ledger<'a> {
    state: State<'a>,
    /// The parent close time, when it is known here.
    pub(super) now: Option<u32>,
}

impl<'a> Ledger<'a> {
    pub(super) fn new(state: State<'a>) -> Self {
        Self { state, now: super::super::confidential::parent_close_time() }
    }

    pub(super) fn state(&self) -> State<'a> {
        self.state
    }

    /// The entry at `key`, whatever it is (`keylet::unchecked`).
    pub(super) fn any(&self, key: &[u8; 32]) -> Option<Entry> {
        (self.state)(key).map(Entry)
    }

    /// The entry at `key` if it is of this type (a typed `keylet`).
    pub(super) fn read(&self, key: &[u8; 32], kind: u16) -> Option<Entry> {
        self.any(key).filter(|e| e.kind() == kind)
    }

    pub(super) fn root(&self, id: &[u8; 20]) -> Option<Entry> {
        self.read(&keylet::account_root_key(id).0, LT_ACCOUNT_ROOT)
    }

    /// An account's XRP balance.
    pub(super) fn balance(&self, id: &[u8; 20]) -> Option<u64> {
        self.root(id)?.value(BALANCE).and_then(xrp_drops)
    }

    /// Whether the transaction's account, its fee paid, holds the reserve for `more` entries beside its own.
    pub(super) fn has_reserve(&self, top: &[Field<'_>], id: &[u8; 20], more: u64) -> Option<bool> {
        let (root, fees) = (self.root(id)?, read_fees(self.state)?);
        let reserve = account_reserve(&fields(&root.0)?, fees, more);
        Some(after_fee(top, root.value(BALANCE).and_then(xrp_drops)?) >= reserve)
    }

    /// `checkReserve(…, preFeeBalance, {.ownerCountDelta = 1})`: whether the balance before the fee holds the reserve for one
    /// entry more. None: not known here, or a sponsor holds it.
    pub(super) fn had_reserve(&self, top: &[Field<'_>], id: &[u8; 20]) -> Option<bool> {
        self.had_reserve_for(top, id, 1)
    }

    /// The same for `more` entries.
    pub(super) fn had_reserve_for(&self, top: &[Field<'_>], id: &[u8; 20], more: u64) -> Option<bool> {
        if value(top, SPONSOR_FLAGS).and_then(be_u32).unwrap_or(0) & SPF_SPONSOR_RESERVE != 0 {
            return None;
        }
        let (root, fees) = (self.root(id)?, read_fees(self.state)?);
        Some(root.value(BALANCE).and_then(xrp_drops)? >= account_reserve(&fields(&root.0)?, fees, more))
    }

    /// The reserve of `id` with `more` entries beside its own.
    pub(super) fn reserve(&self, id: &[u8; 20], more: u64) -> Option<u64> {
        Some(account_reserve(&fields(&self.root(id)?.0)?, read_fees(self.state)?, more))
    }

    /// `escrowUnlockPreclaimHelper(view, to, a, checkFreeze)`: why `to` cannot have an amount that is locked (Some(None): it
    /// can).
    #[allow(clippy::type_complexity)]
    pub(super) fn not_released(&self, to: &[u8; 20], a: &Amount, freeze: bool) -> Option<Option<(&'static str, &'static str)>> {
        if issuer(&a.asset).is_none_or(|by| by == *to) {
            return Some(None);
        }
        let (kind, frozen, code) = match &a.asset {
            HeldAsset::Mpt(id) if self.any(&keylet::mpt_issuance_key(id).0).is_none() => {
                return Some(Some(("tecOBJECT_NOT_FOUND", "no such token")));
            }
            HeldAsset::Mpt(_) => (AuthType::WeakAuth, self.is_frozen(to, &a.asset)?, "tecLOCKED"),
            _ => (AuthType::Legacy, self.is_deep_frozen(to, &a.asset)?, "tecFROZEN"),
        };
        if let Some(code) = self.not_authorized(to, &a.asset, kind)? {
            return Some(Some((code, "who gets it is not authorized for it")));
        }
        Some((freeze && frozen).then_some((code, "it is frozen for who gets it")))
    }

    /// Whether `id` has a trust line or a holding of the asset, or needs none.
    pub(super) fn has_place(&self, id: &[u8; 20], asset: &HeldAsset) -> bool {
        match asset {
            _ if issuer(asset).is_none_or(|i| i == *id) => true,
            HeldAsset::Iou { currency, issuer } => self.any(&keylet::ripple_state_key(id, issuer, currency).0).is_some(),
            HeldAsset::Mpt(t) => self.any(&keylet::mptoken_key(&keylet::mpt_issuance_key(t), id).0).is_some(),
            HeldAsset::Xrp => true,
        }
    }

    /// `xrpLiquid(view, id, 0)`: the XRP above the account's reserve, all of a pseudo-account's.
    pub(super) fn liquid(&self, id: &[u8; 20]) -> Option<u64> {
        let (root, fees) = (self.root(id)?, read_fees(self.state)?);
        let reserve = if root.is_pseudo_account() { 0 } else { account_reserve(&fields(&root.0)?, fees, 0) };
        Some(root.value(BALANCE).and_then(xrp_drops)?.saturating_sub(reserve))
    }

    fn is_token_locked(&self, asset: &HeldAsset) -> bool {
        is_locked(self.state, asset)
    }

    /// `isFrozen(view, id, asset)`.
    pub(super) fn is_frozen(&self, id: &[u8; 20], asset: &HeldAsset) -> Option<bool> {
        Some(self.is_token_locked(asset) || self.on(|s| holding::is_frozen(s, id, asset))?)
    }

    /// `isDeepFrozen(view, id, asset)`: never for the issuer.
    /// (Of a token, locked for the holder.)
    pub(super) fn is_deep_frozen(&self, id: &[u8; 20], asset: &HeldAsset) -> Option<bool> {
        Some(self.on(|s| holding::check_deep_frozen(s, id, asset))?.code_str() != "tesSUCCESS")
    }

    /// `checkWithdrawFreeze(view, pseudo, to, to, asset)`: the code that stops a pseudo-account paying `to`, or None.
    pub(super) fn not_withdrawn(&self, pseudo: &[u8; 20], to: &[u8; 20], asset: &HeldAsset) -> Option<Option<&'static str>> {
        if self.is_token_locked(asset) && issuer(asset) != Some(*to) {
            return Some(Some("tecFROZEN"));
        }
        Some(refused(self.on(|s| holding::check_withdraw_freeze(s, pseudo, to, to, asset))?.code_str()))
    }

    /// `checkDepositFreeze(view, from, pseudo, asset)`: the code that stops `from` paying a pseudo-account, or None.
    pub(super) fn not_deposited(&self, from: &[u8; 20], pseudo: &[u8; 20], asset: &HeldAsset) -> Option<Option<&'static str>> {
        if self.is_token_locked(asset) {
            return Some(Some("tecFROZEN"));
        }
        Some(refused(self.on(|s| holding::check_deposit_freeze(s, from, pseudo, asset))?.code_str()))
    }

    /// `canAddHolding(view, asset)`: the code that refuses a new line or holding of it, or None.
    pub(super) fn not_added(&self, asset: &HeldAsset) -> Option<Option<&'static str>> {
        Some(refused(self.on(|s| holding::can_add_holding(s, asset))?.code_str()))
    }

    /// `perp::checkDomain(view, domain, id)`: whether a permissioned domain knows the account: its owner, or one with a
    /// credential it accepts, taken or expired. None: the time is not known here, which an expiry needs.
    pub(super) fn knows(&self, domain: &[u8; 32], id: &[u8; 20]) -> Option<bool> {
        let Some(d) = self.read(domain, LT_PERMISSIONED_DOMAIN) else { return Some(false) };
        if d.account(OWNER) == Some(*id) {
            return Some(true);
        }
        let all = fields(&d.0).unwrap_or_default();
        for c in get(&all, ACCEPTED_CREDENTIALS.0, ACCEPTED_CREDENTIALS.1).and_then(inner).unwrap_or_default() {
            let f = inner(&c).unwrap_or_default();
            let (Some(by), Some(kind)) = (value(&f, ISSUER).and_then(account20), value(&f, CREDENTIAL_TYPE)) else { continue };
            let Some(c) = self.any(&keylet::credential_key(id, &by, kind).0) else { continue };
            let ended = match c.number(EXPIRATION) {
                Some(end) => self.now? >= end,
                None => false,
            };
            if ended || c.flags() & LSF_ACCEPTED != 0 {
                return Some(true);
            }
        }
        Some(false)
    }

    /// The keys in an owner's directory (None: a page of it is not there, or it has more than a thousand).
    pub(super) fn owned(&self, id: &[u8; 20]) -> Option<Vec<[u8; 32]>> {
        let root = keylet::owner_dir_key(id);
        let (mut keys, mut key) = (Vec::new(), root);
        for _ in 0..1_000 {
            let page = self.read(&key.0, LT_DIRECTORY)?;
            let names = page.value(INDEXES).unwrap_or_default();
            keys.extend(names.chunks_exact(32).filter_map(|k| <[u8; 32]>::try_from(k).ok()));
            let next = page.value(INDEX_NEXT).and_then(|n| n.try_into().ok()).map_or(0, u64::from_be_bytes);
            if next == 0 {
                return Some(keys);
            }
            key = keylet::dir_page_key(&root, next);
        }
        None
    }

    /// `requireAuth(view, asset, id, authType)`: the code that refuses it, or None.
    pub(super) fn not_authorized(&self, id: &[u8; 20], asset: &HeldAsset, kind: AuthType) -> Option<Option<&'static str>> {
        Some(refused(self.on(|s| holding::require_auth(s, asset, id, kind))?.code_str()))
    }

    /// `canTransfer(view, asset, from, to)`: the code that refuses it, or None.
    pub(super) fn not_transferable(&self, asset: &HeldAsset, from: &[u8; 20], to: &[u8; 20]) -> Option<Option<&'static str>> {
        Some(refused(self.on(|s| holding::can_transfer(s, asset, from, to))?.code_str()))
    }

    /// `accountHolds(…, FreezeHandling::IgnoreFreeze, AuthHandling::IgnoreAuth)`.
    pub(super) fn holds(&self, id: &[u8; 20], asset: &HeldAsset) -> Option<Amount> {
        self.on(|s| holding::account_holds(s, id, asset, false, false))
    }

    /// What delivering `amount` from one account to another costs the first: the issuer's transfer fee unless either is the
    /// issuer. Rounded up: xrpld's `multiply` rounds to the nearest for issued currencies, a digit in the sixteenth place.
    pub(super) fn cost(&self, amount: &Amount, from: &[u8; 20], to: &[u8; 20]) -> Option<Amount> {
        if issuer(&amount.asset).is_none_or(|i| i == *from || i == *to) {
            return Some(*amount);
        }
        let rate = self.on(|s| holding::asset_transfer_rate(s, &amount.asset))?;
        holding::add_transfer_fee(amount, rate).ok()
    }

    /// `accountHolds(…, FreezeHandling::ZeroIfFrozen)` (None: the rules are not known here).
    pub(super) fn spendable(&self, id: &[u8; 20], asset: &HeldAsset) -> Option<Amount> {
        if self.is_token_locked(asset) {
            return Some(Amount::zero(*asset));
        }
        self.on(|s| holding::account_holds(s, id, asset, true, false))
    }

    /// What `f` says of the ledger: run on a base that holds what it asked for before, until it asks for nothing more that
    /// there is. None when the rules are not known here (`context::amendment_enabled`), which the helpers read.
    pub(super) fn on<T>(&self, f: impl Fn(&Sandbox<'_>) -> T) -> Option<T> {
        let mut base = empty_ledger(self.now)?;
        Some(filled(&mut base, self.state, |_| (), |ledger| f(&Sandbox::new(ledger))).0)
    }
}

/// A ledger with nothing in it but the rules, for the transactors' own code to read. None when the rules are not known here.
pub(crate) fn empty_ledger(now: Option<u32>) -> Option<LedgerState> {
    let on: Vec<String> = context::enabled_amendments()?.iter().map(hex::encode_upper).collect();
    let rules = serde_json::to_vec(&json!({"Amendments": on})).ok()?;
    let zero = Hash256([0; 32]);
    let mut base = LedgerState::new_unverified(LedgerHeader {
        sequence: 0,
        total_coins: 0,
        parent_hash: zero,
        transaction_hash: zero,
        account_hash: zero,
        parent_close_time: 0,
        // The engine's transactors read the parent close time here (`holding::has_expired`).
        close_time: now.unwrap_or(0),
        close_time_resolution: 10,
        close_flags: 0,
    });
    base.rules = Some(Arc::new(LedgerRules::from_object(Some(&rules))));
    Some(base)
}

/// What `f` says of the ledger, run until it asks for no entry more that `state` has, each `look`ed at on its way in; and
/// whether it listed keys, which `state` cannot.
pub(crate) fn filled<T>(
    base: &mut LedgerState,
    state: State<'_>,
    mut look: impl FnMut(&mut Value),
    f: impl Fn(&LedgerState) -> T,
) -> (T, bool) {
    let defs = crate::numbering::active();
    let mut asked = HashSet::new();
    loop {
        miss_log_begin();
        let said = f(base);
        let (missed, listed) = miss_log_take();
        let mut more = false;
        for key in missed.into_iter().filter(|k| asked.insert(k.0)) {
            let Some(mut entry) = state(&key.0).and_then(|b| crate::numbering::decode(&defs, &b).ok()) else { continue };
            look(&mut entry);
            if let Ok(bytes) = serde_json::to_vec(&entry) {
                more |= base.state_map.insert(key, bytes).is_ok();
            }
        }
        if !more {
            return (said, listed);
        }
    }
}

/// `isTokenLocked`: AlphaNet's issuers may lock a whole currency of theirs (a `TokenIssuance`), which freezes it.
pub(crate) fn is_locked(state: State<'_>, asset: &HeldAsset) -> bool {
    let HeldAsset::Iou { currency, issuer } = asset else { return false };
    let entry = state(&index(b'J', &[issuer, currency])).map(Entry);
    entry.is_some_and(|t| t.kind() == LT_TOKEN_ISSUANCE && t.flags() & LSF_TOKEN_LOCKED != 0)
}

/// An `STNumber`'s value: its mantissa, eight bytes, and its exponent, four.
pub(super) fn decimal(v: &[u8]) -> Option<Number> {
    let (m, e) = v.split_at_checked(8)?;
    Number::new(i64::from_be_bytes(m.try_into().ok()?), i32::from_be_bytes(e.try_into().ok()?), Rounding::ToNearest).ok()
}

fn refused(code: &'static str) -> Option<&'static str> {
    (code != "tesSUCCESS").then_some(code)
}

/// `canAdd(a, b)`, both positive and of one asset.
pub(super) fn can_add(a: &Amount, b: &Amount) -> bool {
    let me = |x: &Amount| (u128::from(x.mantissa), x.exponent);
    match a.asset {
        HeldAsset::Iou { .. } => xrpl_ledger::tx::escrow::can_add_iou(me(a), me(b)),
        _ => a.mantissa.checked_add(b.mantissa).is_some_and(|s| s <= i64::MAX as u64),
    }
}

/// `a > 0`.
pub(super) fn positive(a: &Amount) -> bool {
    more(a, &Amount::zero(a.asset))
}
