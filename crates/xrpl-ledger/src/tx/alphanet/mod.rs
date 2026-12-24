//! The transaction types of AlphaNet, XRPLF's test network, that no other network has, as its build `c755b98` applies them.
//! Each family is in a file of its own; each type is off (`temDISABLED`) where its amendment is not enabled, so nothing here
//! can change a ledger of a network without them. What a transaction alone gets wrong (`tem`) never reaches a ledger and is
//! the mempool check's (`xrpl-node`, `mempool/own_rules`).
//!
//! The exam: `xrpl-node`, `tests/alphanet_apply.rs`, real ledgers of XRPLF's code, every entry compared byte for byte.

use serde_json::{json, Value};
use xrpl_core::crypto::signing::sha512_half;
use xrpl_core::types::Hash256;

use crate::ledger::directory::owner_dir_insert;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};
use crate::ledger::{amendments, fees, keylet};
use crate::tx::holding::{self, ExpiryComparison};
use crate::tx::mpt::{dec_field, set_dec_field, AuthType, HeldAsset};
use crate::tx::number::{Number, Rounding};
use crate::tx::offer::{decode20, json_at, owner_count_add, put_json};
use crate::tx::sponsor;
use crate::tx::st_number::Amount;

pub(crate) mod beneficiary;
pub(crate) mod channels;
#[cfg(feature = "code")]
pub mod code;
#[cfg(feature = "code")]
mod contracts;
pub(crate) mod collateral;
pub(crate) mod accrual;
#[cfg(feature = "code")]
pub(crate) mod checks;
pub mod ballots;
pub mod confidential;
mod confidential_curve;
pub(crate) mod lease;
pub(crate) mod coupons;
pub(crate) mod firewall;
mod keys;
pub(crate) mod lending;
pub(crate) mod loans;
pub(crate) mod managers;
#[cfg(feature = "code")]
mod manifests;
pub mod moves;
mod options;
pub(crate) mod curves;
mod perps;
pub(crate) mod payouts;
pub(crate) mod pool_checks;
pub(crate) mod pools;
pub(crate) mod proposals;
mod repo;
pub(crate) mod sponsorship;
mod subscription;
pub(crate) mod token_checks;
pub(crate) mod token_offers;
pub(crate) mod token_pools;
pub(crate) mod tokens;
pub(crate) mod vaults;

/// What a step answers when it does not go on.
type Step = Result<(), TxResult>;
type Said<T> = Result<T, TxResult>;

struct Own {
    feature: &'static str,
    preclaim: fn(&TxFields, &Sandbox) -> Step,
    apply: fn(&TxFields, &mut Sandbox) -> Step,
}

impl Transactor for Own {
    fn preflight(&self, _: &TxFields) -> TxResult {
        TxResult::Success
    }
    fn preflight_in(&self, _: &TxFields, rules: &Sandbox) -> TxResult {
        if enabled(rules, self.feature) { TxResult::Success } else { TxResult::Disabled }
    }
    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        (self.preclaim)(tx, sandbox).err().unwrap_or(TxResult::Success)
    }
    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        (self.apply)(tx, sandbox).err().unwrap_or(TxResult::Success)
    }
}

