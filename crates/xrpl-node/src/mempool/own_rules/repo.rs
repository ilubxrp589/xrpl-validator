//! `RepoCreate`, `RepoAccept`, `RepoCancel`, `RepoClose` and `RepoDefault` (amendment `Repo`), as AlphaNet's build `c755b98`
//! has them: a seller locks collateral, a buyer pays for it, the seller buys it back with interest before a date or loses it.
//! `RepoCreate.cpp`, `RepoAccept.cpp`, `RepoCancel.cpp`, `RepoClose.cpp`, `RepoDefault.cpp`, `RepoHelpers.cpp`.

use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::{AuthType, HeldAsset};
use xrpl_ledger::tx::number::{Number, NumberError, Rounding::ToNearest, Rounding::Upward};
use xrpl_ledger::tx::st_number::Amount;

use super::super::amount::{amount, illegal, issuer, more, number_rules};
use super::super::stobject::{xrp_drops, Field};
use super::ledger::{can_add, positive, Entry, Ledger};
use super::{hash, index, number, sequence, value, who, Code, Outcome, Unknown, NOT_KNOWN, NO_TIME};
use super::{ACCOUNT, AMOUNT, BALANCE, EXPIRATION, F, FEE};

const TT_CREATE: u16 = 206;
const TT_ACCEPT: u16 = 207;
const TT_CANCEL: u16 = 208;
const TT_CLOSE: u16 = 209;
const LT_REPO: u16 = 0x0203;
const LT_MPT_ISSUANCE: u16 = 0x007E;

const REPO_ID: F = (5, 253);
const COUNTERPARTY: F = (8, 26);
const COLLATERAL: F = (6, 253);
const PRICE: F = (6, 252);
const INTEREST_RATE: F = (2, 65);
const START_DATE: F = (2, 54);
const MATURITY_DATE: F = (2, 243);
const GRACE_PERIOD: F = (2, 56);
const DATA: F = (7, 27);

/// `lending::kMaxInterestRate` (100% in tenths of a basis point), `kMaxRepoDataBytes`, `lending::kSecondsInYear`.
const MAX_INTEREST_RATE: u32 = 100_000;
const MAX_DATA: usize = 256;
const YEAR: i64 = 31_536_000;
const LSF_ALLOW_TRUST_LINE_LOCKING: u32 = 0x4000_0000;
const LSF_MPT_CAN_ESCROW: u32 = 0x08;

