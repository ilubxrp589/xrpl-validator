//! What XRPLF's AlphaNet build checks of its own entries after every transaction (`src/libxrpl/tx/invariants`): fifteen of its `InvariantChecks`
//! that the main network does not have. They speak up only when a transaction left something that its own code should never leave; where XRPLF's
//! has such a slip, the result is `tecINVARIANT_FAILED` there, and has to be here. The firewall's two are in [`super::firewall`]. Each runs where
//! its amendment is on.

use super::managers::{self, mandate, manager_key, position_key};
use super::vaults::plus;
use super::*;
use crate::ledger::invariants::{Change, Ctx, Failure, Invariant};
use crate::tx::st_number::number_field;

type Id = [u8; 20];
type Verdict = Result<(), String>;

/// An entry that the transaction changed: before, and after (of one that is gone, as it went).
struct Kept {
    key: Hash256,
    gone: bool,
    was: Option<Value>,
    now: Value,
}

impl Kept {
    fn is(&self, kind: &str) -> bool {
        self.now["LedgerEntryType"] == kind
    }
    /// Unless it is gone.
    fn stays(&self) -> Option<&Value> {
        (!self.gone).then_some(&self.now)
    }
}

fn never(bad: bool, why: &str) -> Verdict {
    if bad { Err(why.into()) } else { Ok(()) }
}

/// A sum that cannot be made is an exception there, and the check has failed.
fn made<T>(r: Said<T>) -> Result<T, String> {
    r.map_err(|e| format!("a sum could not be made: {e:?}"))
}

fn n(v: &Value, f: &str) -> Number {
    number_field(v, f)
}

fn u(v: &Value, f: &str) -> u32 {
    u32_of(v, f).unwrap_or(0)
}

/// Whether two entries say the same in a field.
fn same(a: &Value, b: &Value, f: &str) -> bool {
    let id = |v: &Value| account(v, f);
    a.get(f) == b.get(f) || id(a).is_some() && id(a) == id(b)
}

fn same_sum(a: Option<Amount>, b: Option<Amount>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.asset == b.asset && a.number() == b.number(),
        (a, b) => a.is_none() && b.is_none(),
    }
}

