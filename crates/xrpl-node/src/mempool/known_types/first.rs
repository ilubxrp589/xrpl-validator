//! The first checks of the types whose transactors in `xrpl_ledger::tx` leave them out: a transaction that fails one never
//! gets into a ledger, so applying ledgers does not need them. As in XRPLF's code of AlphaNet's build, type by type
//! (`src/libxrpl/tx/transactors/*`), in its order; for all of these but the sponsorships rippled 3.5.0 has the same.

use serde_json::{Map, Value};
use xrpl_ledger::tx::mpt::HeldAsset;
use xrpl_ledger::tx::st_number::Amount;

use super::super::amount::{amount, asset, issuer, more};
use super::super::own_rules::is_bad_currency;
use super::super::stobject::{get, Field};
use super::{bytes, flags, number, off};

type Checked = Result<(), &'static str>;

const NOBODY: &str = "rrrrrrrrrrrrrrrrrrrrrhoLvTp";
const NO_ACCOUNT: &str = "rrrrrrrrrrrrrrrrrrrrBZbvji";
const FULL_RATE: i64 = 1_000_000_000;
/// The most XRP a transaction may name (`STAmount::kMaxNativeN`), and the most of a token there can be.
const MOST_DROPS: u64 = 100_000_000_000_000_000;
const MOST_TOKENS: u64 = 0x7FFF_FFFF_FFFF_FFFF;

/// `code`, if `wrong`.
fn no(wrong: bool, code: &'static str) -> Checked {
    if wrong { Err(code) } else { Ok(()) }
}

struct T<'a> {
    tx: &'a Map<String, Value>,
    top: &'a [Field<'a>],
}

impl<'a> T<'a> {
    fn has(&self, f: &str) -> bool {
        self.tx.contains_key(f)
    }
    fn n(&self, f: &str) -> Option<i64> {
        number(self.tx, f)
    }
    fn who(&self, f: &str) -> Option<&str> {
        self.tx.get(f)?.as_str()
    }
    fn me(&self) -> Option<&str> {
        self.who("Account")
    }
    fn flag(&self, f: u32) -> bool {
        flags(self.tx) & f != 0
    }
    fn list(&self, f: &str) -> Option<&Vec<Value>> {
        self.tx.get(f)?.as_array()
    }
    fn zero(&self, f: &str) -> bool {
        bytes(self.tx, f).is_some_and(|v| v.iter().all(|b| *b == 0))
    }
    /// How long a field is that is there.
    fn long(&self, f: &str) -> Option<usize> {
        bytes(self.tx, f).map(|v| v.len())
    }
    fn raw(&self, f: &str) -> Option<&'a [u8]> {
        let d = crate::numbering::alphanet().field(f)?;
        get(self.top, u8::try_from(d.type_code).ok()?, u8::try_from(d.field_code).ok()?).map(|x| x.value)
    }
    fn amount(&self, f: &str) -> Option<Amount> {
        amount(self.raw(f)?)
    }
    fn asset(&self, f: &str) -> Option<HeldAsset> {
        asset(self.raw(f)?)
    }
    /// A token where only `MPTokensV2` allows one.
    fn a_token_too_soon(&self, amounts: &[&str], assets: &[&str]) -> Checked {
        let token = |a: Option<HeldAsset>| matches!(a, Some(HeldAsset::Mpt(_)));
        let any = amounts.iter().any(|f| token(self.amount(f).map(|a| a.asset))) || assets.iter().any(|f| token(self.asset(f)));
        no(any && off("MPTokensV2"), "temDISABLED")
    }
    /// `credentials::checkFields`.
    fn credentials(&self) -> Checked {
        let Some(ids) = self.list("CredentialIDs") else { return Ok(()) };
        no(off("Credentials"), "temDISABLED")?;
        no(!(1..=8).contains(&ids.len()) || twice(ids) || (!off("fixCleanup3_4_0") && ids.iter().any(is_zero)), "temMALFORMED")
    }
}

fn is_zero(id: &Value) -> bool {
    id.as_str().is_some_and(|s| s.bytes().all(|b| b == b'0'))
}

fn twice(list: &[Value]) -> bool {
    list.iter().enumerate().any(|(i, v)| list[..i].contains(v))
}

/// Zero, or below it.
fn nothing(a: &Amount) -> bool {
    a.mantissa == 0 || a.negative
}

/// `!isLegalNet`.
fn too_much_xrp(a: &Amount) -> bool {
    a.asset == HeldAsset::Xrp && a.mantissa > MOST_DROPS
}