/// The transactor of a type only AlphaNet has.
pub fn get(tx_type: &str) -> Option<Box<dyn Transactor>> {
    let own = |feature, preclaim, apply| Some(Box::new(Own { feature, preclaim, apply }) as Box<dyn Transactor>);
    match tx_type {
        #[cfg(feature = "code")]
        "SetManifest" => own("OnChainManifests", manifests::set_preclaim, manifests::set),
        "ConfidentialMPTConvert" => own("ConfidentialTransfer", confidential::convert_preclaim, confidential::convert),
        "ConfidentialMPTMergeInbox" => own("ConfidentialTransfer", confidential::merge_preclaim, confidential::merge),
        "ConfidentialMPTConvertBack" => own("ConfidentialTransfer", confidential::back_preclaim, confidential::back),
        "ConfidentialMPTSend" => own("ConfidentialTransfer", confidential::send_preclaim, confidential::send),
        "ConfidentialMPTClawback" => own("ConfidentialTransfer", confidential::clawback_preclaim, confidential::clawback),
        "ConfidentialMPTMigrate" => own("ConfidentialMPTMigration", confidential::migrate_preclaim, confidential::migrate),
        "QuantumRecover" => own("QuantumSunset", moves::recover_preclaim, moves::recover),
        "BallotCreate" => own("ConfidentialVoting", ballots::create_preclaim, ballots::create),
        "BallotCastVote" => own("ConfidentialVoting", ballots::cast_preclaim, ballots::cast),
        "BallotFinalize" => own("ConfidentialVoting", ballots::finalize_preclaim, ballots::finalize),
        "BallotDelete" => own("ConfidentialVoting", ballots::delete_preclaim, ballots::delete),
        "TransactionProposalCreate" => own("Cosign", proposals::create_preclaim, proposals::create),
        "TransactionProposalCancel" => own("Cosign", proposals::cancel_preclaim, proposals::cancel),
        "FirewallSet" => own("Firewall", firewall::set_preclaim, firewall::set),
        "FirewallDelete" => own("Firewall", firewall::delete_preclaim, firewall::delete),
        "WithdrawPreauth" => own("Firewall", firewall::preauth_preclaim, firewall::preauth),
        "FirewallLimitSet" => own("FirewallLimits", firewall::limit_preclaim, firewall::limit),
        "SponsorshipSet" => own("Sponsor", sponsorship::set_preclaim, sponsorship::set),
        "SponsorshipTransfer" => own("Sponsor", sponsorship::transfer_preclaim, sponsorship::transfer),
        "SubscriptionSet" => own("Subscription", subscription::set_preclaim, subscription::set),
        "SubscriptionCancel" => own("Subscription", subscription::cancel_preclaim, subscription::cancel),
        "SubscriptionClaim" => own("Subscription", subscription::claim_preclaim, subscription::claim),
        "BeneficiarySet" => own("Beneficiary", beneficiary::set_preclaim, beneficiary::set),
        "CouponScheduleCreate" => own("CouponPayments", coupons::create_preclaim, coupons::create),
        "CouponScheduleSet" => own("CouponPayments", coupons::set_preclaim, coupons::set),
        "CouponScheduleDelete" => own("CouponPayments", coupons::delete_preclaim, coupons::delete),
        "CouponPay" => own("CouponPayments", coupons::pay_preclaim, coupons::pay_out),
        "CouponClaim" => own("CouponPayments", coupons::claim_preclaim, coupons::claim),
        "AMMBinCreate" => own("AMMCurves", pools::bin_preclaim, pools::bin),
        "AMMBinDestroy" => own("AMMCurves", pools::unbin_preclaim, pools::unbin),
        "AMMCollectFees" => own("AMMCurves", pools::collect_preclaim, pools::collect),
        "AMMPositionTransfer" => own("AMMCurves", pools::transfer_preclaim, pools::transfer),
        "VaultManagerSet" => own("ManagedVault", managers::set_preclaim, managers::set),
        "VaultManagerDelete" => own("ManagedVault", managers::delete_preclaim, managers::delete),
        "VaultManagerCover" => own("ManagedVault", managers::cover_preclaim, managers::cover),
        "VaultManagerClaim" => own("ManagedVault", managers::claim_preclaim, managers::claim),
        "VaultMark" => own("ManagedVault", managers::mark_preclaim, managers::mark),
        "VaultTrade" => own("ManagedVault", managers::trade_preclaim, managers::trade),
        "PerpExchangeSet" => own("PerpetualFutures", perps::exchange_preclaim, perps::exchange),
        "PerpExchangeDelete" => own("PerpetualFutures", perps::close_preclaim, perps::close),
        "PerpMarketSet" => own("PerpetualFutures", perps::market_preclaim, perps::market),
        "PerpMarketDelete" => own("PerpetualFutures", perps::end_preclaim, perps::end),
        "PerpRefresh" => own("PerpetualFutures", perps::refresh_preclaim, perps::refreshed),
        "MarginDeposit" => own("PerpetualFutures", perps::deposit_preclaim, perps::deposit),
        "MarginWithdraw" => own("PerpetualFutures", perps::withdraw_preclaim, perps::withdraw),
        "PerpOrderCreate" => own("PerpetualFutures", perps::order_preclaim, perps::order),
        "PerpOrderCancel" => own("PerpetualFutures", perps::cancel_preclaim, perps::cancel),
        "PerpLiquidate" => own("PerpetualFutures", perps::liquidate_preclaim, perps::liquidate),
        #[cfg(feature = "code")]
        "ContractCreate" => own("SmartContract", contracts::create_preclaim, contracts::create),
        #[cfg(feature = "code")]
        "ContractModify" => own("SmartContract", contracts::modify_preclaim, contracts::modify),
        #[cfg(feature = "code")]
        "ContractDelete" => own("SmartContract", contracts::delete_preclaim, contracts::delete),
        #[cfg(feature = "code")]
        "ContractCall" => own("SmartContract", contracts::call_preclaim, contracts::call),
        "LoanTransfer" => own("StructuredCredit", loans::transfer_preclaim, loans::transfer),
        "PQKeySet" => own("QuantumUOV", keys::set_preclaim, keys::set),
        "PaymentChannelClawback" => own("TokenPaychan", channels::clawback_preclaim, channels::clawback),
        "PaymentChannelRotate" => own("PaymentChannelRotate", |_, _| Ok(()), channels::rotate),
        "TokenIssuanceCreate" => own("TokenIssuance", tokens::create_preclaim, tokens::create),
        "TokenIssuanceSet" => own("TokenIssuance", tokens::set_preclaim, tokens::set),
        "TokenIssuanceDestroy" => own("TokenIssuance", tokens::destroy_preclaim, tokens::destroy),
        "TokenConvert" => own("TokenIssuance", tokens::convert_preclaim, tokens::convert),
        "OptionPairCreate" => own("Options", options::pair_preclaim, options::pair),
        "OptionCreate" => own("Options", |_, _| Ok(()), options::create),
        "OptionSettle" => own("Options", options::settle_preclaim, options::settle),
        "RepoCreate" => own("Repo", repo::create_preclaim, repo::create),
        "RepoAccept" => own("Repo", repo::accept_preclaim, repo::accept),
        "RepoCancel" => own("Repo", repo::cancel_preclaim, repo::cancel),
        "RepoClose" => own("Repo", repo::close_preclaim, repo::close),
        "RepoDefault" => own("Repo", repo::default_preclaim, repo::default),
        _ => None,
    }
}