macro_rules! checks {
    ($($name:ident, $feature:literal, [$($kind:literal),+], $about:literal, $check:ident;)+) => {
        $(
            #[derive(Default)]
            pub struct $name(Vec<Kept>);

            impl Invariant for $name {
                const NAME: &'static str = stringify!($name);
                const ABOUT: &'static str = $about;
                fn visit(&mut self, c: &Change<'_>) {
                    let Some(now) = c.after.or(c.before) else { return };
                    if [$($kind),+].iter().any(|k| now["LedgerEntryType"] == *k) {
                        self.0.push(Kept { key: *c.key, gone: c.is_delete, was: c.before.cloned(), now: now.clone() });
                    }
                }
                fn finalize(&mut self, cx: &Ctx<'_>) -> Verdict {
                    $check(&self.0, cx, &cx.view.sandbox())
                }
            }
        )+

        /// Those whose amendment is on, over one transaction's changes.
        pub(crate) fn run(changes: &[Change<'_>], cx: &Ctx<'_>, out: &mut Vec<Failure>) {
            $(if cx.view.enabled($feature) {
                crate::ledger::invariants::run_one::<$name>(changes, cx, out);
            })+
        }
    };
}

checks! {
    ValidContingentOffers, "OfferQualifiers", ["Offer"], "an all-or-none offer is not taken in part", offers;
    ValidPaymentChannel, "TokenPaychan", ["PayChannel"], "a token channel pays no more than it holds", channels;
    ValidRepo, "Repo", ["Repo"], "a repo keeps its terms", repos;
    ValidSubscription, "Subscription", ["Subscription"], "a subscription's balance and its next time", subscriptions;
    ValidManifestEntry, "OnChainManifests", ["Manifest"], "only SetManifest touches a manifest", manifests_only;
    ValidBeneficiary, "Beneficiary", ["Beneficiary", "SignerList", "AccountRoot"], "who inherits, and since when", heirs;
    ValidTokenIssuance, "TokenIssuance", ["TokenIssuance"], "a token's entry keeps its terms and its cap", issuances;
    ValidCouponSchedule, "CouponPayments", ["CouponSchedule", "MPToken"], "coupons are paid from what was paid in", schedules;
    ValidPQPublicKey, "QuantumUOV", ["PQPublicKey"], "a published key is where its id says", public_keys;
    ValidTransactionProposal, "Cosign", ["Ticket", "TransactionProposal"], "a proposal lives as long as its ticket", asked;
    ValidPerp, "PerpetualFutures",
        ["PerpExchange", "PerpMarket", "MarginAccount", "MarginPosition", "PerpOrder", "AccountRoot", "RippleState", "MPToken"],
        "an exchange's books add up", futures;
    ValidVaultPositions, "ManagedVault", ["VaultPosition", "VaultManager", "Vault"], "a manager keeps to the mandate", positions;
    ValidLease, "AccountLeasing", ["AccountRoot", "Loan"], "a lease's money pays for its accounts", leases;
    ValidVaultAccrual, "VaultContinuousAccrual", ["Vault", "Loan"], "interest by the second is counted by loans only", interest;
    ValidBallot, "ConfidentialVoting", ["Ballot", "BallotVote"], "a ballot counts each vote once", ballots_count;
}

fn offers(all: &[Kept], _: &Ctx<'_>, _: &Sandbox) -> Verdict {
    const ALL_OR_NONE: u32 = 0x0008_0000;
    for c in all {
        let (Some(was), Some(now)) = (&c.was, c.stays()) else { continue };
        let (Some(had), Some(has)) = (amount(was, "TakerGets"), amount(now, "TakerGets")) else { continue };
        let untouched = same_sum(Some(had), Some(has));
        if flags(now) & ALL_OR_NONE != 0 {
            never(!untouched, "an all-or-none offer was taken in part")?;
        } else if let Some(least) = amount(now, "MinQuantity").filter(|_| !untouched) {
            let taken = made(plus(&had, &has.negated()))?.number();
            never(taken < least.number() && taken < had.number(), "less was taken of an offer than it lets go at once")?;
        }
    }
    Ok(())
}

fn channels(all: &[Kept], _: &Ctx<'_>, _: &Sandbox) -> Verdict {
    for c in all {
        let Some(now) = c.stays() else { continue };
        let Some(holds) = amount(now, "Amount").filter(|a| a.asset != HeldAsset::Xrp) else { continue };
        let paid = amount(now, "Balance").filter(|b| b.asset == holds.asset).ok_or("a channel's balance is in another asset")?;
        never(holds.number() < ZERO || paid.number() < ZERO || holds.number() < paid.number(), "a channel paid more than it holds")?;
        let before = c.was.as_ref().map(|w| amount(w, "Balance"));
        never(before.is_some_and(|b| b.is_none_or(|b| b.asset != paid.asset || paid.number() < b.number())), "a channel's balance fell")?;
    }
    Ok(())
}

fn repos(all: &[Kept], cx: &Ctx<'_>, _: &Sandbox) -> Verdict {
    let ends = matches!(cx.tx.tx_type.as_str(), "RepoCancel" | "RepoClose" | "RepoDefault");
    never(all.iter().any(|c| c.gone) && !ends, "a repo was deleted by another transaction")?;
    for c in all {
        let now = &c.now;
        never(account(now, "Account") == account(now, "Counterparty"), "a repo with oneself")?;
        let sum = |v: &Value, f: &str| amount(v, f).ok_or(format!("a repo without {f}"));
        let (secured, price) = (sum(now, "CollateralAmount")?, sum(now, "PurchasePrice")?);
        never(secured.number() <= ZERO || price.number() <= ZERO, "a repo for nothing")?;
        never(secured.asset == price.asset, "a repo secured by what it lends")?;
        never(u(now, "MaturityDate") <= u(now, "Expiration"), "a repo ends before its offer")?;
        let held = amount(now, "Amount");
        never(held.is_some_and(|h| h.asset != price.asset || h.number() < price.number()), "a repo holds less than its price")?;
        let Some(was) = &c.was else { continue };
        never(has(was, "Amount") && !same_sum(amount(was, "Amount"), held), "what a repo holds changed")?;
        let kept = ["Account", "Counterparty"].iter().all(|f| same(was, now, f))
            && ["CollateralAmount", "PurchasePrice"].iter().all(|f| same_sum(amount(was, f), amount(now, f)))
            && ["InterestRate", "MaturityDate", "Expiration", "GracePeriod"].iter().all(|f| u(was, f) == u(now, f));
        never(!kept, "a repo's terms changed")?;
        never(has(was, "StartDate") && u32_of(was, "StartDate") != u32_of(now, "StartDate"), "a repo's start changed")?;
    }
    Ok(())
}

fn subscriptions(all: &[Kept], cx: &Ctx<'_>, _: &Sandbox) -> Verdict {
    for c in all.iter().filter(|_| cx.is_tes()) {
        let Some(now) = c.stays() else { continue };
        let left = amount(now, "Balance").ok_or("a subscription without a balance")?;
        never(left.number() < ZERO, "a subscription's balance is below zero")?;
        never(amount(now, "Amount").is_none_or(|a| a.asset != left.asset), "a subscription's balance is in another asset")?;
        never(account(now, "Account") == account(now, "Destination"), "a subscription to oneself")?;
        let back = c.was.as_ref().is_some_and(|w| u(now, "NextClaimTime") < u(w, "NextClaimTime"));
        never(cx.tx.tx_type == "SubscriptionClaim" && back, "a subscription's next time moved back")?;
    }
    Ok(())
}

fn manifests_only(all: &[Kept], cx: &Ctx<'_>, _: &Sandbox) -> Verdict {
    never(!all.is_empty() && cx.tx.tx_type != "SetManifest", "a manifest was changed by another transaction")
}

fn heirs(all: &[Kept], cx: &Ctx<'_>, _: &Sandbox) -> Verdict {
    const NO_MASTER: u32 = 0x0010_0000;
    const LONGEST: u32 = 10 * 365 * 24 * 60 * 60;
    let set = cx.tx.tx_type == "BeneficiarySet";
    let mut named: [Vec<Option<Id>>; 2] = Default::default();
    let mut stamped: [Vec<Option<Id>>; 2] = Default::default();
    let mut keys_changed = false;
    for c in all {
        let (was, who) = (c.was.as_ref(), account(&c.now, "Account"));
        if c.is("Beneficiary") {
            if c.gone {
                named[1].push(who);
            } else if was.is_none() {
                named[0].push(who);
            }
        } else if c.is("SignerList") {
            keys_changed = true;
        } else {
            keys_changed |= was.is_some_and(|w| !same(w, &c.now, "RegularKey") || (flags(w) ^ flags(&c.now)) & NO_MASTER != 0);
            let at = |v: &Value| u32_of(v, "LastInteraction");
            match (was.and_then(at), c.stays().and_then(at)) {
                (None, Some(_)) => stamped[0].push(who),
                (Some(_), None) => stamped[1].push(who),
                (Some(a), Some(b)) => never(b < a, "an account's last word moved back")?,
                (None, None) => {}
            }
        }
    }
    named.iter_mut().chain(&mut stamped).for_each(|v| v.sort());
    never(named[0] != stamped[0], "who inherits was named without the time of the last word")?;
    never(named[1] != stamped[1], "who inherits went without the time of the last word")?;
    never(!named[1].is_empty() && !set, "who inherits was taken away by another transaction")?;
    never(keys_changed && set, "BeneficiarySet changed an account's keys")?;
    for c in all.iter().filter(|c| c.is("Beneficiary")) {
        never(account(&c.now, "Account") == account(&c.now, "Beneficiary"), "an account inherits from itself")?;
        never(!(1..=LONGEST).contains(&u(&c.now, "TimeLock")), "a time lock of no length, or of more than ten years")?;
        never(c.was.as_ref().is_some_and(|w| !same(w, &c.now, "Account")), "whose heir it is changed")?;
    }
    Ok(())
}

fn issuances(all: &[Kept], cx: &Ctx<'_>, sb: &Sandbox) -> Verdict {
    let made = all.iter().filter(|c| c.was.is_none()).count();
    let gone = all.iter().filter(|c| c.was.is_some() && c.gone).count();
    let (creates, destroys) = (cx.tx.tx_type == "TokenIssuanceCreate", cx.tx.tx_type == "TokenIssuanceDestroy");
    never(made != 0 && !creates, "a token's entry was made by another transaction")?;
    never(gone != 0 && !destroys, "a token's entry was deleted by another transaction")?;
    for c in all {
        let Some(now) = c.stays() else {
            never(!n(c.was.as_ref().unwrap_or(&c.now), "IssuedAmount").is_zero(), "a token's entry was deleted with some of it out")?;
            continue;
        };
        if let Some(was) = &c.was {
            let kept = has(was, "MaximumAmount") == has(now, "MaximumAmount") && n(was, "MaximumAmount") == n(now, "MaximumAmount")
                && u(was, "TokenScale") == u(now, "TokenScale")
                && ["Issuer", "Currency"].iter().all(|f| same(was, now, f))
                && (!has(was, "MPTokenIssuanceID") || same(was, now, "MPTokenIssuanceID"));
            never(!kept, "a token's fixed terms changed")?;
        }
        never(tokens::past(now, sb, n(now, "IssuedAmount")), "more of a token is out than may be")?;
    }
    never(cx.is_tes() && creates && (made, gone) != (1, 0), "TokenIssuanceCreate made no entry")?;
    never(cx.is_tes() && destroys && (gone, made) != (1, 0), "TokenIssuanceDestroy deleted no entry")
}

fn schedules(all: &[Kept], cx: &Ctx<'_>, sb: &Sandbox) -> Verdict {
    const SCHEDULED: u32 = 0x100;
    if !cx.is_tes() {
        return Ok(());
    }
    never(all.iter().any(|c| c.gone && c.is("MPToken") && has(&c.now, "CouponAccrued")), "a coupon that was owed is gone")?;
    let ty = cx.tx.tx_type.as_str();
    let (pays, takes) = (ty == "CouponPay", matches!(ty, "CouponClaim" | "CouponScheduleDelete"));
    let issuance = |v: &Value| token(v).and_then(|t| read(sb, &keylet::mpt_issuance_key(&t), "MPTokenIssuance"));
    let sum = |v: &Value, f: &str| amount(v, f).map_or(ZERO, |a| a.number());
    for c in all {
        let Some(now) = c.stays() else { continue };
        if c.is("CouponSchedule") {
            let pool = sum(now, "PoolAmount");
            never(pool < ZERO, "a coupon pool is below zero")?;
            let Some(was) = &c.was else { continue };
            let (unit_was, unit, pool_was) = (sum(was, "AccruedPerUnit"), sum(now, "AccruedPerUnit"), sum(was, "PoolAmount"));
            never(unit < unit_was || unit != unit_was && !pays, "what a unit has earned changed without a coupon")?;
            never(pool > pool_was && !pays || pool < pool_was && !takes, "a coupon pool changed without a coupon or a claim")?;
            if let Some(iss) = issuance(now).filter(|_| pays) {
                let out = made(DOWN.mul(vaults::whole(dec_field(&iss, "OutstandingAmount")), made(DOWN.sub(unit, unit_was))?))?;
                never(out > made(DOWN.sub(pool, pool_was))?, "a coupon promised more than was paid in")?;
            }
        } else if let Some(was) = &c.was {
            let (had, index) = (amount(was, "CouponIndex"), amount(now, "CouponIndex"));
            let units = dec_field(was, "MPTAmount") + dec_field(was, "LockedAmount");
            if let (Some(had), Some(index)) = (had, index) {
                never(units != 0 && (had.asset != index.asset || index.number() < had.number()), "a holder's place in the coupons moved back")?;
            }
            let bond = || issuance(now).is_some_and(|i| flags(&i) & SCHEDULED != 0);
            never(had.is_some() && index.is_none() && bond(), "a holder's place in the coupons is gone")?;
        }
    }
    Ok(())
}

/// The id of a token that an entry names.
fn token(v: &Value) -> Option<[u8; 24]> {
    hex::decode(v.get("MPTokenIssuanceID")?.as_str()?).ok()?.try_into().ok()
}

fn public_keys(all: &[Kept], _: &Ctx<'_>, sb: &Sandbox) -> Verdict {
    for now in all.iter().filter_map(|c| c.stays().map(|now| (c, now))) {
        let (c, now) = now;
        let data = now["PQPublicKeyData"].as_str().and_then(|d| hex::decode(d).ok()).unwrap_or_default();
        let form = [&[0xF0, u(now, "PQPublicKeyType") as u8], &data[..]].concat();
        never(keys::key(&keys::id_of(&form)) != c.key, "a published key is not where its id says")?;
        never(account(now, "Owner").is_none_or(|o| root(sb, &o).is_none()), "a published key has no owner")?;
    }
    Ok(())
}

fn asked(all: &[Kept], cx: &Ctx<'_>, sb: &Sandbox) -> Verdict {
    const SIGNERS: usize = 32;
    const OF_A_BATCH: usize = 24;
    /// Each names an account, in rising order.
    fn in_order(v: &Value, list: &str, one: &str, most: usize) -> bool {
        let Some(all) = v.get(list).and_then(Value::as_array) else { return true };
        let who: Vec<_> = all.iter().map(|s| s.get(one).and_then(|s| account(s, "Account"))).collect();
        all.len() <= most && who.iter().all(Option::is_some) && who.windows(2).all(|w| w[0] < w[1])
    }
    let signers = |v: &Value| in_order(v, "Signers", "Signer", SIGNERS);
    let (tickets, proposals): (Vec<_>, Vec<_>) = all.iter().partition(|c| c.is("Ticket"));
    let used: Vec<_> = tickets.iter().filter(|c| c.gone).collect();
    let (mut made, mut gone, mut changed, mut with_ticket) = (0, 0, 0, 0);
    for c in &proposals {
        let p = &c.now["ProposedTransaction"];
        match (&c.was, c.gone) {
            (None, _) => made += 1,
            (Some(was), true) => {
                gone += 1;
                let p = &was["ProposedTransaction"];
                let ticket = account(p, "Account").map(|a| keylet::ticket_key(&a, u(p, "TicketSequence")));
                with_ticket += usize::from(used.iter().any(|t| Some(t.key) == ticket));
            }
            _ => changed += 1,
        }
        let beside = ["CounterpartySignature", "SponsorSignature"].iter().filter_map(|f| p.get(*f)).all(signers);
        let of_batch = in_order(p, "BatchSigners", "BatchSigner", OF_A_BATCH)
            && p["BatchSigners"].as_array().into_iter().flatten().all(|s| signers(&s["BatchSigner"]));
        never(!c.gone && !(signers(p) && beside && of_batch), "a proposal's signers are not in order")?;
    }
    let done = usize::from(cx.is_tes());
    let right = match cx.tx.tx_type.as_str() {
        "TransactionProposalCreate" => (made, changed, gone) == (done, 0, 0),
        "TransactionProposalCancel" => (made, changed, with_ticket, gone) == (0, 0, 0, done),
        ty => made == 0 && gone == with_ticket && changed <= if ty == "SponsorshipTransfer" { done } else { 0 },
    };
    never(!right, "a proposal was made, changed or deleted by another transaction")?;
    let left = |t: &&Kept| account(&t.now, "Account").is_some_and(|a| sb.exists(&proposals::key(&a, u(&t.now, "TicketSequence"))));
    never(used.iter().any(|t| left(t)), "a proposal outlived its ticket")
}

/// What an account has of an asset, by its bare entry.
fn bare(sb: &Sandbox, who: &Id, a: &HeldAsset) -> Number {
    match a {
        HeldAsset::Xrp => root(sb, who).map_or(ZERO, |r| int(sponsor::drops(&r, "Balance") as i64)),
        HeldAsset::Iou { .. } => holding::account_holds(sb, who, a, false, false).number(),
        HeldAsset::Mpt(id) => {
            json_at(sb, &keylet::mptoken_key(&keylet::mpt_issuance_key(id), who)).map_or(ZERO, |t| int(dec_field(&t, "MPTAmount") as i64))
        }
    }
}

fn futures(all: &[Kept], _: &Ctx<'_>, sb: &Sandbox) -> Verdict {
    const MOST: usize = 16;
    const SETTLED: u32 = 2;
    let of = |kind: &'static str| all.iter().filter(move |c| c.is(kind));
    let sub = |a, b| made(NEAR.sub(a, b));
    let add = |a, b| made(NEAR.add(a, b));
    let market = |k: &Hash256| read(sb, k, "PerpMarket");
    let lots = |e: &Value, fields: &[&str]| {
        let lot = hash(e, "MarketID").and_then(|k| market(&k)).map(|m| n(&m, "LotSize")).ok_or("a position's market is missing")?;
        fields.iter().try_for_each(|f| never(!made(perps::multiple(n(e, f), lot))?, "a size is not a multiple of the lot"))
    };
    for c in of("PerpExchange").filter(|c| !c.gone) {
        never(["InsuranceFund", "CoverAvailable", "OwnerFees", "BadDebt"].iter().any(|f| n(&c.now, f) < ZERO), "an exchange's fund is below zero")?;
    }
    for c in of("PerpMarket").filter(|c| !c.gone) {
        let fell = |f: &str| c.was.as_ref().is_some_and(|w| n(&c.now, f) < n(w, f));
        never(fell("LossIndexLong") || fell("LossIndexShort"), "a market's loss index fell")?;
    }
    for c in of("MarginAccount") {
        let (a, in_markets) = (&c.now, perps::markets(&c.now));
        let (cash, credit) = (n(a, "Cash"), n(a, "WaterfallCredit"));
        if c.gone {
            never(!cash.is_zero() || !credit.is_zero() || !in_markets.is_empty(), "a margin account was deleted with something in it")?;
            continue;
        }
        never(credit < ZERO || in_markets.is_empty() && cash < ZERO, "a margin account is below zero")?;
        let alone = |k: &Hash256| market(k).is_some_and(|m| flags(&m) & perps::ISOLATED != 0);
        never(in_markets.len() > MOST || in_markets.len() > 1 && in_markets.iter().any(alone), "a margin account has too many markets")?;
    }
    for c in of("MarginPosition") {
        if c.gone {
            never(!n(&c.now, "Size").is_zero() || u(&c.now, "OrderCount") != 0, "a position was deleted with something in it")?;
        } else {
            lots(&c.now, &["Size", "OpenBuy", "OpenSell"])?;
        }
    }
    of("PerpOrder").filter(|c| !c.gone).try_for_each(|c| lots(&c.now, &["Size"]))?;

    // Each exchange that has a part in it: its books, and what its margin accounts have more or less.
    let mut exchanges: std::collections::BTreeMap<[u8; 32], (Option<&Kept>, Number)> = of("PerpExchange").map(|c| (c.key.0, (Some(c), ZERO))).collect();
    for c in of("MarginAccount") {
        let (was, now) = (c.was.as_ref().map_or(ZERO, |w| n(w, "Cash")), c.stays().map_or(ZERO, |a| n(a, "Cash")));
        let x = exchanges.entry(hash(&c.now, "ExchangeID").ok_or("a margin account of no exchange")?.0).or_insert((None, ZERO));
        x.1 = add(x.1, sub(now, was)?)?;
    }
    let mut also = |r: &Value| {
        if let Some(x) = hash(r, "PerpExchangeID") {
            exchanges.entry(x.0).or_insert((None, ZERO));
        }
    };
    of("AccountRoot").filter_map(Kept::stays).for_each(&mut also);
    let sides = |c: &Kept| ["LowLimit", "HighLimit"].map(|f| crate::tx::offer::amount_issuer20(&c.now[f]));
    let holders = of("RippleState").flat_map(sides).chain(of("MPToken").map(|c| account(&c.now, "Account")));
    holders.flatten().filter_map(|id| root(sb, &id)).for_each(|r| also(&r));
    for (k, (change, cash)) in &exchanges {
        if change.is_some_and(|c| c.gone) {
            continue;
        }
        let x = change.map(|c| c.now.clone()).or_else(|| read(sb, &Hash256(*k), "PerpExchange")).ok_or("an exchange is missing")?;
        let mut sum = n(&x, "CashTotal");
        for f in ["InsuranceFund", "CoverAvailable", "OwnerFees", "SettlementBalance"] {
            sum = add(sum, n(&x, f))?;
        }
        never(n(&x, "AssetsTotal") != sub(sum, n(&x, "BadDebt"))?, "an exchange's books do not add up")?;
        let was = change.map_or(n(&x, "CashTotal"), |c| c.was.as_ref().map_or(ZERO, |w| n(w, "CashTotal")));
        never(sub(n(&x, "CashTotal"), was)? != *cash, "an exchange's cash is not its accounts'")?;
        let (who, asset) = (account(&x, "Account").ok_or("an exchange without an account")?, made(perps::asset_of(&x))?);
        never(bare(sb, &who, &asset) != n(&x, "AssetsTotal"), "an exchange does not hold what its books say")?;
    }

    /// What the positions of a market come to: more long, more short, all together, and each one's size before and after.
    #[derive(Default)]
    struct Market<'a> {
        change: Option<&'a Kept>,
        sizes: Vec<(Number, Number)>,
    }
    let mut markets: std::collections::BTreeMap<[u8; 32], Market<'_>> =
        of("PerpMarket").map(|c| (c.key.0, Market { change: Some(c), sizes: Vec::new() })).collect();
    for c in of("MarginPosition") {
        let sizes = (c.was.as_ref().map_or(ZERO, |w| n(w, "Size")), c.stays().map_or(ZERO, |p| n(p, "Size")));
        markets.entry(hash(&c.now, "MarketID").ok_or("a position of no market")?.0).or_default().sizes.push(sizes);
    }
    for (k, m) in &markets {
        if m.change.is_some_and(|c| c.gone) {
            continue;
        }
        let now = m.change.map(|c| c.now.clone()).or_else(|| market(&Hash256(*k))).ok_or("a market is missing")?;
        let was = m.change.map_or(Some(now.clone()), |c| c.was.clone());
        let (mut longs, mut shorts, mut all) = (ZERO, ZERO, ZERO);
        let above = |n: Number| if n > ZERO { n } else { ZERO };
        for (a, b) in &m.sizes {
            all = add(all, sub(*b, *a)?)?;
            longs = add(longs, sub(above(*b), above(*a))?)?;
            shorts = add(shorts, sub(above(b.negated()), above(a.negated()))?)?;
        }
        let more = |f: &str| sub(n(&now, f), was.as_ref().map_or(ZERO, |w| n(w, f)));
        never(more("OpenInterestLong")? != longs || more("OpenInterestShort")? != shorts, "a market's open interest is not its positions'")?;
        if u(&now, "MarketStatus") != SETTLED {
            never(!all.is_zero(), "what one won in a market nobody lost")?;
            never(n(&now, "OpenInterestLong") != n(&now, "OpenInterestShort"), "a market has more long than short")?;
        } else {
            never(m.sizes.iter().any(|(a, b)| a != b && !b.is_zero()), "a position changed in a settled market")?;
            let moved = was.is_some_and(|w| u(&w, "MarketStatus") == SETTLED && n(&w, "IndexPrice") != n(&now, "IndexPrice"));
            never(moved, "a settled market's price changed")?;
        }
    }
    Ok(())
}