/// `credentials::checkArray`.
fn listed(list: Option<&Vec<Value>>, most: usize) -> Checked {
    let list = list.map(Vec::as_slice).unwrap_or_default();
    no(list.is_empty(), "temARRAY_EMPTY")?;
    no(list.len() > most, "temARRAY_TOO_LARGE")?;
    for (i, c) in list.iter().enumerate() {
        let c = c.as_object().and_then(|o| o.values().next());
        let of = |f: &str| c.and_then(|c| c.get(f)).and_then(Value::as_str).unwrap_or_default();
        no(of("Issuer") == NOBODY, "temINVALID_ACCOUNT_ID")?;
        no(!(2..=128).contains(&of("CredentialType").len()) || list[..i].contains(&list[i]), "temMALFORMED")?;
    }
    Ok(())
}

/// The amount of an escrow or a channel, `code` where tokens may not be there.
fn locked(a: Option<Amount>, tokens: Checked) -> Checked {
    let Some(a) = a else { return Ok(()) };
    if a.asset != HeldAsset::Xrp {
        tokens?;
    }
    no(nothing(&a) || (matches!(a.asset, HeldAsset::Mpt(_)) && a.mantissa > MOST_TOKENS), "temBAD_AMOUNT")?;
    no(is_bad_currency(&a.asset), "temBAD_CURRENCY")
}

/// `tokenOfferCreatePreflight`: an offer for an NFT, `selling` it or not.
fn nft_offer(t: &T<'_>, nft_flags: u16, selling: bool) -> Checked {
    const ONLY_XRP: u16 = 2;
    let Some(a) = t.amount("Amount") else { return Ok(()) };
    no(a.negative && a.mantissa != 0, "temBAD_AMOUNT")?;
    no(is_bad_currency(&a.asset) && !off("fixCleanup3_4_0"), "temBAD_CURRENCY")?;
    no(a.asset != HeldAsset::Xrp && (nft_flags & ONLY_XRP != 0 || a.mantissa == 0), "temBAD_AMOUNT")?;
    no(!selling && a.mantissa == 0, "temBAD_AMOUNT")?;
    no(t.n("Expiration") == Some(0), "temBAD_EXPIRATION")?;
    no(t.has("Owner") == selling || (t.has("Owner") && t.who("Owner") == t.me()), "temMALFORMED")?;
    no(t.has("Destination") && t.who("Destination") == t.me(), "temMALFORMED")
}

fn account_set(t: &T<'_>) -> Checked {
    const AUTHORIZED_MINTER: i64 = 10;
    let (set, clear) = (t.n("SetFlag").unwrap_or(0), t.n("ClearFlag").unwrap_or(0));
    no(set != 0 && set == clear, "temINVALID_FLAG")?;
    // RequireAuth, RequireDest, DisallowXRP: each by its flag here or its number there.
    for (on, off, n) in [(0x0004_0000, 0x0008_0000, 2), (0x0001_0000, 0x0002_0000, 1), (0x0010_0000, 0x0020_0000, 3)] {
        no((t.flag(on) || set == n) && (t.flag(off) || clear == n), "temINVALID_FLAG")?;
    }
    no(t.n("TransferRate").is_some_and(|r| r != 0 && !(FULL_RATE..=2 * FULL_RATE).contains(&r)), "temBAD_TRANSFER_RATE")?;
    no(t.n("TickSize").is_some_and(|s| s != 0 && !(3..=16).contains(&s)), "temBAD_TICK_SIZE")?;
    no(t.long("Domain").is_some_and(|n| n > 256), "telBAD_DOMAIN")?;
    let minter = t.has("NFTokenMinter");
    no((set == AUTHORIZED_MINTER && !minter) || (clear == AUTHORIZED_MINTER && minter), "temMALFORMED")
}

fn signer_list(t: &T<'_>) -> Checked {
    let quorum = t.n("SignerQuorum").unwrap_or(0);
    let Some(list) = t.list("SignerEntries") else { return no(quorum != 0, "temMALFORMED") };
    no(quorum == 0 || !(1..=32).contains(&list.len()), "temMALFORMED")?;
    let of = |e: &'_ Value| {
        let e = e.get("SignerEntry");
        let account = e.and_then(|e| e.get("Account")).cloned();
        (account, e.and_then(|e| e.get("SignerWeight")).and_then(Value::as_i64).unwrap_or(0))
    };
    let all: Vec<_> = list.iter().map(of).collect();
    no((1..all.len()).any(|i| all[..i].iter().any(|e| e.0 == all[i].0)), "temBAD_SIGNER")?;
    // xrpld walks them by account: which of these two it says first is the lower account's.
    no(all.iter().any(|e| e.1 <= 0), "temBAD_WEIGHT")?;
    no(all.iter().any(|e| e.0.as_ref().and_then(Value::as_str) == t.me()), "temBAD_SIGNER")?;
    no(all.iter().map(|e| e.1).sum::<i64>() < quorum, "temBAD_QUORUM")
}