// ---- rules, fields, entries -----------------------------------------------------------------------------------------

/// Whether the amendment of this name is enabled: its ID is SHA-512Half of the name.
fn enabled(sb: &Sandbox, name: &str) -> bool {
    amendments::enabled(sb, &hex::encode_upper(sha512_half(name.as_bytes())))
}

/// `Err(code)` if `wrong`.
fn no(wrong: bool, code: TxResult) -> Step {
    if wrong { Err(code) } else { Ok(()) }
}

/// A helper's result, as a step.
fn step(r: TxResult) -> Step {
    if r.is_success() { Ok(()) } else { Err(r) }
}

/// The answer of a step, as the engine's own transactors give it.
fn told(r: Step) -> TxResult {
    r.err().unwrap_or(TxResult::Success)
}

fn has(v: &Value, f: &str) -> bool {
    v.get(f).is_some()
}

fn u32_of(v: &Value, f: &str) -> Option<u32> {
    v.get(f)?.as_u64().and_then(|n| u32::try_from(n).ok())
}

fn flags(v: &Value) -> u32 {
    u32_of(v, "Flags").unwrap_or(0)
}

fn account(v: &Value, f: &str) -> Option<[u8; 20]> {
    decode20(v.get(f)?.as_str()?)
}

fn hash(v: &Value, f: &str) -> Option<Hash256> {
    hex::decode(v.get(f)?.as_str()?).ok()?.try_into().ok().map(Hash256)
}

fn amount(v: &Value, f: &str) -> Option<Amount> {
    Amount::from_json(v.get(f)?)
}

/// A currency's code by itself, as an oracle and some entries keep it.
fn code20(v: &Value) -> Option<[u8; 20]> {
    crate::tx::offer::amount_currency20(&json!({"currency": v.as_str()?, "issuer": hex::encode([0u8; 20]), "value": "0"}))
}

/// A page number of an owner directory, as an entry keeps it.
fn page(v: &Value, f: &str) -> Option<u64> {
    u64::from_str_radix(v.get(f)?.as_str()?, 16).ok()
}

/// `getSeqProxy().value()`: the sequence, or the ticket.
fn sequence(tx: &TxFields) -> u32 {
    tx.ticket_seq.filter(|_| tx.uses_ticket()).unwrap_or(tx.sequence)
}

/// `indexHash(space, …)`.
fn index(space: u8, parts: &[&[u8]]) -> Hash256 {
    Hash256(sha512_half(&[&[0, space], &parts.concat()[..]].concat()))
}

/// The entry at the key, if it is of this type.
fn read(sb: &Sandbox, key: &Hash256, kind: &str) -> Option<Value> {
    json_at(sb, key).filter(|e| e["LedgerEntryType"] == kind)
}

fn root(sb: &Sandbox, id: &[u8; 20]) -> Option<Value> {
    read(sb, &keylet::account_root_key(id), "AccountRoot")
}

/// The parent ledger's close time.
fn now(sb: &Sandbox) -> u32 {
    sb.base().header.close_time
}

fn expired(sb: &Sandbox, at: Option<u32>) -> bool {
    holding::has_expired(sb, at, ExpiryComparison::Inclusive)
}

/// The base fee in drops, of the ledger's fees.
#[cfg(feature = "code")]
fn base_fee(sb: &Sandbox) -> u64 {
    let fees = json_at(sb, &keylet::fee_settings_key()).unwrap_or_default();
    let drops = fees["BaseFeeDrops"].as_str().and_then(|d| d.parse().ok());
    drops.or_else(|| u64::from_str_radix(fees["BaseFee"].as_str()?, 16).ok()).unwrap_or(10)
}

// ---- an escrow's code (`SmartEscrow`): what `tx/escrow.rs` asks ------------------------------------------------------

pub(crate) fn escrow_code_on(sb: &Sandbox) -> bool {
    enabled(sb, "SmartEscrow")
}

/// Whether an amendment that is on lets validators have keys of this kind (`validatorMasterKeyEnabled`, `enabledPublicKeyType`).
#[cfg(feature = "code")]
pub(crate) fn is_validator_key(sb: &Sandbox, key: &[u8]) -> bool {
    code::key_needs(key).is_some_and(|amendment| enabled(sb, amendment))
}

