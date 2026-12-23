//! `VaultManagerSet`, `VaultTrade`, `VaultMark`, `VaultManagerCover`, `VaultManagerClaim` and `VaultManagerDelete` (amendment
//! `ManagedVault`), as AlphaNet's build `c755b98` has them: a vault's owner names who trades with what it holds, who says what
//! that is worth, and who may stop it. `VaultManagerSet.cpp`, `VaultTrade.cpp`, `VaultMark.cpp`, `VaultManagerCover.cpp`,
//! `VaultManagerClaim.cpp`, `VaultManagerDelete.cpp`, `VaultManagerHelpers.cpp`.
//!
//! Not predicted: what a trade fetches (it crosses books and pools), and what a manager's fees come to.

use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::{AuthType, HeldAsset};
use xrpl_ledger::tx::number::Number;
use xrpl_ledger::tx::number::Rounding::{Downward, ToNearest, Upward};
use xrpl_ledger::tx::st_number::Amount;

use super::super::amount::{amount, asset, illegal, issuer, more, number_rules};
use super::super::context::amendment_enabled;
use super::super::preflight::flags;
use super::super::stobject::{account20, be_u16, be_u32, get, inner, Field};
use super::ledger::{positive, Entry, Ledger};
use super::{hash, index, number, value, who, Code, Outcome, Unknown, ACCOUNT, AMOUNT, ASSET, F, NOT_KNOWN, NO_TIME, OWNER};

const TT_SET: u16 = 244;
const TT_TRADE: u16 = 245;
const TT_MARK: u16 = 246;
const TT_COVER: u16 = 247;
const TT_CLAIM: u16 = 248;
const LT_VAULT: u16 = 0x0084;
const LT_MANAGER: u16 = 0x0215;
const LT_POSITION: u16 = 0x0216;
const LT_BROKER: u16 = 0x0088;
const LT_ISSUANCE: u16 = 0x007E;

const VAULT_ID: F = (5, 35);
const DOMAIN_ID: F = (5, 34);
/// Manager, Valuer, Guardian.
const ROLES: [F; 3] = [(8, 249), (8, 250), (8, 251)];
const MANDATE: F = (15, 244);
const MARK_SOURCE: F = (16, 246);
const POSITION_MAXIMUM: F = (9, 201);
const DEPLOYED_MAXIMUM: F = (9, 199);
const COVER_RATE_MINIMUM: F = (2, 62);
const COVER_RATE_LIQUIDATION: F = (2, 63);
const MANAGEMENT_FEE_RATE: F = (1, 22);
const PERFORMANCE_FEE_RATE: F = (2, 191);
const MARK_MOVE_LIMIT: F = (2, 193);
const MARK_HALT_PERIOD: F = (2, 194);
const MARK_STALE_AFTER: F = (2, 195);
const TIMELOCK: F = (2, 196);
const PENDING_UPDATE: F = (14, 243);
const PENDING_UNTIL: F = (2, 197);
const COVER_AVAILABLE: F = (9, 8);
const MARK_PRICE: F = (9, 202);
const LAST_MARK_TIME: F = (2, 198);
const MANAGED_POSITION_COUNT: F = (2, 189);
const MARK_HALT_UNTIL: F = (2, 190);
const REDEMPTION_DATE: F = (2, 76);
const ASSETS_AVAILABLE: F = (9, 2);
const VAULT_KIND: F = (16, 22);
const SEND_MAX: F = (6, 9);
const DELIVER_MIN: F = (6, 10);

/// `kMaxMandateEntries`, `kTenthBipsPerUnity`, `lending::kMaxManagementFeeRate`, `kMaxInvestmentPeriod` (30 years).
const MAX_MANDATE: usize = 16;
const UNITY: u32 = 100_000;
const MAX_MANAGEMENT_FEE: u16 = 10_000;
const MAX_PERIOD: u32 = 946_708_560;

/// A type's own flags, of what the transaction sets.
const OWN: u32 = 0x3FFF_FFFF;
const TF_VETO: u32 = 0x0001_0000;
const TF_CANCEL: u32 = 0x0002_0000;
const TF_PARTIAL: u32 = 0x0002_0000;
const TF_DEPOSIT: u32 = 0x0001_0000;
const TF_CLAWBACK: u32 = 0x0004_0000;
const LSF_ALLOW_TRUST_LINE_CLAWBACK: u32 = 0x8000_0000;
const LSF_NO_FREEZE: u32 = 0x0020_0000;
const LSF_MPT_CAN_CLAWBACK: u32 = 0x40;