fn positions(all: &[Kept], cx: &Ctx<'_>, sb: &Sandbox) -> Verdict {
    if !cx.is_tes() {
        return Ok(());
    }
    let ty = cx.tx.tx_type.as_str();
    let manager = |vault: &Hash256| read(sb, &manager_key(vault), "VaultManager");
    let vault = |k: &Hash256| read(sb, k, "Vault");
    let mut vaults = std::collections::BTreeSet::new();
    let asset_of = |v: &Value| crate::tx::mpt::parse_asset(&v["Asset"]);
    for c in all.iter().filter(|c| c.is("VaultPosition")) {
        let of = hash(&c.now, "VaultID").ok_or("a position of no vault")?;
        vaults.insert(of.0);
        never((c.was.is_none() || c.gone) && ty != "VaultTrade", "a position was opened or closed outside a trade")?;
        let Some(now) = c.stays() else { continue };
        never(n(now, "MarkPrice") <= ZERO || n(now, "CostBasis") < ZERO, "a position without a price")?;
        if let Some(was) = &c.was {
            never(u(now, "LastMarkTime") < u(was, "LastMarkTime"), "a mark's time moved back")?;
            let marked = u(now, "LastMarkTime") != u(was, "LastMarkTime") || n(now, "MarkPrice") != n(was, "MarkPrice");
            never(marked && ty != "VaultMark", "a mark changed outside VaultMark")?;
            never(n(now, "CostBasis") != n(was, "CostBasis") && ty != "VaultTrade", "a position's cost changed outside a trade")?;
        }
        let allowed = manager(&of).is_some_and(|m| mandate(&m).iter().any(|(a, _)| Some(*a) == asset_of(now)));
        never(!allowed, "a position is not in the mandate")?;
    }
    for c in all.iter().filter(|c| c.is("Vault")) {
        let (Some(was), Some(now)) = (&c.was, c.stays()) else { continue };
        let (a, b) = (u(was, "MarkHaltUntil"), u(now, "MarkHaltUntil"));
        never(b < a || a != b && ty != "VaultMark" && ty != "VaultManagerSet", "a vault's halt changed")?;
        if manager(&c.key).is_some() {
            vaults.insert(c.key.0);
        }
    }
    for c in all.iter().filter(|c| c.is("VaultManager")) {
        let Some(m) = c.stays() else { continue };
        let of = hash(m, "VaultID").ok_or("a manager of no vault")?;
        vaults.insert(of.0);
        let [who, valuer, guardian] = managers::ROLES.map(|r| account(m, r));
        let owner = vault(&of).map(|v| account(&v, "Owner"));
        let of_owner = owner.is_some_and(|o| valuer == o || guardian == o);
        never(who == valuer || who == guardian || valuer == guardian || of_owner, "one has two parts in a vault")?;
        if let Some(was) = &c.was {
            let due = has(was, "PendingUpdate") && super::now(sb) >= u(was, "PendingUntil");
            let early = |r: &&str| account(m, r) != account(was, r) && !(due && account(&was["PendingUpdate"], r) == account(m, r));
            never(managers::ROLES.iter().any(|r| early(&r)), "a part in a vault changed before its time")?;
        }
        if let Some(waits) = m.get("PendingUpdate") {
            let tighter = |f: &&str| has(waits, f) && !managers::looser(f, m, waits);
            let mandate_tighter = has(waits, "Mandate") && !managers::wider(&mandate(m), &mandate(waits));
            never(managers::TERMS.iter().any(|f| tighter(&f)) || mandate_tighter, "what binds a manager more is waiting")?;
        }
    }
    for k in vaults.into_iter().map(Hash256) {
        let (Some(v), Some(m)) = (vault(&k), manager(&k)) else { continue };
        let open = mandate(&m).iter().filter(|(a, _)| sb.exists(&position_key(&k, a))).count();
        never(open != u(&v, "ManagedPositionCount") as usize, "a vault's count of positions is another")?;
    }
    let Some(k) = hash(&cx.tx.fields, "VaultID") else { return Ok(()) };
    never(matches!(ty, "VaultDeposit" | "VaultWithdraw") && managers::has_role(sb, &k, &cx.tx.account), "who has a part in a vault dealt in it")?;
    let (Some(v), Some(m)) = (vault(&k), manager(&k).filter(|_| ty == "VaultTrade")) else { return Ok(()) };
    let sides = [amount(&cx.tx.fields, "SendMax"), amount(&cx.tx.fields, "Amount")].map(|a| a.map(|a| a.asset));
    let opens = sides[0] == asset_of(&v);
    let Some(a) = sides[usize::from(opens)] else { return Ok(()) };
    let Some(p) = read(sb, &position_key(&k, &a), "VaultPosition") else { return Ok(()) };
    never(made(managers::held(sb, &v, &a))?.is_zero(), "a trade left a position with nothing in it")?;
    if !opens {
        return Ok(());
    }
    let deployed = made(managers::positions(sb, &k, &v))?;
    never(deployed > n(&m, "DeployedMaximum"), "a trade put out more than it may")?;
    let worth = made(managers::value(sb, &v, &a, &p))?;
    let over = |(b, e): &(HeldAsset, Value)| *b == a && !n(e, "PositionMaximum").is_zero() && worth > n(e, "PositionMaximum");
    never(mandate(&m).iter().any(over), "a trade made a position larger than it may be")?;
    never(made(managers::least_cover(deployed, &m))? > n(&m, "CoverAvailable"), "a trade left too little cover")
}