#[cfg(not(feature = "code"))]
pub(crate) fn is_validator_key(_: &Sandbox, _: &[u8]) -> bool {
    false
}

/// `sfGasLimit` and its like, of the ledger's fees.
fn fee_setting(sb: &Sandbox, field: &str) -> u64 {
    json_at(sb, &keylet::fee_settings_key()).and_then(|f| f[field].as_u64()).unwrap_or(0)
}

/// `EscrowCreate::preclaim`, of the code it carries. A module the machine does not take reaches no ledger.
pub(crate) fn may_escrow_code(tx: &TxFields, sb: &Sandbox) -> Step {
    let Some(code) = tx.fields["Bytecode"].as_str() else { return Ok(()) };
    let limit = fee_setting(sb, "BytecodeSizeLimit");
    no(limit == 0 || fee_setting(sb, "GasLimit") == 0, TxResult::Own("tefTEMP_DISABLED"))?;
    no((code.len() / 2) as u64 > limit, TxResult::Own("tefEXCEEDS_LIMIT"))?;
    #[cfg(feature = "code")]
    no(!hex::decode(code).is_ok_and(|c| code::takes(&c, code::ESCROW)), TxResult::Own("temINVALID_BYTECODE"))?;
    Ok(())
}

/// `EscrowFinish::preclaim`, of an escrow with code or without.
pub(crate) fn may_run_escrow_code(tx: &TxFields, sb: &Sandbox, key: &Hash256) -> Step {
    if !escrow_code_on(sb) {
        return Ok(());
    }
    let gas = u32_of(&tx.fields, "Gas");
    if !json_at(sb, key).is_some_and(|e| has(&e, "Bytecode")) {
        return no(gas.is_some(), TxResult::Own("tefNO_BYTECODE"));
    }
    let gas = gas.ok_or(TxResult::Own("tefBYTECODE_NOT_INCLUDED"))?;
    let limit = fee_setting(sb, "GasLimit");
    no(limit == 0, TxResult::Own("tefTEMP_DISABLED"))?;
    no(u64::from(gas) > limit, TxResult::Own("tefEXCEEDS_LIMIT"))
}

/// `EscrowFinish::doApply`: the code runs; what it says decides, and the data it leaves stays even if it refuses.
pub(crate) fn run_escrow_code(tx: &TxFields, sb: &mut Sandbox, key: &Hash256, escrow: &mut Value) -> Step {
    let Some(code) = escrow["Bytecode"].as_str().filter(|_| escrow_code_on(sb)) else { return Ok(()) };
    #[cfg(not(feature = "code"))]
    {
        let _ = (tx, key, code);
        Err(TxResult::TefInternal)
    }
    #[cfg(feature = "code")]
    {
        let code = hex::decode(code).map_err(|_| TxResult::TecInternal)?;
        let gas = u32_of(&tx.fields, "Gas").ok_or(TxResult::TecInternal)?;
        let host = code::Host::new(tx, sb, *key, None);
        let said = code::run(&host, &code, gas, code::ESCROW)?;
        if let Some(data) = host.data() {
            escrow["Data"] = json!(hex::encode_upper(data));
            put_json(sb, *key, escrow);
        }
        no(said <= 0, TxResult::Own(REJECTED))
    }
}

/// The code of a function that said no.
pub(crate) const REJECTED: &str = "tecBYTECODE_REJECTED";

// ---- the owner's side of an entry -----------------------------------------------------------------------------------

/// The account's XRP as it stands (the fee taken).
fn balance(sb: &Sandbox, id: &[u8; 20]) -> u64 {
    root(sb, id).and_then(|r| r["Balance"].as_str()?.parse().ok()).unwrap_or(0)
}

/// `accountReserve(view, account, {.ownerCountDelta = more})`.
fn reserve(sb: &Sandbox, id: &[u8; 20], more: u64) -> u64 {
    sponsor::reserve(sb, &root(sb, id).unwrap_or_default(), more as i64, 0)
}

/// Into the account's owner directory; the page, as the entry keeps it.
fn listed(sb: &mut Sandbox, owner: &[u8; 20], key: &Hash256) -> Value {
    json!(format!("{:x}", owner_dir_insert(sb, owner, key)))
}

/// Out of the account's owner directory, whose first page stays (`keepRoot`).
fn unlisted(sb: &mut Sandbox, owner: &[u8; 20], key: &Hash256, page: Option<u64>) {
    crate::ledger::directory::owner_dir_remove(sb, owner, key, page, true);
}

// ---- numbers, each rounded one way ----------------------------------------------------------------------------------

const ZERO: Number = Number::ZERO;
const UNITY: i64 = 100_000;

#[derive(Clone, Copy)]
struct Math(Rounding);
const NEAR: Math = Math(Rounding::ToNearest);
const UP: Math = Math(Rounding::Upward);
const DOWN: Math = Math(Rounding::Downward);

