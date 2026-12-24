//! Feature `pq`, AlphaNet's profile: the first checks (`checkExtraFeatures`, `getFlagsMask`, `preflight`) of the types the
//! main network has too. The rules are the ones the engine applies ledgers with (`xrpl_ledger::tx`, rippled 3.5.0's), run
//! on the transaction alone; what AlphaNet's build adds to 21 of these types is judged here first and then taken out, so
//! that they see a transaction they know. `docs/post-quantum/alphanet-known-types-2026-12-23.md`.

use serde_json::{json, Map, Value};
use xrpl_ledger::ledger::amendments::number_scale_guard;
use xrpl_ledger::ledger::preflight::run_preflight;
use xrpl_ledger::ledger::sandbox::Sandbox;
use xrpl_ledger::ledger::transactor::TxFields;
use xrpl_ledger::tx::dispatch::{get_transactor, is_pseudo};

use super::alphanet_types::applies;
use super::amount::{amount, more};
use super::context::amendment_enabled;
use super::own_rules::empty_ledger;
use super::preflight::is_inner_batch_txn;
use super::stobject::{get, Field};

mod first;
mod refused;
mod result;
pub(crate) mod schema;

pub(crate) use result::{predict, tells};

type Tx = Map<String, Value>;
/// What refuses a transaction before the rest of its type's checks, or else after them.
type Judged = Result<Option<&'static str>, &'static str>;

/// Checked elsewhere in this module's siblings: a Batch and a channel's claim (`preflight.rs`), a delegate's permissions
/// (`authority/delegate.rs`, which knows AlphaNet's).
const ELSEWHERE: [&str; 3] = ["Batch", "PaymentChannelClaim", "DelegateSet"];

const BAD: Judged = Err("temMALFORMED");
const FINE: Judged = Ok(None);

fn off(feature: &str) -> bool {
    amendment_enabled(feature) == Some(false)
}

/// Any of these fields while their amendment is off (`checkExtraFeatures`).
fn gate(tx: &Tx, fields: &[&str], feature: &str) -> Result<(), &'static str> {
    if off(feature) && fields.iter().any(|f| tx.contains_key(*f)) {
        return Err("temDISABLED");
    }
    Ok(())
}