fn leases(all: &[Kept], cx: &Ctx<'_>, sb: &Sandbox) -> Verdict {
    const DEFAULTED: u32 = 0x0001_0000;
    const REASSIGN: u32 = 0x0004_0000;
    let ty = cx.tx.tx_type.as_str();
    let is_lease = |l: &Value| flags(l) & lease::LEASE != 0;
    let drops = |r: &Value| sponsor::drops(r, "Balance");
    let takes = ty == "SponsorshipTransfer" && flags(&cx.tx.fields) & REASSIGN != 0 && !has(&cx.tx.fields, "Sponsor");
    for c in all.iter().filter(|c| c.is("AccountRoot")) {
        let (was, Some(now)) = (c.was.as_ref(), c.stays()) else { continue };
        if !has(now, "LoanID") {
            let by = account(now, "Sponsor");
            if by.is_some() && was.is_none_or(|w| account(w, "Sponsor") != by) {
                let leased = by.and_then(|by| root(sb, &by)).is_some_and(|s| has(&s, "LoanID"));
                never(leased && (was.is_some() || ty != "Payment"), "a leased account was not made by a payment")?;
            }
            continue;
        }
        let me = account(now, "Account");
        let loan = hash(now, "LoanID").and_then(|k| read(sb, &k, "Loan"));
        never(loan.is_none_or(|l| !is_lease(&l) || account(&l, "Account") != me), "a lease's account without its loan")?;
        let count = u(now, "SponsoringAccountCount");
        let (balance, locked) = (drops(now), fees::reserve_base(sb).saturating_mul(u64::from(count)));
        if let Some(was) = was {
            never(balance < drops(was).min(locked), "a lease's account paid out what its accounts need")?;
            let before = u(was, "SponsoringAccountCount");
            let fair = ty == "Payment" && count == before + 1 && balance == drops(was) && balance >= locked;
            never(count > before && !fair, "a lease pays for an account it cannot")?;
        }
        let owns = ["Sponsor", "SponsoringOwnerCount", "SponsoredOwnerCount"].iter().any(|f| has(now, f))
            || u(now, "OwnerCount") != 0
            || me.is_some_and(|me| sb.exists(&keylet::owner_dir_key(&me)));
        never(owns, "a lease's account owns something")?;
        let by_loan = matches!(ty, "LoanSet" | "LoanPay" | "LoanManage" | "LoanDelete") || takes;
        never(was.is_some_and(|w| drops(w) != balance) && !by_loan, "a lease's money moved by another transaction")?;
    }
    for c in all.iter().filter(|c| c.is("Loan") && (is_lease(&c.now) || c.was.as_ref().is_some_and(is_lease))) {
        let Some(now) = c.stays() else {
            let left = c.was.as_ref().and_then(|w| account(w, "Account")).is_some_and(|id| root(sb, &id).is_some());
            never(left, "a lease is gone and its account is not")?;
            continue;
        };
        never(c.was.as_ref().is_some_and(|w| is_lease(w) != is_lease(now) || !same(w, now, "Account")), "a lease's terms changed")?;
        let claims = ["LeaseClaimVault", "LeaseClaimCover"].map(|f| n(now, f));
        never(claims.iter().any(|c| *c < ZERO || !c.is_zero() && flags(now) & DEFAULTED == 0), "a lease's claims without its default")?;
    }
    Ok(())
}