impl Math {
    fn add(self, a: Number, b: Number) -> Said<Number> {
        a.add(b, self.0).map_err(|_| TxResult::TefException)
    }
    fn sub(self, a: Number, b: Number) -> Said<Number> {
        a.sub(b, self.0).map_err(|_| TxResult::TefException)
    }
    fn mul(self, a: Number, b: Number) -> Said<Number> {
        a.mul(b, self.0).map_err(|_| TxResult::TefException)
    }
    fn div(self, a: Number, b: Number) -> Said<Number> {
        a.div(b, self.0).map_err(|_| TxResult::TefException)
    }
    /// A rate in thousandths of a percent.
    fn rate(self, n: u32) -> Said<Number> {
        self.div(int(i64::from(n)), int(UNITY))
    }
}

fn int(n: i64) -> Number {
    Number::new(n, 0, Rounding::ToNearest).unwrap_or(ZERO)
}

fn least(a: Number, b: Number) -> Number {
    if b < a { b } else { a }
}

fn most(a: Number, b: Number) -> Number {
    if a < b { b } else { a }
}

// ---- moving value ---------------------------------------------------------------------------------------------------

fn issuer(asset: &HeldAsset) -> [u8; 20] {
    holding::asset_issuer(asset)
}

/// `a - b`, of one asset.
fn less(a: &Amount, b: &Amount) -> Result<Amount, TxResult> {
    match a.asset {
        HeldAsset::Iou { .. } => a.iou_add(b.negated(), Rounding::ToNearest).map_err(|_| TxResult::TefException),
        _ => Ok(Amount { mantissa: a.mantissa.saturating_sub(b.mantissa), ..*a }),
    }
}

/// `canAdd(a, b)`, both above zero.
fn can_add(a: &Amount, b: &Amount) -> bool {
    let me = |x: &Amount| (u128::from(x.mantissa), x.exponent);
    match a.asset {
        HeldAsset::Iou { .. } => crate::tx::escrow::can_add_iou(me(a), me(b)),
        _ => a.mantissa.checked_add(b.mantissa).is_some_and(|s| s <= i64::MAX as u64),
    }
}

/// `trustCreate`: a line of `holder` with the issuer, nothing on it and no limit. The holder's side does not ripple unless
/// its account does by default, nor the issuer's unless the issuer's does.
fn new_line(sb: &mut Sandbox, holder: &[u8; 20], currency: &[u8; 20], issuer: &[u8; 20]) {
    const RESERVE: [u32; 2] = [0x0001_0000, 0x0002_0000];
    const NO_RIPPLE: [u32; 2] = [0x0010_0000, 0x0020_0000];
    const RIPPLES: u32 = 0x0080_0000;
    let key = keylet::ripple_state_key(issuer, holder, currency);
    let high = usize::from(holder > issuer);
    let ripples = |sb: &Sandbox, id| root(sb, id).is_some_and(|r| flags(&r) & RIPPLES != 0);
    let mut f = RESERVE[high];
    f |= if ripples(sb, holder) { 0 } else { NO_RIPPLE[high] };
    f |= if ripples(sb, issuer) { 0 } else { NO_RIPPLE[1 - high] };
    let (low_id, high_id) = if high == 1 { (issuer, holder) } else { (holder, issuer) };
    let (low_page, high_page) = (listed(sb, low_id, &key), listed(sb, high_id, &key));
    let cur = hex::encode_upper(currency);
    let side = |id: &[u8; 20]| json!({"currency": cur, "issuer": hex::encode(id), "value": "0"});
    let mut nobody = [0; 20];
    nobody[19] = 1;
    let line = json!({"LedgerEntryType": "RippleState", "Flags": f, "Balance": side(&nobody), "LowLimit": side(low_id), "HighLimit": side(high_id),
                      "LowNode": low_page, "HighNode": high_page});
    put_json(sb, key, &line);
    owner_count_add(sb, holder, 1);
}

/// `canTransferTokenHelper`: why `from` cannot pay `to` the amount, which costs it `cost`.
fn can_pay(sb: &Sandbox, from: &[u8; 20], to: &[u8; 20], a: &Amount, cost: &Amount) -> Step {
    let by = issuer(&a.asset);
    if by == *from {
        return Ok(());
    }
    let (auth, frozen) = match &a.asset {
        HeldAsset::Iou { currency, .. } => {
            no(root(sb, &by).is_none(), TxResult::NoIssuer)?;
            let line = json_at(sb, &keylet::ripple_state_key(from, &by, currency)).ok_or(TxResult::NoLine)?;
            // A balance is the low account's: who owes the other is not the issuer.
            let on_it = amount(&line, "Balance").ok_or(TxResult::TefBadLedger)?;
            no(!on_it.is_zero() && on_it.negative != (by < *from), TxResult::NoPermission)?;
            (AuthType::Legacy, TxResult::Frozen)
        }
        HeldAsset::Mpt(id) => {
            let key = keylet::mpt_issuance_key(id);
            let there = json_at(sb, &key).is_some() && sb.exists(&keylet::mptoken_key(&key, from));
            no(!there, TxResult::ObjectNotFound)?;
            (AuthType::WeakAuth, TxResult::Locked)
        }
        HeldAsset::Xrp => return Err(TxResult::TecInternal),
    };
    step(holding::require_auth(sb, &a.asset, from, auth))?;
    step(holding::require_auth(sb, &a.asset, to, auth))?;
    for id in [from, to] {
        no(holding::is_frozen(sb, id, &a.asset) || !holding::check_deep_frozen(sb, id, &a.asset).is_success(), frozen)?;
    }
    step(holding::can_transfer(sb, &a.asset, from, to))?;
    let held = holding::account_holds(sb, from, &a.asset, false, false);
    no(held.negative || held.is_zero() || held.number() < cost.number(), TxResult::InsufficientFunds)?;
    no(!can_add(&held, a), TxResult::PrecisionLoss)
}