/// `STNumber`: whether it is below zero, and whether it is zero.
fn sign(v: &[u8]) -> (bool, bool) {
    let m = v.get(..8).and_then(|m| m.try_into().ok()).map_or(0, i64::from_be_bytes);
    (m < 0, m == 0)
}

/// One asset a manager may trade in, and the domain it is confined to.
struct Allowed {
    asset: HeldAsset,
    domain: Option<[u8; 32]>,
}

/// A `Mandate`'s entries, as far as they read.
fn mandate(array: Option<&Field<'_>>) -> Vec<Allowed> {
    let entries = array.and_then(inner).unwrap_or_default();
    let read = |e: &Field<'_>| {
        let f = inner(e)?;
        Some(Allowed { asset: value(&f, ASSET).and_then(asset)?, domain: hash(&f, DOMAIN_ID) })
    };
    entries.iter().filter_map(read).collect()
}

/// `checkMandate`.
fn bad_mandate(array: &Field<'_>) -> bool {
    let entries = inner(array).unwrap_or_default();
    let mut seen: Vec<HeldAsset> = Vec::new();
    let bad = |e: &Field<'_>| {
        let f = inner(e).unwrap_or_default();
        let Some(a) = value(&f, ASSET).and_then(asset) else { return true };
        let twice = seen.contains(&a);
        seen.push(a);
        twice
            || value(&f, MARK_SOURCE).is_some_and(|s| s != [0])
            || value(&f, POSITION_MAXIMUM).is_some_and(|m| sign(m).0)
            || hash(&f, DOMAIN_ID) == Some([0; 32])
    };
    entries.is_empty() || entries.len() > MAX_MANDATE || entries.iter().any(bad)
}

pub(super) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), &'static str> {
    if hash(top, VAULT_ID) == Some([0; 32]) {
        return Err("temMALFORMED");
    }
    let own = flags(top) & OWN;
    match tt {
        TT_SET => return set_preflight(top, own),
        TT_TRADE => {
            let (Some(a), Some(most)) = (value(top, AMOUNT).and_then(amount), value(top, SEND_MAX).and_then(amount)) else {
                return Ok(());
            };
            let bad = |a: &Amount| illegal(a) || !positive(a);
            if bad(&a) || bad(&most) {
                return Err("temBAD_AMOUNT");
            }
            if a.asset == most.asset {
                return Err("temMALFORMED");
            }
            if let Some(least) = value(top, DELIVER_MIN).and_then(amount) {
                if own & TF_PARTIAL == 0 || bad(&least) || least.asset != a.asset || more(&least, &a) {
                    return Err("temBAD_AMOUNT");
                }
            }
            if hash(top, DOMAIN_ID) == Some([0; 32]) {
                return Err("temMALFORMED");
            }
            let tokens = [&a, &most].iter().any(|a| matches!(a.asset, HeldAsset::Mpt(_)));
            if tokens && amendment_enabled("MPTokensV2") == Some(false) {
                return Err("temDISABLED");
            }
        }
        TT_MARK if value(top, MARK_PRICE).is_some_and(|p| sign(p) != (false, false)) => return Err("temMALFORMED"),
        TT_COVER => {
            if own.count_ones() != 1 {
                return Err("temINVALID_FLAG");
            }
            let Some(a) = value(top, AMOUNT).and_then(amount) else { return Ok(()) };
            let too_much = illegal(&Amount { negative: false, ..a });
            if too_much {
                return Err("temBAD_AMOUNT");
            }
            if own & TF_CLAWBACK != 0 {
                // Nothing: all that may be taken.
                if a.asset == HeldAsset::Xrp {
                    return Err("temMALFORMED");
                }
                return if a.negative { Err("temBAD_AMOUNT") } else { Ok(()) };
            }
            if !positive(&a) {
                return Err("temBAD_AMOUNT");
            }
        }
        _ => {}
    }
    Ok(())
}