/// RepoCreate's. (The other four have none.)
pub(super) fn preflight(top: &[Field<'_>]) -> Result<(), &'static str> {
    if who(top, ACCOUNT) == who(top, COUNTERPARTY) {
        return Err("temMALFORMED");
    }
    let of = |f| value(top, f).and_then(amount);
    let (Some(collateral), Some(price)) = (of(COLLATERAL), of(PRICE)) else { return Ok(()) };
    let bad = |a: &Amount| !positive(a) || illegal(a);
    if bad(&collateral) || bad(&price) || collateral.asset == price.asset {
        return Err("temBAD_AMOUNT");
    }
    let of = |f| number(top, f).unwrap_or(0);
    let maturity = of(MATURITY_DATE);
    if maturity <= of(EXPIRATION) || of(GRACE_PERIOD) > u32::MAX - maturity {
        return Err("temBAD_EXPIRATION");
    }
    if of(INTEREST_RATE) > MAX_INTEREST_RATE {
        return Err("temBAD_AMOUNT");
    }
    if value(top, DATA).is_some_and(|d| d.len() > MAX_DATA) { Err("temMALFORMED") } else { Ok(()) }
}

pub(super) fn apply(top: &[Field<'_>], tt: u16, account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let _scale = number_rules();
    if tt == TT_CREATE {
        return create(top, account, l).unwrap_or(NOT_KNOWN);
    }
    let Some(repo) = hash(top, REPO_ID).and_then(|id| l.read(&id, LT_REPO)) else {
        return Code("tecNO_ENTRY", "no such repo");
    };
    let fee = value(top, FEE).and_then(xrp_drops).unwrap_or(0);
    match (tt, Repo::read(&repo)) {
        (_, None) => Unknown("the repo is not read"),
        (TT_ACCEPT, Some(r)) => accept(account, &r, fee, l).unwrap_or(NOT_KNOWN),
        (TT_CANCEL, Some(r)) => cancel(account, &r, l).unwrap_or(NOT_KNOWN),
        (TT_CLOSE, Some(r)) => close(account, &r, fee, l).unwrap_or(NOT_KNOWN),
        (_, Some(r)) => default(&r, l).unwrap_or(NOT_KNOWN),
    }
}

struct Repo {
    seller: [u8; 20],
    buyer: [u8; 20],
    collateral: Amount,
    price: Amount,
    rate: u32,
    offer_ends: u32,
    start: Option<u32>,
    maturity: u32,
    grace: u32,
    /// What the buyer has still to collect of a repo that is closed.
    owed: Option<Amount>,
}

impl Repo {
    fn read(e: &Entry) -> Option<Repo> {
        Some(Repo {
            seller: e.account(ACCOUNT)?,
            buyer: e.account(COUNTERPARTY)?,
            collateral: e.value(COLLATERAL).and_then(amount)?,
            price: e.value(PRICE).and_then(amount)?,
            rate: e.number(INTEREST_RATE)?,
            offer_ends: e.number(EXPIRATION)?,
            start: e.number(START_DATE),
            maturity: e.number(MATURITY_DATE)?,
            grace: e.number(GRACE_PERIOD)?,
            owed: e.value(AMOUNT).and_then(amount),
        })
    }

    /// `repurchaseAmount`: the price and its interest so far, none past maturity, rounded against the seller.
    fn repurchase(&self, now: u32) -> Option<Amount> {
        let elapsed = now.min(self.maturity).saturating_sub(self.start.unwrap_or(now));
        if self.rate == 0 || elapsed == 0 {
            return Some(self.price);
        }
        let interest = Amount::from_number(self.price.asset, interest(&self.price, self.rate, elapsed).ok()?, Upward).ok()?;
        match self.price.asset {
            HeldAsset::Iou { .. } => self.price.iou_add(interest, Upward).ok(),
            _ => Some(Amount { mantissa: self.price.mantissa.checked_add(interest.mantissa)?, ..self.price }),
        }
    }
}

/// `accruedInterest`: the price, times the seconds, times the yearly rate.
fn interest(price: &Amount, rate: u32, elapsed: u32) -> Result<Number, NumberError> {
    let n = |v: i64| Number::new(v, 0, ToNearest);
    let secs = price.number().mul(n(i64::from(elapsed))?, ToNearest)?;
    secs.mul(n(i64::from(rate))?, ToNearest)?.div(n(i64::from(MAX_INTEREST_RATE))?, ToNearest)?.div(n(YEAR)?, ToNearest)
}

/// `repurchaseFits`: a price in drops or tokens and its interest stay below what there can be of them.
fn fits(price: &Amount, rate: u32, elapsed: u32) -> bool {
    let most = match price.asset {
        HeldAsset::Xrp => 100_000_000_000_000_000,
        HeldAsset::Mpt(_) => i64::MAX,
        HeldAsset::Iou { .. } => return true,
    };
    if rate == 0 || elapsed == 0 {
        return true;
    }
    let total = interest(price, rate, elapsed).and_then(|i| price.number().add(i, Upward));
    total.and_then(|t| Ok(t <= Number::new(most, 0, ToNearest)?)).unwrap_or(false)
}

type Said = Option<Outcome>;

fn no(code: &'static str, why: &'static str) -> Said {
    Some(Code(code, why))
}

fn create(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Said {
    let of = |f| value(top, f).and_then(amount);
    let (Some(collateral), Some(price), Some(buyer)) = (of(COLLATERAL), of(PRICE), who(top, COUNTERPARTY)) else {
        return Some(Unknown("the repo is not read"));
    };
    if l.root(&buyer).is_none() {
        return no("tecNO_DST", "no such counterparty");
    }
    let rate = number(top, INTEREST_RATE).unwrap_or(0);
    if rate != 0 && !matches!(price.asset, HeldAsset::Iou { .. }) {
        let Some(now) = l.now else { return Some(NO_TIME) };
        if !fits(&price, rate, number(top, MATURITY_DATE).unwrap_or(0).saturating_sub(now)) {
            return no("tecPRECISION_LOSS", "the price and its interest are more than there can be");
        }
    }
    if let Some(by) = issuer(&collateral.asset) {
        if by == *account || by == buyer {
            return no("tecNO_PERMISSION", "the collateral is issued by one of the two");
        }
        if l.root(&by).is_none() {
            return no("tecNO_ISSUER", "no such issuer");
        }
        if let Some(refused) = not_collateral(l, account, &buyer, &by, &collateral)? {
            return Some(refused);
        }
    }
    match l.had_reserve(top, account) {
        Some(true) => {}
        Some(false) => return no("tecINSUFFICIENT_RESERVE", "less than the reserve for one more entry"),
        None => return Some(Unknown("the reserve is not known here")),
    }
    if collateral.asset == HeldAsset::Xrp {
        // Asked of the balance before the fee too.
        let (has, reserve) = (l.root(account)?.value(BALANCE).and_then(xrp_drops)?, l.reserve(account, 1)?);
        if has < reserve.saturating_add(collateral.mantissa) {
            return no("tecUNFUNDED", "less XRP above the reserve than it locks");
        }
    }
    no("tesSUCCESS", "a new repo")
}

/// `checkCollateral`: why the seller may not lock it for the buyer (Some(None): it may).
fn not_collateral(l: &Ledger<'_>, seller: &[u8; 20], buyer: &[u8; 20], by: &[u8; 20], a: &Amount) -> Option<Said> {
    let no = |code, why| Some(no(code, why));
    let (kind, frozen) = match &a.asset {
        HeldAsset::Iou { .. } => {
            if l.root(by)?.flags() & LSF_ALLOW_TRUST_LINE_LOCKING == 0 {
                return no("tecNO_PERMISSION", "its issuer does not let it be locked");
            }
            if !l.has_place(seller, &a.asset) {
                return no("tecNO_LINE", "the seller has no line");
            }
            (AuthType::Legacy, "tecFROZEN")
        }
        HeldAsset::Mpt(id) => {
            let Some(t) = l.read(&keylet::mpt_issuance_key(id).0, LT_MPT_ISSUANCE) else {
                return no("tecOBJECT_NOT_FOUND", "no such token");
            };
            if t.flags() & LSF_MPT_CAN_ESCROW == 0 {
                return no("tecNO_PERMISSION", "its issuer does not let it be locked");
            }
            if !l.has_place(seller, &a.asset) {
                return no("tecOBJECT_NOT_FOUND", "the seller has none of the token");
            }
            (AuthType::WeakAuth, "tecLOCKED")
        }
        HeldAsset::Xrp => return Some(None),
    };
    for who in [seller, buyer] {
        if let Some(code) = l.not_authorized(who, &a.asset, kind)? {
            return no(code, "one of the two is not authorized for the collateral");
        }
    }
    if l.is_frozen(seller, &a.asset)? || l.is_frozen(buyer, &a.asset)? {
        return no(frozen, "the collateral is frozen for one of the two");
    }
    if let (HeldAsset::Mpt(_), Some(code)) = (&a.asset, l.not_transferable(&a.asset, seller, buyer)?) {
        return no(code, "the token does not move between the two");
    }
    let has = l.holds(seller, &a.asset)?;
    if more(a, &has) || !positive(&has) {
        return no("tecINSUFFICIENT_FUNDS", "less than the collateral");
    }
    if matches!(a.asset, HeldAsset::Iou { .. }) && !can_add(&has, a) {
        return no("tecPRECISION_LOSS", "the amounts do not add exactly enough");
    }
    Some(None)
}

/// `checkPayment`: why `payer` cannot pay `payee` the amount (Some(None): it can).
fn not_payable(l: &Ledger<'_>, payer: &[u8; 20], payee: &[u8; 20], a: &Amount, fee: u64, kind: AuthType) -> Option<Said> {
    let no = |code, why| Some(no(code, why));
    let frozen = if matches!(a.asset, HeldAsset::Mpt(_)) { "tecLOCKED" } else { "tecFROZEN" };
    if l.is_frozen(payer, &a.asset)? || l.is_deep_frozen(payee, &a.asset)? {
        return no(frozen, "the money is frozen for one of the two");
    }
    for (who, kind) in [(payer, AuthType::Legacy), (payee, kind)] {
        if let Some(code) = l.not_authorized(who, &a.asset, kind)? {
            return no(code, "one of the two is not authorized for the money");
        }
    }
    if let Some(code) = l.not_transferable(&a.asset, payer, payee)? {
        return no(code, "the money does not move between the two");
    }
    let short = if a.asset == HeldAsset::Xrp {
        i128::from(l.liquid(payer)?) - i128::from(fee) < i128::from(a.mantissa)
    } else if issuer(&a.asset) == Some(*payer) {
        false
    } else {
        let has = l.on(|s| xrpl_ledger::tx::holding::account_holds(s, payer, &a.asset, true, true))?;
        more(&l.cost(a, payer, payee)?, &has)
    };
    if short { no("tecINSUFFICIENT_FUNDS", "less than the payer must pay") } else { Some(None) }
}

fn accept(account: &[u8; 20], r: &Repo, fee: u64, l: &Ledger<'_>) -> Said {
    if r.start.is_some() {
        return no("tecREPO_ACTIVE", "it is taken already");
    }
    if r.buyer != *account {
        return no("tecNO_PERMISSION", "offered to another account");
    }
    let Some(now) = l.now else { return Some(NO_TIME) };
    if now >= r.offer_ends {
        return no("tecEXPIRED", "the offer has ended");
    }
    let refused = not_payable(l, account, &r.seller, &r.price, fee, AuthType::StrongAuth)?;
    refused.or(Some(Code("tesSUCCESS", "taken and paid")))
}

/// What is released to `to` arrives, if it has a place for it; one that must be made is not worked out.
fn released(l: &Ledger<'_>, to: &[u8; 20], a: &Amount, why: &'static str) -> Said {
    if let Some(refused) = l.not_released(to, a, true)?.map(|(c, why)| Code(c, why)) {
        return Some(refused);
    }
    Some(if l.has_place(to, &a.asset) { Code("tesSUCCESS", why) } else { Unknown("who gets it has no line or holding of it yet") })
}

fn cancel(account: &[u8; 20], r: &Repo, l: &Ledger<'_>) -> Said {
    if r.start.is_some() {
        return no("tecREPO_ACTIVE", "it is taken");
    }
    if r.seller != *account {
        let Some(now) = l.now else { return Some(NO_TIME) };
        if now < r.offer_ends {
            return no("tecNO_PERMISSION", "not its seller, and it has not ended");
        }
    }
    released(l, &r.seller, &r.collateral, "cancelled")
}

fn close(account: &[u8; 20], r: &Repo, fee: u64, l: &Ledger<'_>) -> Said {
    if let Some(owed) = &r.owed {
        if r.buyer != *account {
            return no("tecNO_PERMISSION", "only the buyer collects");
        }
        return released(l, account, owed, "collected");
    }
    if r.start.is_none() {
        return no("tecREPO_PENDING", "nobody has taken it");
    }
    if r.seller != *account {
        return no("tecNO_PERMISSION", "only the seller buys back");
    }
    let Some(now) = l.now else { return Some(NO_TIME) };
    if u64::from(now) > u64::from(r.maturity) + u64::from(r.grace) {
        return no("tecEXPIRED", "too late to buy back");
    }
    if let Some(refused) = l.not_released(account, &r.collateral, true)?.map(|(c, why)| Code(c, why)) {
        return Some(refused);
    }
    let Some(owed) = r.repurchase(now) else { return Some(Unknown("what is owed is not counted")) };
    // A buyer that may not receive the money does not stop it: it is locked for them, as a payment to its issuer.
    let receives = l.not_authorized(&r.buyer, &owed.asset, AuthType::WeakAuth)?.is_none();
    let payee = if receives { r.buyer } else { issuer(&owed.asset)? };
    if let Some(refused) = not_payable(l, account, &payee, &owed, fee, AuthType::WeakAuth)? {
        return Some(refused);
    }
    if !l.has_place(&r.buyer, &owed.asset) || !receives {
        return Some(Unknown("the buyer has no line or holding of the money yet"));
    }
    released(l, account, &r.collateral, "bought back")
}

fn default(r: &Repo, l: &Ledger<'_>) -> Said {
    if r.start.is_none() {
        return no("tecREPO_PENDING", "nobody has taken it");
    }
    if r.owed.is_some() {
        return no("tecNO_PERMISSION", "it is bought back already");
    }
    let Some(now) = l.now else { return Some(NO_TIME) };
    if u64::from(now) <= u64::from(r.maturity) + u64::from(r.grace) {
        return no("tecTOO_SOON", "the seller may still buy it back");
    }
    released(l, &r.buyer, &r.collateral, "the collateral is the buyer's")
}

/// The repo it makes (`keylet::repo`), or names.
pub(super) fn writes(top: &[Field<'_>], tt: u16, account: &[u8; 20]) -> Option<[u8; 32]> {
    if tt == TT_CREATE {
        return Some(index(b'M', &[account, &sequence(top).to_be_bytes()]));
    }
    hash(top, REPO_ID)
}