/// `transferXRP`, `doTransferTokenHelper` with `createAsset`: `to` gets a line or a holding if it has none, which its
/// balance before the fee, `prior`, must have the reserve for.
fn pay(sb: &mut Sandbox, from: &[u8; 20], to: &[u8; 20], a: &Amount, prior: u64) -> Step {
    place(sb, to, &a.asset, prior)?;
    let sent = holding::account_send(sb, from, to, a, false);
    // Of an issued currency xrpld looks at what the sending answers, and does not pass it on.
    if matches!(a.asset, HeldAsset::Iou { .. }) { Ok(()) } else { step(sent) }
}

/// A line or a holding for who has none, if `prior` has the reserve for it.
fn place(sb: &mut Sandbox, to: &[u8; 20], asset: &HeldAsset, prior: u64) -> Step {
    let by = issuer(asset);
    match asset {
        HeldAsset::Iou { currency, .. } if by != *to && !sb.exists(&keylet::ripple_state_key(to, &by, currency)) => {
            no(prior < reserve(sb, to, 1), TxResult::NoLineInsufReserve)?;
            new_line(sb, to, currency, &by);
        }
        HeldAsset::Mpt(id) if by != *to && !sb.exists(&keylet::mptoken_key(&keylet::mpt_issuance_key(id), to)) => {
            no(prior < reserve(sb, to, 1), TxResult::InsufficientReserve)?;
            new_holding(sb, to, id);
        }
        _ => {}
    }
    Ok(())
}

// ---- tokens locked and released -------------------------------------------------------------------------------------

/// Tokens of `from` set apart: an issued currency goes back to its issuer (`directSendNoFee`), a token stays on the holding as
/// locked (`lockEscrowMPT`).
fn lock(sb: &mut Sandbox, from: &[u8; 20], a: &Amount) -> Step {
    match &a.asset {
        HeldAsset::Xrp => Err(TxResult::TecInternal),
        HeldAsset::Iou { .. } => step(holding::account_send(sb, from, &issuer(&a.asset), a, true)),
        HeldAsset::Mpt(id) => {
            let key = keylet::mpt_issuance_key(id);
            let held_key = keylet::mptoken_key(&key, from);
            let (mut issuance, mut held) = json_at(sb, &key).zip(json_at(sb, &held_key)).ok_or(TxResult::ObjectNotFound)?;
            let free = dec_field(&held, "MPTAmount");
            no(free < a.mantissa, TxResult::TecInternal)?;
            set_dec_field(&mut held, "MPTAmount", free - a.mantissa, false);
            for e in [&mut held, &mut issuance] {
                let locked = dec_field(e, "LockedAmount") + a.mantissa;
                set_dec_field(e, "LockedAmount", locked, true);
            }
            put_json(sb, held_key, &held);
            put_json(sb, key, &issuance);
            Ok(())
        }
    }
}

/// `ensureHolding`: a line or a holding for who has none, whatever its reserve.
fn ensure_holding(sb: &mut Sandbox, id: &[u8; 20], asset: &HeldAsset) {
    let by = issuer(asset);
    match asset {
        _ if *asset == HeldAsset::Xrp || by == *id => {}
        HeldAsset::Iou { currency, .. } => {
            if !sb.exists(&keylet::ripple_state_key(id, &by, currency)) {
                new_line(sb, id, currency, &by);
            }
        }
        HeldAsset::Mpt(token) => new_holding(sb, id, token),
        HeldAsset::Xrp => {}
    }
}

/// `createMPToken` and its place with the owner, for who has none of the token.
fn new_holding(sb: &mut Sandbox, id: &[u8; 20], token: &[u8; 24]) {
    let key = keylet::mptoken_key(&keylet::mpt_issuance_key(token), id);
    if sb.exists(&key) {
        return;
    }
    let node = listed(sb, id, &key);
    let held = json!({"LedgerEntryType": "MPToken", "Flags": 0, "Account": hex::encode(id), "MPTokenIssuanceID": hex::encode_upper(token), "OwnerNode": node});
    put_json(sb, key, &held);
    owner_count_add(sb, id, 1);
}