fn interest(all: &[Kept], cx: &Ctx<'_>, _: &Sandbox) -> Verdict {
    if !cx.is_tes() {
        return Ok(());
    }
    let ty = cx.tx.tx_type.as_str();
    let by_loan = matches!(ty, "LoanSet" | "LoanPay" | "LoanManage" | "LoanDelete");
    let deals = matches!(ty, "VaultDeposit" | "VaultWithdraw" | "VaultClawback");
    let (mut moved, mut accrued) = (false, ZERO);
    for c in all {
        if c.is("Vault") {
            never(c.stays().is_some_and(|v| n(v, "AccrualRate") < ZERO || n(v, "UnearnedInterest") < ZERO), "a vault's interest is below zero")?;
            continue;
        }
        let (was, now) = (c.was.as_ref().map_or(0, |w| u(w, "LastAccrualTime")), u(&c.now, "LastAccrualTime"));
        never(now < was, "a loan's clock moved back")?;
        moved |= now != was;
        let more = made(NEAR.sub(n(&c.now, "AccruedInterest"), c.was.as_ref().map_or(ZERO, |w| n(w, "AccruedInterest"))))?;
        accrued = made(NEAR.add(accrued, more))?;
    }
    never(moved && !by_loan, "a loan was settled by another transaction")?;
    let vaults: Vec<&Kept> = all.iter().filter(|c| c.is("Vault")).collect();
    let before: Vec<&Value> = vaults.iter().filter_map(|c| c.was.as_ref()).collect();
    let after: Vec<&Value> = vaults.iter().filter_map(|c| c.stays()).collect();
    let ([was], [now]) = (&before[..], &after[..]) else { return Ok(()) };
    let differs = |f: &&str| n(was, f) != n(now, f);
    let counted = ["AccrualRate", "UnearnedInterest", "AccrualAnchor"].iter().any(|f| differs(&f));
    never(counted && !by_loan, "a vault's interest changed without a loan")?;
    let (until_was, until) = (u(was, "StruckUntil"), u(now, "StruckUntil"));
    never(until < until_was, "a window's price moved back")?;
    let priced = ["StruckPrice", "StruckDepositPrice"].iter().any(|f| differs(&f));
    let again = ty == "LoanManage" && until == until_was;
    never((priced || until != until_was) && !deals && !again, "a window's price was struck by another transaction")?;
    never(deals && priced && until == until_was, "a window's price was struck twice")?;
    if by_loan && accrual::accrues(was) {
        let cash = made(NEAR.sub(n(now, "AssetsAvailable"), n(was, "AssetsAvailable")))?;
        let cash = if cash > ZERO { cash } else { ZERO };
        let total = n(now, "AssetsTotal");
        let digit = made(vaults::scale_of(total, made(vaults::asset(was))?, NEAR))?;
        let last = Number::from_parts(false, 1, digit, Rounding::ToNearest).map_err(|e| format!("{e:?}"))?;
        let most = made(NEAR.add(made(NEAR.add(accrued, cash))?, last))?;
        never(made(NEAR.sub(total, n(was, "AssetsTotal")))? > most, "a vault counts interest that no clock and no payment brought")?;
    }
    Ok(())
}