fn payment(t: &T<'_>) -> Checked {
    const DIRECT_NOT: u32 = 0x0001_0000;
    const PARTIAL: u32 = 0x0002_0000;
    const LIMIT: u32 = 0x0004_0000;
    const SPONSORED: u32 = 0x0008_0000;
    let Some(to) = t.amount("Amount") else { return Ok(()) };
    let token = matches!(to.asset, HeldAsset::Mpt(_));
    let one_token_only = off("MPTokensV2");
    no(token && off("MPTokensV1"), "temDISABLED")?;
    no(t.has("DomainID") && off("PermissionedDEX"), "temDISABLED")?;
    if t.flag(SPONSORED) {
        no(off("Sponsor"), "temDISABLED")?;
        no(t.flag(DIRECT_NOT | PARTIAL | LIMIT), "temINVALID_FLAG")?;
        no(t.has("SendMax") || t.has("Paths"), "temINVALID")?;
        no(to.asset != HeldAsset::Xrp, "temBAD_AMOUNT")?;
    }
    no(one_token_only && token && t.has("Paths"), "temMALFORMED")?;
    no(t.zero("DomainID") && !off("fixCleanup3_2_0"), "temMALFORMED")?;
    let most = t.amount("SendMax");
    let from = most.as_ref().unwrap_or(&to);
    let sends_a_token = matches!(from.asset, HeldAsset::Mpt(_));
    no(one_token_only && ((token && from.asset != to.asset) || (!token && sends_a_token)), "temMALFORMED")?;
    let xrp = from.asset == HeldAsset::Xrp && to.asset == HeldAsset::Xrp;
    no(too_much_xrp(&to) || too_much_xrp(from), "temBAD_AMOUNT")?;
    no(t.who("Destination") == Some(NOBODY), "temDST_NEEDED")?;
    no(most.as_ref().is_some_and(nothing) || nothing(&to), "temBAD_AMOUNT")?;
    no(is_bad_currency(&from.asset) || is_bad_currency(&to.asset), "temBAD_CURRENCY")?;
    // `equalTokens`: an issued currency by its code alone.
    let same = match (&from.asset, &to.asset) {
        (HeldAsset::Iou { currency: a, .. }, HeldAsset::Iou { currency: b, .. }) => a == b,
        (a, b) => a == b,
    };
    no(t.me() == t.who("Destination") && same && !t.has("Paths"), "temREDUNDANT")?;
    no(xrp && most.is_some(), "temBAD_SEND_XRP_MAX")?;
    let plain = xrp || (one_token_only && token);
    no(plain && t.has("Paths"), "temBAD_SEND_XRP_PATHS")?;
    no(xrp && t.flag(PARTIAL), "temBAD_SEND_XRP_PARTIAL")?;
    no(plain && t.flag(LIMIT), "temBAD_SEND_XRP_LIMIT")?;
    no(plain && t.flag(DIRECT_NOT), "temBAD_SEND_XRP_NO_DIRECT")?;
    if let Some(least) = t.amount("DeliverMin") {
        let bad = !t.flag(PARTIAL) || too_much_xrp(&least) || nothing(&least) || least.asset != to.asset || more(&least, &to);
        no(bad, "temBAD_AMOUNT")?;
    }
    t.credentials()
}

fn offer(t: &T<'_>) -> Checked {
    const AT_ONCE: u32 = 0x0002_0000;
    const OR_NOT: u32 = 0x0004_0000;
    const HYBRID: u32 = 0x0010_0000;
    no(t.has("DomainID") && off("PermissionedDEX"), "temDISABLED")?;
    t.a_token_too_soon(&["TakerPays", "TakerGets"], &[])?;
    no(t.flag(HYBRID) && !t.has("DomainID"), "temINVALID_FLAG")?;
    no(t.zero("DomainID") && !off("fixCleanup3_2_0"), "temMALFORMED")?;
    no(t.flag(AT_ONCE) && t.flag(OR_NOT), "temINVALID_FLAG")?;
    no(t.n("Expiration") == Some(0), "temBAD_EXPIRATION")?;
    no(t.n("OfferSequence") == Some(0), "temBAD_SEQUENCE")?;
    let (Some(pays), Some(gets)) = (t.amount("TakerPays"), t.amount("TakerGets")) else { return Ok(()) };
    no(too_much_xrp(&pays) || too_much_xrp(&gets), "temBAD_AMOUNT")?;
    no(pays.asset == HeldAsset::Xrp && gets.asset == HeldAsset::Xrp, "temBAD_OFFER")?;
    no(nothing(&pays) || nothing(&gets), "temBAD_OFFER")
}