const PARITY: u64 = 1_000_000_000;

/// `escrowUnlockApplyHelper`, for who has a place for it: what `from` had set apart goes to `to`, less the issuer's fee at the
/// lesser of its rate then (`rate`) and now.
fn release(sb: &mut Sandbox, from: &[u8; 20], to: &[u8; 20], a: &Amount, rate: u64) -> Step {
    let by = issuer(&a.asset);
    no(by == *from && a.asset != HeldAsset::Xrp, TxResult::TecInternal)?;
    let rate = rate.min(holding::asset_transfer_rate(sb, &a.asset));
    let free = by == *to || rate == PARITY;
    match &a.asset {
        HeldAsset::Xrp => {
            let mut r = root(sb, to).ok_or(TxResult::TecInternal)?;
            r["Balance"] = json!((balance(sb, to) + a.mantissa).to_string());
            put_json(sb, keylet::account_root_key(to), &r);
            Ok(())
        }
        HeldAsset::Iou { .. } if by == *to => Ok(()),
        HeldAsset::Iou { .. } => {
            let net = if free { *a } else { divided(a, rate)? };
            step(holding::account_send(sb, &by, to, &net, true))
        }
        HeldAsset::Mpt(id) => {
            let net = if free { a.mantissa } else { (u128::from(a.mantissa) * u128::from(PARITY) / u128::from(rate)) as u64 };
            let key = keylet::mpt_issuance_key(id);
            let mut issuance = json_at(sb, &key).ok_or(TxResult::ObjectNotFound)?;
            let less = |e: &mut Value, f: &str, by: u64, stays: bool| -> Step {
                let was = dec_field(e, f);
                no(was < by, TxResult::TecInternal)?;
                set_dec_field(e, f, was - by, stays);
                Ok(())
            };
            less(&mut issuance, "LockedAmount", a.mantissa, false)?;
            // What the issuer takes, as the one it goes to or as its fee, is no longer out.
            less(&mut issuance, "OutstandingAmount", if by == *to { net } else { 0 } + a.mantissa - net, true)?;
            put_json(sb, key, &issuance);
            if by != *to {
                let to_key = keylet::mptoken_key(&key, to);
                let mut held = json_at(sb, &to_key).ok_or(TxResult::ObjectNotFound)?;
                if from != to {
                    coupons::settle(sb, &issuance, &mut held);
                }
                let now = dec_field(&held, "MPTAmount") + net;
                set_dec_field(&mut held, "MPTAmount", now, false);
                put_json(sb, to_key, &held);
            }
            let from_key = keylet::mptoken_key(&key, from);
            let mut held = json_at(sb, &from_key).ok_or(TxResult::ObjectNotFound)?;
            if from != to {
                coupons::settle(sb, &issuance, &mut held);
            }
            less(&mut held, "LockedAmount", a.mantissa, false)?;
            put_json(sb, from_key, &held);
            Ok(())
        }
    }
}

/// `amount - (amount - divideRound(amount, rate, up))`.
fn divided(a: &Amount, rate: u64) -> Result<Amount, TxResult> {
    use crate::tx::offer::{div_round16_up, norm16, stamount_signed_add as add};
    let whole = (u128::from(a.mantissa), a.exponent);
    let fee = add(false, whole, true, div_round16_up(whole, (u128::from(rate), -9))).1;
    let (mantissa, exponent) = norm16(add(false, whole, true, fee).1);
    Ok(Amount { mantissa: mantissa as u64, exponent, ..*a })
}

fn enabled_v11(sb: &Sandbox) -> bool {
    enabled(sb, "fixTokenEscrowV1_1")
}

/// Whether an issuer that never opted in may have its tokens locked: a pool, or an account nobody can sign for
/// (`fixTokenEscrowV1_1`).
pub(crate) fn lockable_anyway(sb: &Sandbox, id: &[u8; 20], root: &Value) -> bool {
    enabled(sb, "fixTokenEscrowV1_1") && (has(root, "AMMID") || nobodys(sb, id, root))
}

/// Whether an issuer that is no person keeps no list of the escrows of its tokens (`fixTokenEscrowV1_1`).
pub(crate) fn unlisted_issuer(sb: &Sandbox, root: &Value) -> bool {
    enabled(sb, "fixTokenEscrowV1_1") && crate::tx::misc::is_pseudo_root(root)
}

/// `isBlackholed`: no key can sign for it any more.
fn nobodys(sb: &Sandbox, id: &[u8; 20], root: &Value) -> bool {
    const NO_MASTER: u32 = 0x0010_0000;
    let number = |k: [u8; 20]| k[..19] == [0; 19] && k[19] <= 2;
    let key = account(root, "RegularKey");
    flags(root) & NO_MASTER != 0 && key.is_none_or(number) && !sb.exists(&keylet::signers_key(id))
}