fn ballots_count(all: &[Kept], _: &Ctx<'_>, _: &Sandbox) -> Verdict {
    const FINALIZED: u32 = 1;
    let len = |v: &Value, f: &str| v.get(f).and_then(Value::as_array).map(Vec::len);
    let cast: Vec<_> = all.iter().filter(|c| c.is("BallotVote") && c.was.is_none() && !c.gone).map(|c| hash(&c.now, "BallotID")).collect();
    let ballots: Vec<_> = all.iter().filter(|c| c.is("Ballot") && !c.gone).collect();
    for b in &ballots {
        let options = Some(u(&b.now, "OptionCount") as usize);
        never(len(&b.now, "EncryptedTally") != options, "a ballot's tally is not one per option")?;
        never(has(&b.now, "Results") && (flags(&b.now) & FINALIZED == 0 || len(&b.now, "Results") != options), "a ballot's results are not one per option")?;
        let (was, now) = (b.was.as_ref().map_or(0, |w| u(w, "VoteCount")), u(&b.now, "VoteCount"));
        let new = cast.iter().filter(|id| **id == Some(b.key)).count() as u32;
        never(now < was || now - was != new, "a ballot counted other votes than were cast")?;
    }
    never(cast.iter().any(|id| !ballots.iter().any(|b| Some(b.key) == *id)), "a vote was cast that its ballot did not count")
}

#[cfg(test)]
mod tests;