fn number(tx: &Tx, field: &str) -> Option<i64> {
    let v = tx.get(field)?;
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

fn bytes(tx: &Tx, field: &str) -> Option<Vec<u8>> {
    hex::decode(tx.get(field)?.as_str()?).ok()
}

fn flags(tx: &Tx) -> u32 {
    number(tx, "Flags").and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
}

/// These flags out of the transaction, the way the main network's rules know it.
fn without_flags(tx: &mut Tx, theirs: u32) {
    let left = flags(tx) & !theirs;
    tx.insert("Flags".into(), json!(left));
}

fn without(tx: &mut Tx, fields: &[&str]) {
    for f in fields {
        tx.remove(*f);
    }
}

/// `code`, once the main network's checks have nothing to say, if `wrong`.
fn then(wrong: bool, code: &'static str) -> Judged {
    Ok(wrong.then_some(code))
}

/// `featureOfferQualifiers` (`OfferCreate.cpp`): all or none, post only, at least so much.
fn offer(tx: &mut Tx, top: &[Field<'_>]) -> Judged {
    const AT_ONCE: u32 = 0x0002_0000 | 0x0004_0000;
    const SELL: u32 = 0x0008_0000;
    const ALL_OR_NONE: u32 = 0x0020_0000;
    const POST_ONLY: u32 = 0x0040_0000;
    let fl = flags(tx);
    let (all, post, least) = (fl & ALL_OR_NONE != 0, fl & POST_ONLY != 0, tx.contains_key("MinQuantity"));
    if (all || post) && off("OfferQualifiers") {
        return Err("temINVALID_FLAG");
    }
    gate(tx, &["MinQuantity"], "OfferQualifiers")?;
    if (all && fl & AT_ONCE != 0) || (post && fl & (AT_ONCE | SELL) != 0) {
        return Err("temINVALID_FLAG");
    }
    if all && least {
        return BAD;
    }
    without_flags(tx, ALL_OR_NONE | POST_ONLY);
    without(tx, &["MinQuantity"]);
    let read = |t, f| get(top, t, f).and_then(|x| amount(x.value));
    let number = crate::numbering::alphanet().field("MinQuantity");
    let least = number.and_then(|d| read(u8::try_from(d.type_code).ok()?, u8::try_from(d.field_code).ok()?));
    // TakerGets.
    match (least, read(6, 5)) {
        (Some(least), Some(gets)) => {
            then(least.asset != gets.asset || least.mantissa == 0 || least.negative || more(&least, &gets), "temMALFORMED")
        }
        _ => FINE,
    }
}

/// `featureMPTStructuredData`: a schema that says what a token's metadata holds.
fn token(tx: &mut Tx, set: bool) -> Judged {
    gate(tx, &["MPTokenSchema"], "MPTStructuredData")?;
    let Some(schema) = bytes(tx, "MPTokenSchema") else { return FINE };
    let data = bytes(tx, "MPTokenMetadata");
    without(tx, &["MPTokenSchema"]);
    if set {
        if tx.contains_key("Holder") || flags(tx) & 0x3FFF_FFFF != 0 {
            return BAD;
        }
        // A schema is a change like new metadata is.
        tx.entry("MPTokenMetadata").or_insert_with(|| json!("00"));
        return then(!schema.is_empty() && !schema::well_formed(&schema), "temMALFORMED");
    }
    then(!schema::well_formed(&schema) || data.is_some_and(|d| !schema::describes(&schema, &d)), "temMALFORMED")
}

const DEALING: [&str; 6] =
    ["DealingInterval", "DealingWindow", "DepositFee", "RedemptionFee", "RedemptionPeriod", "AccountingMethod"];
const MOST_FEE: i64 = 50_000;

fn too_dear(tx: &Tx) -> bool {
    ["DepositFee", "RedemptionFee"].iter().any(|f| number(tx, f).unwrap_or(0) > MOST_FEE)
}

/// `featureVaultContinuousAccrual` and `featureStructuredCredit` (`VaultCreate.cpp`).
fn vault(tx: &mut Tx) -> Judged {
    const ROLLING: i64 = 2;
    const CASH: i64 = 1;
    const ACCRUAL: i64 = 2;
    gate(tx, &DEALING, "VaultContinuousAccrual")?;
    gate(tx, &["Tranches"], "StructuredCredit")?;
    let n = |f: &str| number(tx, f);
    let rolling = n("VaultKind") == Some(ROLLING);
    let window = if rolling {
        let (interval, open) = (n("DealingInterval").unwrap_or(0), n("DealingWindow").unwrap_or(0));
        !tx.contains_key("SubscriptionDate") || tx.contains_key("RedemptionDate") || open == 0 || open >= interval
    } else {
        tx.contains_key("DealingInterval") || tx.contains_key("DealingWindow")
    };
    // Accrual needs a vault counted in cash by default (`isAccrualAvailable`).
    let no_accrual = off("VaultContinuousAccrual")
        || off("fixCleanup3_4_0")
        || off("LendingProtocolV1_1")
        || amendment_enabled("LendingProtocolV1_2") == Some(true);
    let method = n("AccountingMethod");
    let counted = method.is_some_and(|m| !(CASH..=ACCRUAL).contains(&m) || (m == ACCRUAL && no_accrual));
    let period = tx.contains_key("RedemptionPeriod") && !tx.contains_key("RedemptionFee");
    let parts = tx.get("Tranches").is_some_and(|t| !parts(t));
    let wrong = window || counted || period || too_dear(tx) || parts;
    without(tx, &DEALING);
    without(tx, &["Tranches"]);
    if rolling {
        without(tx, &["VaultKind", "SubscriptionDate", "RedemptionDate"]);
    }
    then(wrong, "temMALFORMED")
}

/// A vault's parts, first to last: one to six, each with a rate up to 100% and less than everything below it.
fn parts(list: &Value) -> bool {
    let Some(list) = list.as_array() else { return false };
    let good = |t: &Value| {
        let Some(t) = t.get("Tranche").and_then(Value::as_object) else { return false };
        !["ShareMPTID", "PrincipalOutstanding", "InterestAccrued"].iter().any(|f| t.contains_key(*f))
            && number(t, "InterestRate").unwrap_or(0) <= 100_000
            && number(t, "SubordinationMinimum").unwrap_or(0) < 100_000
            && bytes(t, "MPTokenMetadata").is_none_or(|m| (1..=1024).contains(&m.len()))
    };
    (1..=6).contains(&list.len()) && list.iter().all(good)
}

fn vault_set(tx: &mut Tx) -> Judged {
    const NEW: [&str; 3] = ["DepositFee", "RedemptionFee", "RedemptionPeriod"];
    gate(tx, &NEW, "VaultContinuousAccrual")?;
    let wrong = too_dear(tx);
    if NEW.iter().any(|f| tx.contains_key(*f)) {
        without(tx, &NEW);
        // A new fee is an update like new data is.
        tx.entry("Data").or_insert_with(|| json!("00"));
    }
    then(wrong, "temMALFORMED")
}

const FIXED_TERMS: [&str; 6] =
    ["CollateralAsset", "LTVInitial", "LTVMaintenance", "LTVLiquidation", "MarginCallPeriod", "LiquidationBonus"];
const PRICES: [&str; 2] = ["PriceOracles", "PriceMaxAge"];

/// `featureLoanCollateral` (`LoanBrokerSet.cpp`): what a broker lends on.
fn broker(tx: &mut Tx) -> Judged {
    let any = |of: &[&str]| of.iter().any(|f| tx.contains_key(*f));
    gate(tx, &FIXED_TERMS, "LoanCollateral")?;
    gate(tx, &PRICES, "LoanCollateral")?;
    let one_of_two = tx.contains_key(PRICES[0]) != tx.contains_key(PRICES[1]);
    let judged = if tx.contains_key("LoanBrokerID") {
        if any(&FIXED_TERMS) || one_of_two {
            Some("temINVALID")
        } else {
            (!prices(tx)).then_some("temMALFORMED")
        }
    } else {
        (!terms(tx) || one_of_two || !prices(tx)).then_some("temMALFORMED")
    };
    without(tx, &FIXED_TERMS);
    without(tx, &PRICES);
    Ok(judged)
}

/// `checkCollateralTerms`.
fn terms(tx: &Tx) -> bool {
    const UNITY: i64 = 100_000;
    let n = |f: &str| number(tx, f).unwrap_or(0);
    let Some(asset) = tx.get("CollateralAsset") else {
        return !FIXED_TERMS.iter().chain(&PRICES).any(|f| tx.contains_key(*f));
    };
    let (first, call, sale, bonus) = (n("LTVInitial"), n("LTVMaintenance"), n("LTVLiquidation"), n("LiquidationBonus"));
    let a_token = asset.get("mpt_issuance_id").is_some();
    bonus <= 15_000
        && first != 0
        && first < call
        && call < sale
        && sale * (UNITY + bonus) < UNITY * UNITY
        && !(a_token && tx.contains_key("PriceOracles"))
}

/// `checkPriceOracles`, past whether both fields are there.
fn prices(tx: &Tx) -> bool {
    let Some(list) = tx.get("PriceOracles").and_then(Value::as_array) else { return true };
    let mut seen = Vec::new();
    let new = |o: &Value| {
        let source = o.get("PriceOracle").map(|o| (o.get("Owner").cloned(), o.get("OracleDocumentID").cloned()));
        source.is_some_and(|s| !seen.contains(&s) && { seen.push(s); true })
    };
    number(tx, "PriceMaxAge") != Some(0) && (1..=5).contains(&list.len()) && list.iter().all(new)
}

/// Whether an amount is above zero, as the codec writes one.
fn above_zero(v: &Value) -> bool {
    let v = v.get("value").unwrap_or(v).as_str().unwrap_or_default();
    !v.starts_with('-') && v.split(['e', 'E']).next().is_some_and(|m| m.bytes().any(|b| (b'1'..=b'9').contains(&b)))
}

fn loan(tx: &mut Tx) -> Judged {
    const LEASE: u32 = 0x0002_0000;
    gate(tx, &["CollateralAmount"], "LoanCollateral")?;
    if flags(tx) & LEASE != 0 && off("AccountLeasing") {
        return Err("temINVALID_FLAG");
    }
    without_flags(tx, LEASE);
    // The second signature's key may be of any kind that is on; it is checked with the signatures (`preflight.rs`).
    if let Some(second) = tx.get_mut("CounterpartySignature").and_then(Value::as_object_mut) {
        let classic = bytes(second, "SigningPubKey").is_none_or(|k| k.is_empty() || (k.len() == 33 && matches!(k[0], 2 | 3 | 0xED)));
        if !classic {
            second.insert("SigningPubKey".into(), json!("0330E7FC9D56BB25D6893BA3F317AE5BCF33B3291BD63DB32654A313222F7FD020"));
        }
    }
    then(tx.remove("CollateralAmount").is_some_and(|a| !above_zero(&a)), "temBAD_AMOUNT")
}

fn loan_pay(tx: &mut Tx) -> Judged {
    const WAYS: u32 = 0x0001_0000 | 0x0002_0000 | 0x0004_0000;
    const SELL: u32 = 0x0020_0000;
    const COLLATERAL: u32 = 0x0008_0000 | 0x0010_0000 | SELL;
    gate(tx, &["DeliverMin"], "LoanCollateral")?;
    let fl = flags(tx);
    if fl & COLLATERAL != 0 && off("LoanCollateral") {
        return Err("temINVALID_FLAG");
    }
    without_flags(tx, COLLATERAL);
    let least = tx.remove("DeliverMin");
    Ok(match least {
        _ if (fl & (WAYS | COLLATERAL)).count_ones() > 1 => Some("temINVALID_FLAG"),
        Some(_) if fl & SELL == 0 => Some("temMALFORMED"),
        Some(v) if !above_zero(&v) => Some("temBAD_AMOUNT"),
        _ => None,
    })
}

fn loan_manage(tx: &mut Tx) -> Judged {
    const CALL: u32 = 0x0008_0000;
    const LEASE: u32 = 0x0010_0000;
    let fl = flags(tx);
    if (fl & CALL != 0 && off("LoanCollateral")) || (fl & LEASE != 0 && off("AccountLeasing")) {
        return Err("temINVALID_FLAG");
    }
    without_flags(tx, CALL | LEASE);
    then(fl & (CALL | LEASE) != 0 && (fl & 0x3FFF_FFFF).count_ones() > 1, "temINVALID_FLAG")
}

const CURVES: [&str; 10] = [
    "CurveType", "TickLower", "TickUpper", "BinID", "PositionID", "PositionLiquidity", "Amplification", "FeeTier", "BinStep", "Shares",
];

/// `featureAMMCurves`: pools whose money sits in price ranges (1), close to one price (2) or in bins (3).
fn pool(tx: &mut Tx, kind: &str) -> Judged {
    const ALL: u32 = 0x0002_0000;
    const SINGLE: u32 = 0x0008_0000;
    const TWO: u32 = 0x0010_0000;
    const WITHDRAW: u32 = 0x007F_0000;
    const DEPOSIT: u32 = 0x00F9_0000;
    const LAST_TICK: i64 = 887_272;
    const LAST_BIN: i64 = 221_818;
    gate(tx, &CURVES, "AMMCurves")?;
    let has = |f: &str| tx.contains_key(f);
    let n = |f: &str| number(tx, f);
    let (curve, fl) = (n("CurveType").unwrap_or(0), flags(tx));
    let steep = n("Amplification").is_some_and(|a| !(1..=5000).contains(&a));
    let mut judged = None;
    let mut some_of_a_bin = false;
    match kind {
        "AMMCreate" => {
            judged = match curve {
                4 => Some("temDISABLED"),
                _ if curve > 3
                    || (curve == 1) != has("FeeTier")
                    || (curve == 2) != has("Amplification")
                    || (curve == 3) != has("BinStep")
                    || n("FeeTier").is_some_and(|t| t > 3)
                    || steep
                    || n("BinStep").is_some_and(|s| ![1, 5, 10, 25, 100].contains(&s)) =>
                {
                    Some("temMALFORMED")
                }
                _ => None,
            };
        }
        "AMMDeposit" => {
            let ticks = has("TickLower") || has("TickUpper");
            let wrong = match curve {
                1 => {
                    let range = n("TickLower").zip(n("TickUpper"));
                    ![TWO, SINGLE].contains(&(fl & DEPOSIT)) || range.is_none_or(|(l, u)| l >= u || l < -LAST_TICK || u > LAST_TICK)
                }
                3 => fl & DEPOSIT != TWO || n("BinID").is_none_or(|b| b.abs() > LAST_BIN) || ticks,
                _ => ticks || has("BinID"),
            };
            judged = wrong.then_some("temMALFORMED");
        }
        "AMMWithdraw" => {
            some_of_a_bin = curve == 3 && has("Shares") && fl & WITHDRAW == 0;
            let wrong = match curve {
                1 => fl & WITHDRAW != ALL || !has("PositionID") || has("Shares"),
                3 => {
                    (fl & WITHDRAW == ALL) == has("Shares")
                        || n("BinID").is_none_or(|b| b.abs() > LAST_BIN)
                        || ["Amount", "Amount2", "EPrice", "LPTokenIn"].iter().any(|f| has(f))
                        || tx.get("Shares").is_some_and(|s| s.as_str().is_some_and(|s| s.bytes().all(|b| b == b'0')))
                }
                _ => ["Shares", "PositionID", "PositionLiquidity", "BinID"].iter().any(|f| has(f)),
            };
            judged = wrong.then_some("temMALFORMED");
        }
        "AMMVote" => judged = steep.then_some("temMALFORMED"),
        _ => {}
    }
    without(tx, &CURVES);
    if some_of_a_bin {
        // The one withdrawal that names no way: to the checks they share it is one of everything.
        let all = flags(tx) | ALL;
        tx.insert("Flags".into(), json!(all));
    }
    Ok(judged)
}

/// AlphaNet's additions to the type, judged and taken out. `None`: a transaction the main network's rules cannot read.
fn additions(tx: &mut Tx, kind: &str, top: &[Field<'_>]) -> Option<Judged> {
    let has = |f: &str| tx.contains_key(f);
    Some(match kind {
        "OfferCreate" => offer(tx, top),
        "MPTokenIssuanceCreate" => token(tx, false),
        // Its confidential keys and proof are `confidential.rs`'s.
        "MPTokenIssuanceSet" if ["IssuerEncryptionKey", "AuditorEncryptionKey", "ZKProof"].iter().any(|f| has(f)) => return None,
        "MPTokenIssuanceSet" => token(tx, true),
        "VaultCreate" => vault(tx),
        "VaultSet" => vault_set(tx),
        "VaultDeposit" | "VaultWithdraw" | "VaultClawback" => {
            let r = gate(tx, &["ShareMPTID"], "StructuredCredit");
            without(tx, &["ShareMPTID"]);
            r.map(|()| None)
        }
        "LoanBrokerSet" => broker(tx),
        "LoanSet" => loan(tx),
        "LoanPay" => loan_pay(tx),
        "LoanManage" => loan_manage(tx),
        "Payment" if has("LoanID") => {
            const SPONSORED: u32 = 0x0008_0000;
            match gate(tx, &["LoanID"], "AccountLeasing") {
                Err(code) => Err(code),
                Ok(()) if flags(tx) & SPONSORED == 0 => BAD,
                Ok(()) => {
                    without(tx, &["LoanID"]);
                    FINE
                }
            }
        }
        k if k.starts_with("AMM") => pool(tx, kind),
        _ => FINE,
    })
}

/// The transaction as the codec writes it, and its type.
fn decoded(top: &[Field<'_>]) -> Option<(Tx, String)> {
    let blob: Vec<u8> = top.iter().flat_map(|x| x.raw.iter().copied()).collect();
    let Ok(Value::Object(tx)) = crate::numbering::decode(&crate::numbering::active(), &blob) else { return None };
    let kind = tx.get("TransactionType")?.as_str()?.to_string();
    Some((tx, kind))
}

/// What the ledger refuses, for good or for now.
pub(crate) fn refusal(top: &[Field<'_>], state: super::sign::State<'_>) -> Result<(), super::preflight::Refusal> {
    use super::{preflight::Refusal, ter};
    let code = decoded(top).filter(|_| applies()).and_then(|(tx, kind)| refused::refusal(&kind, &tx, top, state));
    match code {
        None => Ok(()),
        Some(code) if code.starts_with("tem") || code.starts_with("tef") => Err(Refusal::Invalid(ter::reason(code))),
        Some(code) => Err(Refusal::Held(ter::reason(code))),
    }
}

/// `LoanPay::calculateBaseFee`: what the instalments an amount pays cost (None: not a LoanPay, or not known here).
pub(crate) fn loan_pay_fee(top: &[Field<'_>], tt: u16, state: super::sign::State<'_>, base_fee: u64) -> Option<u64> {
    const LOAN_PAY: u16 = 84;
    const COLLATERAL: u32 = 0x0008_0000 | 0x0010_0000;
    let (tx, _) = decoded(top).filter(|(tx, _)| applies() && tt == LOAN_PAY && flags(tx) & COLLATERAL == 0)?;
    let tx = TxFields::from_json(&Value::Object(tx))?;
    let mut ledger = empty_ledger(Some(super::confidential::parent_close_time()?))?;
    let fee = |l: &xrpl_ledger::ledger::state::LedgerState| {
        let rules = Sandbox::new(l);
        let _scale = number_scale_guard(&rules);
        xrpl_ledger::tx::loan::loan_pay_base_fee(&rules, &tx, base_fee).ok()
    };
    super::own_rules::filled(&mut ledger, state, crate::native_apply::hexify_addresses, fee).0
}

/// `getFlagsMask`, for the types that have one of their own: a flag that is not one of theirs. (What an amendment that is
/// off takes away is each type's.)
fn a_flag_of_nobodys(kind: &str, tt: u16, fl: u32) -> bool {
    const TRUST_LINE: u32 = 4;
    const MUTABLE: u32 = 0x10;
    let (more, less) = match kind {
        // `fixInvalidTxFlags`: until then these took any flag.
        "SignerListSet" | "CredentialCreate" | "CredentialAccept" | "CredentialDelete" if off("fixInvalidTxFlags") => (u32::MAX, 0),
        "NFTokenMint" => (
            if off("fixRemoveNFTokenAutoTrustLine") { TRUST_LINE } else { 0 },
            if off("DynamicNFT") { MUTABLE } else { 0 },
        ),
        "OfferCreate" if off("PermissionedDEX") => (0, 0x0010_0000),
        "SponsorshipTransfer" if off("AccountLeasing") => (0, 0x0008_0000),
        _ => (0, 0),
    };
    !super::preflight::universal_mask(tt) && fl & !((super::templates::flags_of(kind) | more) & !less) != 0
}

/// The first checks of the transaction's type: the code that refuses it.
pub(crate) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), &'static str> {
    if !applies() || super::own_rules::has(tt) {
        return Ok(());
    }
    let Some((mut tx, kind)) = decoded(top) else { return Ok(()) };
    if ELSEWHERE.contains(&kind.as_str()) || is_pseudo(&kind) {
        return Ok(());
    }
    if kind.starts_with("Confidential") || kind.starts_with("Ballot") {
        return Ok(());
    }
    let own_mask = first::checks(&kind, &tx, top).is_some() || get_transactor(&kind).is_some();
    if own_mask && a_flag_of_nobodys(&kind, tt, flags(&tx)) {
        return Err("temINVALID_FLAG");
    }
    let Some(judged) = additions(&mut tx, &kind, top) else { return Ok(()) };
    let after = judged?;
    if let Some(checked) = first::checks(&kind, &tx, top) {
        checked?;
        after.map_or(Ok(()), Err)?;
        return if kind == "OfferCreate" { first::offer_assets(top) } else { Ok(()) };
    }
    let Some(transactor) = get_transactor(&kind) else { return Ok(()) };
    // Without the amendments the main network's rules would take every one of them for off.
    if let (Some(base), Some(mut fields)) = (empty_ledger(None), TxFields::from_json(&Value::Object(tx))) {
        fields.inner_batch = is_inner_batch_txn(top);
        let rules = Sandbox::new(&base);
        let _scale = number_scale_guard(&rules);
        let code = run_preflight(&*transactor, &fields, &rules).code_str();
        if code.starts_with("tem") {
            return Err(code);
        }
    }
    after.map_or(Ok(()), Err)
}