/// `escrowLockPreclaimHelper` and a repo's `checkCollateral`: why `from` cannot set the amount apart for `to`. `v11`: an issuer
/// that nobody speaks for any more, or a pool, need not have allowed it (`fixTokenEscrowV1_1`).
fn can_lock(sb: &Sandbox, from: &[u8; 20], to: &[u8; 20], a: &Amount, v11: bool) -> Step {
    const LOCKABLE: u32 = 0x4000_0000;
    const CAN_ESCROW: u32 = 0x08;
    let by = issuer(&a.asset);
    let (auth, frozen) = match &a.asset {
        HeldAsset::Xrp => return Ok(()),
        HeldAsset::Iou { currency, .. } => {
            let r = root(sb, &by).ok_or(TxResult::NoIssuer)?;
            let anyway = v11 && (has(&r, "AMMID") || nobodys(sb, &by, &r));
            no(flags(&r) & LOCKABLE == 0 && !anyway, TxResult::NoPermission)?;
            no(!sb.exists(&keylet::ripple_state_key(from, &by, currency)), TxResult::NoLine)?;
            (AuthType::Legacy, TxResult::Frozen)
        }
        HeldAsset::Mpt(id) => {
            let key = keylet::mpt_issuance_key(id);
            let issuance = json_at(sb, &key).ok_or(TxResult::ObjectNotFound)?;
            no(flags(&issuance) & CAN_ESCROW == 0, TxResult::NoPermission)?;
            no(!sb.exists(&keylet::mptoken_key(&key, from)), TxResult::ObjectNotFound)?;
            (AuthType::WeakAuth, TxResult::Locked)
        }
    };
    step(holding::require_auth(sb, &a.asset, from, auth))?;
    step(holding::require_auth(sb, &a.asset, to, auth))?;
    no(holding::is_frozen(sb, from, &a.asset) || holding::is_frozen(sb, to, &a.asset), frozen)?;
    if let HeldAsset::Mpt(_) = a.asset {
        step(holding::can_transfer(sb, &a.asset, from, to))?;
    }
    let held = holding::account_holds(sb, from, &a.asset, false, false);
    no(held.negative || held.is_zero() || held.number() < a.number(), TxResult::InsufficientFunds)?;
    no(matches!(a.asset, HeldAsset::Iou { .. }) && !can_add(&held, a), TxResult::PrecisionLoss)
}

/// `escrowUnlockApplyHelper` with its `createAsset`: to who may get a place for it (`make`: their balance before the fee), or to
/// who must have one, whose line's limit then counts.
fn release_to(sb: &mut Sandbox, from: &[u8; 20], to: &[u8; 20], a: &Amount, rate: u64, make: Option<u64>) -> Step {
    let by = issuer(&a.asset);
    if let Some(prior) = make {
        place(sb, to, &a.asset, prior)?;
    } else if by != *to {
        match &a.asset {
            HeldAsset::Iou { currency, .. } => {
                let line = json_at(sb, &keylet::ripple_state_key(to, &by, currency)).ok_or(TxResult::NoLine)?;
                let low = *to < by;
                let limit = amount(&line, if low { "LowLimit" } else { "HighLimit" }).ok_or(TxResult::TefBadLedger)?;
                let has = amount(&line, "Balance").ok_or(TxResult::TefBadLedger)?;
                let rate = rate.min(holding::asset_transfer_rate(sb, &a.asset));
                let net = if rate == PARITY { *a } else { divided(a, rate)? };
                let has = if low { has } else { has.negated() };
                let then = Amount { asset: a.asset, ..has }.iou_add(net, Rounding::ToNearest).map_err(|_| TxResult::TefException)?;
                no(limit.number() < then.number(), TxResult::LimitExceeded)?;
            }
            HeldAsset::Mpt(id) => {
                no(!sb.exists(&keylet::mptoken_key(&keylet::mpt_issuance_key(id), to)), TxResult::NoPermission)?;
            }
            HeldAsset::Xrp => {}
        }
    }
    release(sb, from, to, a, rate)
}

/// `escrowUnlockPreclaimHelper(view, to, a, checkFreeze)`.
fn can_release(sb: &Sandbox, to: &[u8; 20], a: &Amount, freeze: bool) -> Step {
    match &a.asset {
        _ if a.asset == HeldAsset::Xrp || issuer(&a.asset) == *to => Ok(()),
        HeldAsset::Mpt(id) => {
            no(json_at(sb, &keylet::mpt_issuance_key(id)).is_none(), TxResult::ObjectNotFound)?;
            step(holding::require_auth(sb, &a.asset, to, AuthType::WeakAuth))?;
            no(freeze && holding::is_frozen(sb, to, &a.asset), TxResult::Locked)
        }
        _ => {
            step(holding::require_auth(sb, &a.asset, to, AuthType::Legacy))?;
            no(freeze && !holding::check_deep_frozen(sb, to, &a.asset).is_success(), TxResult::Frozen)
        }
    }
}