fn set_preflight(top: &[Field<'_>], own: u32) -> Result<(), &'static str> {
    if own.count_ones() > 1 {
        return Err("temINVALID_FLAG");
    }
    let has = |f: &F| value(top, *f).is_some();
    let terms = [MANDATE, DEPLOYED_MAXIMUM, COVER_RATE_MINIMUM, COVER_RATE_LIQUIDATION, MANAGEMENT_FEE_RATE, PERFORMANCE_FEE_RATE,
                 MARK_MOVE_LIMIT, MARK_HALT_PERIOD, MARK_STALE_AFTER, TIMELOCK];
    let bad = if own != 0 {
        ROLES.iter().chain(&terms).any(has)
    } else {
        let above = |f: F, most: u32| number(top, f).is_some_and(|v| v > most);
        let outside = |f: F, most: u32| number(top, f).is_some_and(|v| v == 0 || v > most);
        ROLES.iter().any(|f| who(top, *f) == Some([0; 20]))
            || get(top, MANDATE.0, MANDATE.1).is_some_and(bad_mandate)
            || value(top, DEPLOYED_MAXIMUM).is_some_and(|m| sign(m).0)
            || outside(MARK_MOVE_LIMIT, UNITY)
            || [MARK_HALT_PERIOD, MARK_STALE_AFTER, TIMELOCK].iter().any(|f| outside(*f, MAX_PERIOD))
            || value(top, MANAGEMENT_FEE_RATE).and_then(be_u16).is_some_and(|r| r > MAX_MANAGEMENT_FEE)
            || [PERFORMANCE_FEE_RATE, COVER_RATE_MINIMUM, COVER_RATE_LIQUIDATION].iter().any(|f| above(*f, UNITY))
    };
    if bad { Err("temMALFORMED") } else { Ok(()) }
}

/// None: the amendments are not known here.
type Said = Option<Outcome>;

fn no(code: &'static str, why: &'static str) -> Said {
    Some(Code(code, why))
}

fn denied(why: &'static str) -> Said {
    no("tecNO_PERMISSION", why)
}

struct Desk<'a> {
    id: [u8; 32],
    vault: Entry,
    held: HeldAsset,
    pool: [u8; 20],
    l: &'a Ledger<'a>,
}

pub(super) fn apply(top: &[Field<'_>], tt: u16, account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let _scale = number_rules();
    let Some(id) = hash(top, VAULT_ID) else { return Unknown("the vault is not read") };
    let manager = l.read(&manager_key(&id), LT_MANAGER);
    let Some(vault) = l.read(&id, LT_VAULT) else {
        return Code("tecNO_ENTRY", "no such vault");
    };
    let read = vault.value(ASSET).and_then(asset).zip(vault.account(ACCOUNT));
    let Some((held, pool)) = read else { return Unknown("the vault is not read") };
    let desk = Desk { id, vault, held, pool, l };
    let said = match (tt, manager) {
        (TT_SET, None) if flags(top) & OWN == 0 => desk.create(top, account),
        (_, None) => no("tecNO_ENTRY", "the vault has no manager"),
        (TT_SET, Some(m)) => desk.change(top, account, &m),
        (TT_TRADE, Some(m)) => desk.trade(top, account, &m),
        (TT_MARK, Some(m)) => desk.mark(top, account, &m),
        (TT_COVER, Some(m)) => desk.cover(top, account, &m),
        (TT_CLAIM, Some(m)) => desk.claim(account, &m),
        (_, Some(m)) => desk.delete(account, &m),
    };
    said.unwrap_or(NOT_KNOWN)
}

fn manager_key(vault: &[u8; 32]) -> [u8; 32] {
    index(b'9', &[vault])
}

/// `keylet::vaultPosition`.
fn position_key(vault: &[u8; 32], a: &HeldAsset) -> [u8; 32] {
    match a {
        HeldAsset::Xrp => index(b'!', &[vault, &[0; 40]]),
        HeldAsset::Iou { currency, issuer } => index(b'!', &[vault, issuer, currency]),
        HeldAsset::Mpt(id) => index(b'!', &[vault, id]),
    }
}

/// The change that waits in a manager's entry, and whether it is due (None: the time is not known here).
struct Waiting {
    roles: [Option<[u8; 20]>; 3],
    mandate: Option<Vec<Allowed>>,
    due: Option<bool>,
}

fn waiting(m: &Entry, now: Option<u32>) -> Option<Waiting> {
    let all = super::super::stobject::fields(m.bytes())?;
    let f = inner(get(&all, PENDING_UPDATE.0, PENDING_UPDATE.1)?)?;
    let role = |r: F| value(&f, r).and_then(account20);
    Some(Waiting {
        roles: ROLES.map(role),
        mandate: get(&f, MANDATE.0, MANDATE.1).map(|a| mandate(Some(a))),
        due: now.map(|n| n >= value(&all, PENDING_UNTIL).and_then(be_u32).unwrap_or(0)),
    })
}

/// `effectiveVaultRoles`: who trades, who values, who guards. None: the time is not known here.
fn roles(m: &Entry, now: Option<u32>) -> Option<[Option<[u8; 20]>; 3]> {
    let named = ROLES.map(|f| m.account(f));
    match waiting(m, now) {
        None => Some(named),
        Some(w) if w.due? => Some([0, 1, 2].map(|i| w.roles[i].or(named[i]))),
        Some(_) => Some(named),
    }
}

fn own_mandate(m: &Entry) -> Vec<Allowed> {
    let all = super::super::stobject::fields(m.bytes()).unwrap_or_default();
    mandate(get(&all, MANDATE.0, MANDATE.1))
}

fn frozen_code(a: &HeldAsset) -> &'static str {
    if matches!(a, HeldAsset::Mpt(_)) { "tecLOCKED" } else { "tecFROZEN" }
}

impl Desk<'_> {
    fn kind(&self) -> u8 {
        self.vault.value(VAULT_KIND).and_then(|k| k.first().copied()).unwrap_or(0)
    }

    /// `checkMandateAssets`.
    fn bad_assets(&self, list: &[Allowed]) -> Said {
        for a in list {
            match &a.asset {
                a if *a == self.held => return no("tecWRONG_ASSET", "the vault holds that itself"),
                HeldAsset::Iou { issuer, .. } if self.l.root(issuer).is_none() => return no("tecNO_ISSUER", "no such issuer"),
                HeldAsset::Mpt(t) if self.l.any(&keylet::mpt_issuance_key(t).0).is_none() => {
                    return no("tecOBJECT_NOT_FOUND", "no such token");
                }
                _ => {}
            }
        }
        None
    }

    /// `checkVaultRoles`: three accounts, neither valuer nor guardian the owner, and no owner that trades and lends.
    fn role_conflict(&self, r: &[Option<[u8; 20]>; 3]) -> Said {
        let owner = self.vault.account(OWNER);
        let conflict = || no("tecROLE_CONFLICT", "one account has two roles that exclude each other");
        if r[0] == r[1] || r[0] == r[2] || r[1] == r[2] || r[1] == owner || r[2] == owner {
            return conflict();
        }
        if r[0] == owner {
            let root = keylet::owner_dir_key(&self.pool).0;
            if self.l.any(&root).is_some() {
                let Some(owned) = self.l.owned(&self.pool) else { return Some(Unknown("the vault's directory is not read")) };
                if owned.iter().any(|k| self.l.read(k, LT_BROKER).is_some()) {
                    return conflict();
                }
            }
        }
        None
    }

    fn create(&self, top: &[Field<'_>], account: &[u8; 20]) -> Said {
        if self.vault.account(OWNER) != Some(*account) || self.kind() == 0 {
            return denied("not the vault's owner, or an open-ended vault");
        }
        let must = [MANDATE, DEPLOYED_MAXIMUM, MARK_MOVE_LIMIT, MARK_HALT_PERIOD, MARK_STALE_AFTER, TIMELOCK];
        if ROLES.iter().chain(&must).any(|f| value(top, *f).is_none()) {
            return no("temMALFORMED", "a new manager needs all its terms");
        }
        let refused = self.bad_assets(&mandate(get(top, MANDATE.0, MANDATE.1)));
        if let Some(refused) = refused.or_else(|| self.role_conflict(&ROLES.map(|f| who(top, f)))) {
            return Some(refused);
        }
        if let Some(code) = self.l.not_added(&self.held)? {
            return no(code, "the manager's own account cannot hold what the vault does");
        }
        match self.l.had_reserve_for(top, account, 2) {
            Some(false) => no("tecINSUFFICIENT_RESERVE", "less than the reserve for two more entries"),
            None => Some(Unknown("the reserve is not known here")),
            Some(true) => no("tesSUCCESS", "a new manager"),
        }
    }

    fn change(&self, top: &[Field<'_>], account: &[u8; 20], m: &Entry) -> Said {
        let own = flags(top) & OWN;
        let owner = self.vault.account(OWNER);
        if own != 0 {
            let Some(r) = roles(m, self.l.now) else { return Some(NO_TIME) };
            let allowed = if own & TF_CANCEL != 0 { owner } else { r[2] };
            if allowed != Some(*account) {
                return denied("not the owner, or not the guardian");
            }
            if own & (TF_VETO | TF_CANCEL) != 0 && !waiting(m, self.l.now).is_some_and(|w| w.due == Some(false)) {
                return if waiting(m, None).is_some() && self.l.now.is_none() { Some(NO_TIME) } else { no("tecNO_ENTRY", "no change waits") };
            }
            return no("tesSUCCESS", "vetoed, cancelled or halted");
        }
        if owner != Some(*account) || self.kind() == 0 {
            return denied("not the vault's owner, or an open-ended vault");
        }
        if let Some(array) = get(top, MANDATE.0, MANDATE.1) {
            let proposed = mandate(Some(array));
            if let Some(refused) = self.bad_assets(&proposed) {
                return Some(refused);
            }
            let dropped = own_mandate(m).into_iter().filter(|e| !proposed.iter().any(|p| p.asset == e.asset));
            if dropped.into_iter().any(|e| self.l.read(&position_key(&self.id, &e.asset), LT_POSITION).is_some()) {
                return no("tecHAS_OBLIGATIONS", "the vault still holds an asset the mandate drops");
            }
        }
        if ROLES.iter().any(|f| value(top, *f).is_some()) {
            let Some(r) = roles(m, self.l.now) else { return Some(NO_TIME) };
            let named = [0, 1, 2].map(|i| who(top, ROLES[i]).or(r[i]));
            if let Some(refused) = self.role_conflict(&named) {
                return Some(refused);
            }
        }
        no("tesSUCCESS", "changed, or waiting for its timelock")
    }

    fn trade(&self, top: &[Field<'_>], account: &[u8; 20], m: &Entry) -> Said {
        let l = self.l;
        let (Some(r), Some(now)) = (roles(m, l.now), l.now) else { return Some(NO_TIME) };
        if r[0] != Some(*account) {
            return denied("not the manager");
        }
        let (Some(a), Some(most)) = (value(top, AMOUNT).and_then(amount), value(top, SEND_MAX).and_then(amount)) else {
            return Some(Unknown("the trade is not read"));
        };
        let buys = most.asset == self.held;
        if !buys && a.asset != self.held {
            return no("tecWRONG_ASSET", "neither side is what the vault holds");
        }
        let position = if buys { a.asset } else { most.asset };
        let next = waiting(m, l.now);
        let in_force = match &next {
            Some(Waiting { mandate: Some(list), due: Some(true), .. }) => list.iter().find(|e| e.asset == position).map(|e| e.domain),
            _ => own_mandate(m).iter().find(|e| e.asset == position).map(|e| e.domain),
        };
        let Some(domain) = in_force else { return no("tecWRONG_ASSET", "the mandate does not name it") };
        let asked = hash(top, DOMAIN_ID);
        if (domain.is_some() && asked != domain) || asked.is_some_and(|d| l.any(&d).is_none()) {
            return denied("outside the mandate's domain, or no such domain");
        }
        for x in [&a.asset, &most.asset] {
            if l.is_frozen(&self.pool, x)? {
                return no(frozen_code(x), "frozen for the vault");
            }
        }
        let short = |why| no("tecINSUFFICIENT_FUNDS", why);
        let crosses = Some(Unknown("what the trade fetches is not worked out"));
        if !buys {
            let has = if position == HeldAsset::Xrp { None } else { l.holds(&self.pool, &position) };
            return if has.is_some_and(|h| more(&most, &h)) { short("more than the vault holds of it") } else { crosses };
        }
        if now < self.vault.number(MARK_HALT_UNTIL).unwrap_or(0) {
            return no("tecDEALING_HALTED", "dealing is halted");
        }
        if self.kind() == 1 && self.vault.number(REDEMPTION_DATE).is_some_and(|d| now >= d) {
            return denied("the vault pays back");
        }
        if let Some(Waiting { mandate: Some(list), .. }) = &next {
            if !list.iter().any(|e| e.asset == position) {
                return denied("a mandate that waits drops it");
            }
        }
        if self.vault.decimal(ASSETS_AVAILABLE).is_some_and(|has| most.number() > has) {
            return short("more than the vault has available");
        }
        crosses
    }

    fn mark(&self, top: &[Field<'_>], account: &[u8; 20], m: &Entry) -> Said {
        let Some(r) = roles(m, self.l.now) else { return Some(NO_TIME) };
        if r[1] != Some(*account) {
            return denied("not the valuer");
        }
        let position = value(top, ASSET).and_then(asset).and_then(|a| self.l.read(&position_key(&self.id, &a), LT_POSITION));
        if position.is_none() { no("tecNO_ENTRY", "the vault does not hold it") } else { no("tesSUCCESS", "valued") }
    }

    /// `freeCover`: the manager's cover less what must stay for what the vault has out. None: not counted.
    fn free_cover(&self, m: &Entry) -> Option<Number> {
        let has = m.decimal(COVER_AVAILABLE)?;
        if self.vault.number(MANAGED_POSITION_COUNT).unwrap_or(0) == 0 {
            return Some(has);
        }
        // `vaultPositionsValue`: each holding at its mark, in the vault's own asset.
        let mut worth = Number::ZERO;
        for e in own_mandate(m) {
            let Some(p) = self.l.read(&position_key(&self.id, &e.asset), LT_POSITION) else { continue };
            let held = if e.asset == HeldAsset::Xrp { return None } else { self.l.holds(&self.pool, &e.asset)? };
            let at = held.number().mul(p.decimal(MARK_PRICE)?, Downward).ok()?;
            worth = worth.add(Amount::from_number(self.held, at, Downward).ok()?.number(), ToNearest).ok()?;
        }
        let n = |v: u32| Number::new(i64::from(v), 0, ToNearest).ok();
        let must = worth.mul(n(m.number(COVER_RATE_MINIMUM).unwrap_or(0))?, Upward).ok()?.div(n(UNITY)?, Upward).ok()?;
        has.sub(must, ToNearest).ok()
    }

    fn cover(&self, top: &[Field<'_>], account: &[u8; 20], m: &Entry) -> Said {
        let (l, own) = (self.l, flags(top) & OWN);
        let (Some(a), Some(desk)) = (value(top, AMOUNT).and_then(amount), m.account(ACCOUNT)) else {
            return Some(Unknown("the cover is not read"));
        };
        let short = |why| no("tecINSUFFICIENT_FUNDS", why);
        let uncounted = Some(Unknown("the cover that must stay is not counted"));
        if own & TF_CLAWBACK != 0 {
            if issuer(&self.held) != Some(*account) {
                return denied("not the issuer of what the vault holds");
            }
            if a.asset != self.held {
                return no("tecWRONG_ASSET", "not what the vault holds");
            }
            match self.free_cover(m) {
                None => return uncounted,
                Some(free) if free <= Number::ZERO => return short("no cover is free"),
                Some(_) => {}
            }
            let may = match &self.held {
                HeldAsset::Mpt(t) => {
                    l.read(&keylet::mpt_issuance_key(t).0, LT_ISSUANCE).is_some_and(|t| t.flags() & LSF_MPT_CAN_CLAWBACK != 0)
                }
                _ => {
                    let f = l.root(account).map_or(0, |r| r.flags());
                    f & LSF_ALLOW_TRUST_LINE_CLAWBACK != 0 && f & LSF_NO_FREEZE == 0
                }
            };
            return if may { no("tesSUCCESS", "clawed back") } else { denied("the issuer may not claw back") };
        }
        let Some(r) = roles(m, l.now) else { return Some(NO_TIME) };
        if r[0] != Some(*account) {
            return denied("not the manager");
        }
        if a.asset != self.held {
            return no("tecWRONG_ASSET", "not what the vault holds");
        }
        let xrp = self.held == HeldAsset::Xrp;
        if own & TF_DEPOSIT != 0 {
            let refused = l.not_transferable(&a.asset, account, &desk)?.or(l.not_deposited(account, &desk, &a.asset)?);
            if let Some(code) = refused.or(l.not_authorized(account, &a.asset, AuthType::StrongAuth)?) {
                return no(code, "the manager may not move it to its cover");
            }
            let lacks = if xrp {
                l.liquid(account)? < a.mantissa
            } else {
                issuer(&a.asset) != Some(*account) && more(&a, &l.spendable(account, &a.asset)?)
            };
            return if lacks { short("less than it stakes") } else { no("tesSUCCESS", "staked") };
        }
        match self.free_cover(m) {
            None => return uncounted,
            Some(free) if a.number() > free => return short("more than is free"),
            Some(_) => {}
        }
        if let Some(code) = self.not_paid(&desk, account, &a.asset)? {
            return no(code, "the manager may not have it back");
        }
        let lacks = if xrp { l.liquid(&desk)? < a.mantissa } else { more(&a, &l.spendable(&desk, &a.asset)?) };
        if lacks {
            return short("more than its cover's account has");
        }
        if l.has_place(account, &a.asset) { no("tesSUCCESS", "taken back") } else { Some(Unknown("the manager has no line or holding of it yet")) }
    }

    /// The code that stops a pseudo-account paying `to`: authorization, a place for it, a freeze.
    fn not_paid(&self, from: &[u8; 20], to: &[u8; 20], a: &HeldAsset) -> Option<Option<&'static str>> {
        let l = self.l;
        if matches!(a, HeldAsset::Iou { .. }) {
            if let Some(code) = l.not_transferable(a, from, to)? {
                return Some(Some(code));
            }
        }
        if let Some(code) = l.not_authorized(to, a, AuthType::WeakAuth)? {
            return Some(Some(code));
        }
        if !l.has_place(to, a) {
            if let Some(code) = l.not_added(a)? {
                return Some(Some(code));
            }
        }
        l.not_withdrawn(from, to, a)
    }

    fn claim(&self, account: &[u8; 20], m: &Entry) -> Said {
        let (Some(r), Some(now)) = (roles(m, self.l.now), self.l.now) else { return Some(NO_TIME) };
        if r[0] != Some(*account) {
            return denied("not the manager");
        }
        // `checkVaultMarks`.
        if now < self.vault.number(MARK_HALT_UNTIL).unwrap_or(0) {
            return no("tecDEALING_HALTED", "dealing is halted");
        }
        let fresh = m.number(MARK_STALE_AFTER).unwrap_or(0);
        let stale = |e: &Allowed| {
            let marked = self.l.read(&position_key(&self.id, &e.asset), LT_POSITION).map(|p| p.number(LAST_MARK_TIME).unwrap_or(0));
            marked.is_some_and(|t| now.saturating_sub(t) > fresh)
        };
        if own_mandate(m).iter().any(stale) {
            return no("tecSTALE_MARK", "what the vault holds was valued too long ago");
        }
        if let Some(code) = self.not_paid_fees(account)? {
            return no(code, "the manager may not be paid in it");
        }
        Some(Unknown("what the fees come to is not worked out"))
    }

    /// The same without the question whether it moves between the two, which this type does not ask.
    fn not_paid_fees(&self, to: &[u8; 20]) -> Option<Option<&'static str>> {
        let l = self.l;
        if let Some(code) = l.not_authorized(to, &self.held, AuthType::WeakAuth)? {
            return Some(Some(code));
        }
        if !l.has_place(to, &self.held) {
            if let Some(code) = l.not_added(&self.held)? {
                return Some(Some(code));
            }
        }
        l.not_withdrawn(&self.pool, to, &self.held)
    }

    fn delete(&self, account: &[u8; 20], m: &Entry) -> Said {
        if self.vault.account(OWNER) != Some(*account) {
            return denied("not the vault's owner");
        }
        let cover = m.value(COVER_AVAILABLE).is_some_and(|c| !sign(c).1);
        if self.vault.number(MANAGED_POSITION_COUNT).unwrap_or(0) != 0 || cover {
            return no("tecHAS_OBLIGATIONS", "the vault holds something for it, or its cover is there");
        }
        no("tesSUCCESS", "let go")
    }
}

/// The manager's entry, the vault's, and the position it names.
pub(super) fn writes(top: &[Field<'_>]) -> Vec<[u8; 32]> {
    let Some(id) = hash(top, VAULT_ID) else { return Vec::new() };
    let position = value(top, ASSET).and_then(asset).map(|a| position_key(&id, &a));
    [manager_key(&id), id].into_iter().chain(position).collect()
}