/// The end of an offer's checks, past AlphaNet's MinQuantity.
pub(super) fn offer_assets(top: &[Field<'_>]) -> Checked {
    let t = T { tx: &Map::new(), top };
    let (Some(pays), Some(gets)) = (t.amount("TakerPays"), t.amount("TakerGets")) else { return Ok(()) };
    no(pays.asset == gets.asset, "temREDUNDANT")?;
    no(is_bad_currency(&pays.asset) || is_bad_currency(&gets.asset), "temBAD_CURRENCY")?;
    let none = |a: &Amount| a.asset != HeldAsset::Xrp && issuer(&a.asset) == Some([0; 20]);
    no(none(&pays) || none(&gets), "temBAD_ISSUER")
}

/// `invalidAMMAsset`, and that it is one of the pool's.
fn pool_asset(a: &HeldAsset, of: Option<&(HeldAsset, HeldAsset)>) -> Checked {
    no(matches!(a, HeldAsset::Mpt(_)) && issuer(a) == Some([0; 20]), "temBAD_MPT")?;
    no(is_bad_currency(a), "temBAD_CURRENCY")?;
    no(of.is_some_and(|(x, y)| a != x && a != y), "temBAD_AMM_TOKENS")
}

/// `invalidAMMAmount`.
fn pool_amount(a: Option<&Amount>, of: Option<&(HeldAsset, HeldAsset)>, zero_too: bool) -> Checked {
    let Some(a) = a else { return Ok(()) };
    pool_asset(&a.asset, of)?;
    no((a.negative && a.mantissa != 0) || (!zero_too && a.mantissa == 0), "temBAD_AMOUNT")
}

/// Deposits and withdrawals: each way takes its own fields. `1`: must be there, `0`: may not; in the order `Amount`,
/// `Amount2`, `EPrice`, the pool's tokens, `TradingFee`; `-`: does not matter.
fn way(t: &T<'_>, ways: &[(u32, &str)], tokens: &str) -> Checked {
    let taken: Vec<_> = ways.iter().filter(|(f, _)| t.flag(*f)).collect();
    let [(_, takes)] = taken[..] else { return Err("temMALFORMED") };
    let fields = ["Amount", "Amount2", "EPrice", tokens, "TradingFee"];
    no(takes.bytes().zip(fields).any(|(want, f)| want != b'-' && (want == b'1') != t.has(f)), "temMALFORMED")
}

fn pool(kind: &str, t: &T<'_>) -> Checked {
    const MOST_FEE: i64 = 1000;
    t.a_token_too_soon(&["Amount", "Amount2"], &["Asset", "Asset2"])?;
    let (a, b) = (t.amount("Amount"), t.amount("Amount2"));
    let of = t.asset("Asset").zip(t.asset("Asset2"));
    let pair = || {
        let Some((x, y)) = &of else { return Ok(()) };
        no(x == y, "temBAD_AMM_TOKENS")?;
        pool_asset(x, None)?;
        pool_asset(y, None)
    };
    let fee = no(t.n("TradingFee").is_some_and(|f| f > MOST_FEE), "temBAD_FEE");
    let one_twice = no(a.as_ref().zip(b.as_ref()).is_some_and(|(a, b)| a.asset == b.asset), "temBAD_AMM_TOKENS");
    match kind {
        "AMMCreate" => {
            one_twice?;
            pool_amount(a.as_ref(), None, false)?;
            pool_amount(b.as_ref(), None, false)?;
            fee
        }
        "AMMDeposit" => {
            const WAYS: [(u32, &str); 6] = [
                (0x0001_0000, "--010"), (0x0008_0000, "100-0"), (0x0010_0000, "110-0"),
                (0x0020_0000, "10010"), (0x0040_0000, "10100"), (0x0080_0000, "1100-"),
            ];
            way(t, &WAYS, "LPTokenOut")?;
            no(t.flag(0x0001_0000) && a.is_some() != b.is_some(), "temMALFORMED")?;
            pair()?;
            one_twice?;
            no(t.amount("LPTokenOut").is_some_and(|l| nothing(&l)), "temBAD_AMM_TOKENS")?;
            let price = t.amount("EPrice");
            pool_amount(a.as_ref(), of.as_ref(), price.is_some())?;
            pool_amount(b.as_ref(), of.as_ref(), false)?;
            if let (Some(a), Some(_)) = (&a, &price) {
                let same = (a.asset.clone(), a.asset.clone());
                pool_amount(price.as_ref(), off("MPTokensV2").then_some(&same), false)?;
            }
            fee
        }
        "AMMWithdraw" => {
            const WAYS: [(u32, &str); 7] = [
                (0x0001_0000, "0001-"), (0x0002_0000, "0000-"), (0x0004_0000, "1000-"), (0x0008_0000, "1000-"),
                (0x0010_0000, "1100-"), (0x0020_0000, "1001-"), (0x0040_0000, "1010-"),
            ];
            way(t, &WAYS, "LPTokenIn")?;
            pair()?;
            one_twice?;
            no(t.amount("LPTokenIn").is_some_and(|l| nothing(&l)), "temBAD_AMM_TOKENS")?;
            let price = t.amount("EPrice");
            pool_amount(a.as_ref(), of.as_ref(), t.flag(0x0004_0000 | 0x0020_0000) || price.is_some())?;
            pool_amount(b.as_ref(), of.as_ref(), false)?;
            pool_amount(price.as_ref(), None, false)
        }
        "AMMVote" => {
            pair()?;
            fee
        }
        "AMMBid" => {
            pair()?;
            pool_amount(t.amount("BidMin").as_ref(), None, false)?;
            pool_amount(t.amount("BidMax").as_ref(), None, false)?;
            let Some(others) = t.list("AuthAccounts") else { return Ok(()) };
            let me = |o: &Value| o.pointer("/AuthAccount/Account").and_then(Value::as_str) == t.me();
            no(others.len() > 4 || (!off("fixAMMv1_3") && (twice(others) || others.iter().any(me))), "temMALFORMED")
        }
        "AMMClawback" => {
            no(t.who("Holder") == t.me(), "temMALFORMED")?;
            let Some((x, y)) = &of else { return Ok(()) };
            no(*x == HeldAsset::Xrp, "temMALFORMED")?;
            no(t.flag(1) && issuer(x) != issuer(y), "temINVALID_FLAG")?;
            let me = get(t.top, 8, 1).and_then(|f| f.value.try_into().ok());
            no(issuer(x) != me, "temMALFORMED")?;
            no(a.is_some_and(|a| a.asset != *x || nothing(&a)), "temBAD_AMOUNT")
        }
        _ => Ok(()),
    }
}

fn sponsorship(t: &T<'_>) -> Checked {
    const SET_FEE: u32 = 0x0001_0000;
    const CLEAR_FEE: u32 = 0x0002_0000;
    const SET_RESERVE: u32 = 0x0004_0000;
    const CLEAR_RESERVE: u32 = 0x0008_0000;
    const DELETE: u32 = 0x0010_0000;
    const CHANGES: u32 = SET_FEE | CLEAR_FEE | SET_RESERVE | CLEAR_RESERVE;
    no((t.flag(SET_FEE) && t.flag(CLEAR_FEE)) || (t.flag(SET_RESERVE) && t.flag(CLEAR_RESERVE)), "temINVALID_FLAG")?;
    no(t.has("CounterpartySponsor") == t.has("Sponsee"), "temMALFORMED")?;
    let sponsor = t.who("CounterpartySponsor").or(t.me());
    no(sponsor == t.who("Sponsee").or(t.me()), "temMALFORMED")?;
    let new = ["FeeAmountDelta", "RemainingOwnerCountDelta", "MaxFee"].iter().any(|f| t.has(f));
    if t.flag(DELETE) {
        no(t.flag(CHANGES), "temINVALID_FLAG")?;
        return no(new, "temMALFORMED");
    }
    no(t.me() != sponsor, "temMALFORMED")?;
    let not_xrp = |a: &Amount| a.asset != HeldAsset::Xrp;
    no(t.amount("FeeAmountDelta").is_some_and(|a| not_xrp(&a) || a.mantissa == 0), "temBAD_AMOUNT")?;
    no(t.amount("MaxFee").is_some_and(|a| not_xrp(&a) || (a.negative && a.mantissa != 0)), "temBAD_AMOUNT")?;
    no(t.n("RemainingOwnerCountDelta") == Some(0), "temINVALID")?;
    no(!new && !t.flag(CHANGES), "temREDUNDANT")
}

fn sponsorship_transfer(t: &T<'_>) -> Checked {
    const END: u32 = 0x0001_0000;
    const CREATE: u32 = 0x0002_0000;
    const REASSIGN: u32 = 0x0004_0000;
    const REAP: u32 = 0x0008_0000;
    const RESERVE: i64 = 2;
    no((flags(t.tx) & (END | CREATE | REASSIGN | REAP)).count_ones() != 1, "temINVALID_FLAG")?;
    let of_oneself = t.has("Sponsee") && t.who("Sponsee") == t.me();
    let (sponsor, sponsee, object) = (t.has("Sponsor"), t.has("Sponsee"), t.has("ObjectID"));
    let taken_over = !off("AccountLeasing") && t.flag(REASSIGN) && !sponsor && sponsee && !object;
    let reserve = t.n("SponsorFlags").unwrap_or(0) & RESERVE != 0;
    if taken_over {
        no(of_oneself, "temMALFORMED")?;
    } else if t.flag(CREATE | REASSIGN) {
        no(!sponsor, "temMALFORMED")?;
        no(!reserve, "temINVALID_FLAG")?;
        no(sponsee, "temMALFORMED")?;
    }
    no(t.flag(END) && (sponsor || of_oneself), "temMALFORMED")?;
    no(t.flag(REAP) && (sponsor || object || !sponsee || of_oneself), "temMALFORMED")?;
    let of_an_account = t.flag(CREATE | REASSIGN) && sponsor && reserve && !object;
    no(of_an_account && !t.has("SponsorSignature"), "temMALFORMED")?;
    no(t.zero("ObjectID") && !off("fixCleanup3_5_0"), "temMALFORMED")
}

fn token(t: &T<'_>) -> Checked {
    const REQUIRE_AUTH: u32 = 0x04;
    const TRANSFER: u32 = 0x20;
    const CONFIDENTIAL: u32 = 0x80;
    let fee = t.n("TransferFee").unwrap_or(0);
    no(fee > 50_000, "temBAD_TRANSFER_FEE")?;
    no(fee > 0 && !t.flag(TRANSFER), "temMALFORMED")?;
    no(fee > 0 && t.flag(CONFIDENTIAL), "temBAD_TRANSFER_FEE")?;
    no(t.has("DomainID") && (t.zero("DomainID") || !t.flag(REQUIRE_AUTH)), "temMALFORMED")?;
    no(t.long("MPTokenMetadata").is_some_and(|n| !(1..=1024).contains(&n)), "temMALFORMED")
}

/// The type's first checks. None: this is not one of the types here.
pub(super) fn checks(kind: &str, tx: &Map<String, Value>, top: &[Field<'_>]) -> Option<Checked> {
    let t = &T { tx, top };
    let to_oneself = t.has("Destination") && t.who("Destination") == t.me();
    let credential = !t.long("CredentialType").is_some_and(|n| (1..=64).contains(&n));
    let uri = t.long("URI").is_some_and(|n| !(1..=256).contains(&n));
    Some((|| match kind {
        "AccountSet" => account_set(t),
        "AccountDelete" => {
            no(to_oneself, "temDST_IS_SRC")?;
            t.credentials()
        }
        "SignerListSet" => signer_list(t),
        "Payment" => payment(t),
        "OfferCreate" => offer(t),
        "OfferCancel" => no(t.n("OfferSequence") == Some(0), "temBAD_SEQUENCE"),
        "TicketCreate" => no(!t.n("TicketCount").is_some_and(|n| (1..=250).contains(&n)), "temINVALID_COUNT"),
        "EscrowCreate" => {
            let a = t.amount("Amount");
            let token = a.as_ref().is_some_and(|a| matches!(a.asset, HeldAsset::Mpt(_)));
            no((t.has("Bytecode") || t.has("Data")) && off("SmartEscrow"), "temDISABLED")?;
            no(token && off("MPTokensV1"), "temDISABLED")?;
            locked(a, no(off("TokenEscrow"), "temBAD_AMOUNT"))?;
            let (cancel, finish) = (t.n("CancelAfter"), t.n("FinishAfter"));
            no(cancel.is_none() && finish.is_none(), "temBAD_EXPIRATION")?;
            no(cancel.zip(finish).is_some_and(|(c, f)| c <= f), "temBAD_EXPIRATION")?;
            no(t.has("Bytecode") && cancel.is_none(), "temBAD_EXPIRATION")?;
            no(finish.is_none() && !t.has("Condition") && !t.has("Bytecode"), "temMALFORMED")?;
            no(t.has("Data") && (!t.has("Bytecode") || t.long("Data") > Some(1024)), "temMALFORMED")?;
            no(t.long("Bytecode").is_some_and(|n| !(1..=200_000).contains(&n)), "temMALFORMED")
        }
        "EscrowFinish" => {
            no(t.has("Gas") && off("SmartEscrow"), "temDISABLED")?;
            no(t.has("Condition") != t.has("Fulfillment"), "temMALFORMED")?;
            no(t.n("Gas").is_some_and(|g| !(1..=2_000_000).contains(&g)), "temBAD_LIMIT")?;
            t.credentials()
        }
        "PaymentChannelCreate" | "PaymentChannelFund" => {
            no(t.zero("Channel") && !off("fixCleanup3_2_0"), "temMALFORMED")?;
            let tokens = no(off("TokenPaychan"), "temBAD_AMOUNT")
                .and_then(|()| no(off("fixCleanup3_2_0") || off("fixTokenEscrowV1"), "temDISABLED"));
            locked(t.amount("Amount"), tokens)?;
            no(to_oneself, "temDST_IS_SRC")
        }
        "CheckCreate" => {
            t.a_token_too_soon(&["SendMax"], &[])?;
            no(to_oneself, "temREDUNDANT")?;
            let most = t.amount("SendMax");
            no(most.as_ref().is_some_and(|a| too_much_xrp(a) || nothing(a)), "temBAD_AMOUNT")?;
            no(most.is_some_and(|a| is_bad_currency(&a.asset)), "temBAD_CURRENCY")?;
            no(t.n("Expiration") == Some(0), "temBAD_EXPIRATION")
        }
        "CheckCash" => {
            t.a_token_too_soon(&["Amount", "DeliverMin"], &[])?;
            no(t.zero("CheckID") && !off("fixCleanup3_3_0"), "temMALFORMED")?;
            no(t.has("Amount") == t.has("DeliverMin"), "temMALFORMED")?;
            let a = t.amount("Amount").or_else(|| t.amount("DeliverMin"));
            no(a.as_ref().is_some_and(|a| too_much_xrp(a) || nothing(a)), "temBAD_AMOUNT")?;
            no(a.is_some_and(|a| is_bad_currency(&a.asset)), "temBAD_CURRENCY")
        }
        "CheckCancel" => no(t.zero("CheckID") && !off("fixCleanup3_3_0"), "temMALFORMED"),
        "DepositPreauth" => {
            let which = ["Authorize", "Unauthorize", "AuthorizeCredentials", "UnauthorizeCredentials"];
            let there: Vec<_> = which.iter().filter(|f| t.has(f)).collect();
            no((t.has(which[2]) || t.has(which[3])) && off("Credentials"), "temDISABLED")?;
            let [one] = there[..] else { return Err("temMALFORMED") };
            if one.ends_with("Credentials") {
                return listed(t.list(one), 8);
            }
            no(t.who(one) == Some(NOBODY), "temINVALID_ACCOUNT_ID")?;
            no(*one == "Authorize" && t.who(one) == t.me(), "temCANNOT_PREAUTH_SELF")
        }
        "TrustSet" => {
            const DEEP: u32 = 0x0040_0000 | 0x0080_0000;
            no(t.flag(DEEP) && off("DeepFreeze"), "temINVALID_FLAG")?;
            let Some(a) = t.amount("LimitAmount") else { return Ok(()) };
            no(a.asset == HeldAsset::Xrp, "temBAD_LIMIT")?;
            no(is_bad_currency(&a.asset), "temBAD_CURRENCY")?;
            no(a.negative && a.mantissa != 0, "temBAD_LIMIT")?;
            let of = t.tx.get("LimitAmount").and_then(|l| l.get("issuer")).and_then(Value::as_str);
            no(matches!(of, Some(NOBODY | NO_ACCOUNT)), "temDST_NEEDED")
        }
        "NFTokenMint" => {
            const TRANSFERABLE: u32 = 8;
            let offered = ["Amount", "Destination", "Expiration"].iter().any(|f| t.has(f));
            no(offered && off("NFTokenMintOffer"), "temDISABLED")?;
            let fee = t.n("TransferFee").unwrap_or(0);
            no(fee > 50_000, "temBAD_NFTOKEN_TRANSFER_FEE")?;
            no(fee > 0 && !t.flag(TRANSFERABLE), "temMALFORMED")?;
            no((t.has("Issuer") && t.who("Issuer") == t.me()) || uri, "temMALFORMED")?;
            no(offered && !t.has("Amount"), "temMALFORMED")?;
            nft_offer(t, (flags(tx) & 0xFFFF) as u16, true)
        }
        "NFTokenCreateOffer" => {
            const SELL: u32 = 1;
            let of = bytes(tx, "NFTokenID").and_then(|id| Some(u16::from_be_bytes(id.get(..2)?.try_into().ok()?)));
            nft_offer(t, of.unwrap_or(0), t.flag(SELL))
        }
        "NFTokenCancelOffer" => {
            let ids = t.list("NFTokenOffers").map(Vec::as_slice).unwrap_or_default();
            no(!(1..=500).contains(&ids.len()) || (!off("fixCleanup3_2_0") && ids.iter().any(is_zero)) || twice(ids), "temMALFORMED")
        }
        "NFTokenAcceptOffer" => {
            let (buy, sell) = (t.has("NFTokenBuyOffer"), t.has("NFTokenSellOffer"));
            no(!buy && !sell, "temMALFORMED")?;
            let Some(fee) = t.amount("NFTokenBrokerFee") else { return Ok(()) };
            no(!buy || !sell || nothing(&fee), "temMALFORMED")?;
            no(is_bad_currency(&fee.asset) && !off("fixCleanup3_4_0"), "temBAD_CURRENCY")
        }
        "NFTokenModify" => no((t.has("Owner") && t.who("Owner") == t.me()) || uri, "temMALFORMED"),
        "NFTokenBurn" | "EscrowCancel" | "DIDDelete" | "OracleDelete" | "MPTokenIssuanceDestroy" | "AMMDelete" => Ok(()),
        "Clawback" => {
            let Some(a) = t.amount("Amount") else { return Ok(()) };
            if let HeldAsset::Mpt(_) = a.asset {
                no(off("MPTokensV1"), "temDISABLED")?;
                no(!t.has("Holder") || t.who("Holder") == t.me(), "temMALFORMED")?;
                return no(a.mantissa > MOST_TOKENS || nothing(&a), "temBAD_AMOUNT");
            }
            no(t.has("Holder"), "temMALFORMED")?;
            let of = tx.get("Amount").and_then(|a| a.get("issuer")).and_then(Value::as_str);
            no(a.asset == HeldAsset::Xrp || of == t.me() || nothing(&a), "temBAD_AMOUNT")
        }
        "DIDSet" => {
            let of = ["URI", "DIDDocument", "Data"].map(|f| t.long(f));
            no(of.iter().all(Option::is_none) || of.iter().all(|n| *n == Some(0)), "temEMPTY_DID")?;
            no(of.iter().any(|n| *n > Some(256)), "temMALFORMED")
        }
        "OracleSet" => {
            let n = t.list("PriceDataSeries").map_or(0, Vec::len);
            no(n == 0, "temARRAY_EMPTY")?;
            no(n > 10, "temARRAY_TOO_LARGE")?;
            let bad = |f: &str, most: usize| t.long(f).is_some_and(|n| n == 0 || n > most);
            no(bad("Provider", 256) || bad("URI", 256) || bad("AssetClass", 16), "temMALFORMED")
        }
        "CredentialCreate" => no(t.who("Subject") == Some(NOBODY) || uri || credential, "temMALFORMED"),
        "CredentialDelete" => {
            no(!t.has("Subject") && !t.has("Issuer"), "temMALFORMED")?;
            no([t.who("Subject"), t.who("Issuer")].contains(&Some(NOBODY)), "temINVALID_ACCOUNT_ID")?;
            no(credential, "temMALFORMED")
        }
        "CredentialAccept" => {
            no(t.who("Issuer") == Some(NOBODY), "temINVALID_ACCOUNT_ID")?;
            no(credential, "temMALFORMED")
        }
        "PermissionedDomainSet" => {
            listed(t.list("AcceptedCredentials"), 10)?;
            no(t.zero("DomainID"), "temMALFORMED")
        }
        "PermissionedDomainDelete" => no(t.zero("DomainID"), "temMALFORMED"),
        "MPTokenAuthorize" => no(t.has("Holder") && t.who("Holder") == t.me(), "temMALFORMED"),
        "MPTokenIssuanceCreate" => token(t),
        "LedgerStateFix" => {
            let (owner, book) = (t.has("Owner"), t.has("BookDirectory"));
            let good = match t.n("LedgerFixType") {
                Some(1) => owner && !book,
                Some(2) => {
                    no(off("fixCleanup3_2_0"), "temDISABLED")?;
                    book && !owner
                }
                _ => return Err("tefINVALID_LEDGER_FIX_TYPE"),
            };
            no(!good, "temINVALID")
        }
        "SponsorshipSet" => sponsorship(t),
        "SponsorshipTransfer" => sponsorship_transfer(t),
        k if k.starts_with("AMM") => pool(k, t),
        _ => Err("not here"),
    })())
    .filter(|r| *r != Err("not here"))
}
