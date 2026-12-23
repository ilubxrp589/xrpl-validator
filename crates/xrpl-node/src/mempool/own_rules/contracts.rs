//! The six types of SmartContract, as AlphaNet's build `c755b98` has them: `ContractCreate.cpp`, `ContractModify.cpp`,
//! `ContractDelete.cpp`, `ContractClawback.cpp` and `ContractUserDelete.cpp` (both off for now), `ContractCall.cpp`,
//! `ContractUtils.cpp`.
//!
//! Not looked at: whether a contract's code is what the server's machine runs, which xrpld asks of new code at `preclaim`; so
//! such code may be called Valid and be refused. Not predicted: what a call does; whether a contract's account can be deleted;
//! whether the caller may send an issued asset or an NFT along.

use xrpl_core::crypto::signing::sha512_half;
use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::HeldAsset;
use xrpl_ledger::tx::st_number::Amount;

use super::super::amount::amount;
use super::super::preflight::flags;
use super::super::stobject::{be_u16, fields, get, inner, xrp_drops, Field};
use super::ledger::{positive, Entry, Ledger};
use super::{hash, index, is_bad_currency, number, value, who, Code, Outcome, Unknown, ACCOUNT, F, FEE, OWNER};

const TT_CREATE: u16 = 103;
const TT_MODIFY: u16 = 104;
const TT_DELETE: u16 = 105;
const TT_CALL: u16 = 108;
const LT_CONTRACT: u16 = 0x0086;
const LT_SOURCE: u16 = 0x0085;
const LT_FEE_SETTINGS: u16 = 0x0073;

const CONTRACT_CODE: F = (7, 51);
const CONTRACT_HASH: F = (5, 43);
const CONTRACT_ACCOUNT: F = (8, 33);
const CONTRACT_ID: F = (5, 44);
const FUNCTIONS: F = (15, 32);
const INSTANCE_PARAMETERS: F = (15, 33);
const INSTANCE_PARAMETER_VALUES: F = (15, 34);
const PARAMETERS: F = (15, 35);
const FUNCTION_NAME: F = (7, 52);
const PARAMETER_FLAG: F = (2, 86);
const PARAMETER_TYPE: F = (28, 1);
const PARAMETER_VALUE: F = (27, 1);
const GAS: F = (2, 84);
const GAS_LIMIT: F = (2, 81);
const BYTECODE_SIZE_LIMIT: F = (2, 82);

/// `kMaxBytecodeSizeLimit`, `kMaxGasLimit`, `maxContractFunctions`, `maxContractParams`.
const MAX_CODE: usize = 200_000;
const MAX_GAS: u32 = 2_000_000;
const MAX_FUNCTIONS: usize = 32;
const MAX_PARAMETERS: usize = 8;

const TF_IMMUTABLE: u32 = 0x0001_0000;
const TF_CODE_IMMUTABLE: u32 = 0x0002_0000;
const TF_ABI_IMMUTABLE: u32 = 0x0004_0000;
const TF_UNDELETABLE: u32 = 0x0008_0000;
/// A parameter's: `tfSendAmount`, `tfSendNFToken`, `tfAuthorizeToken`.
const SEND_AMOUNT: u32 = 0x0001_0000;
const SEND_NFT: u32 = 0x0002_0000;
const AUTHORIZE_TOKEN: u32 = 0x0004_0000;
const PARAMETER_FLAGS: u32 = SEND_AMOUNT | SEND_NFT | AUTHORIZE_TOKEN;

/// The serialized types of an amount and of a 256-bit hash.
const STI_AMOUNT: u16 = 6;
const STI_UINT256: u16 = 5;

/// A parameter: its flag, whether it says its type, and its value's type and bytes.
struct Parameter<'a> {
    flag: Option<u32>,
    typed: bool,
    value: Option<(u16, &'a [u8])>,
}

fn list<'a>(top: &[Field<'a>], f: F) -> Option<Vec<Vec<Field<'a>>>> {
    let items = inner(get(top, f.0, f.1)?)?;
    Some(items.iter().map(|i| inner(i).unwrap_or_default()).collect())
}

fn parameters<'a>(top: &[Field<'a>], f: F) -> Option<Vec<Parameter<'a>>> {
    let read = |p: Vec<Field<'a>>| Parameter {
        flag: number(&p, PARAMETER_FLAG),
        typed: value(&p, PARAMETER_TYPE).is_some(),
        value: value(&p, PARAMETER_VALUE).and_then(|v| Some((v.get(..2).and_then(be_u16)?, &v[2..]))),
    };
    Some(list(top, f)?.into_iter().map(read).collect())
}

fn bad_flag(p: &Parameter<'_>) -> bool {
    p.flag.unwrap_or(0) & !PARAMETER_FLAGS != 0
}

type Checked = Result<(), &'static str>;

/// `contract::preflightFunctions`: new code comes with its functions.
fn functions_preflight(top: &[Field<'_>]) -> Checked {
    if value(top, CONTRACT_CODE).is_none() {
        return Ok(());
    }
    let functions = list(top, FUNCTIONS).unwrap_or_default();
    if functions.is_empty() {
        return Err("temARRAY_EMPTY");
    }
    if functions.len() > MAX_FUNCTIONS {
        return Err("temARRAY_TOO_LARGE");
    }
    let mut names = Vec::new();
    for f in &functions {
        let name = value(f, FUNCTION_NAME).unwrap_or_default();
        if names.contains(&name) {
            return Err("temREDUNDANT");
        }
        names.push(name);
        let list = parameters(f, PARAMETERS).unwrap_or_default();
        if list.len() > MAX_PARAMETERS {
            return Err("temARRAY_TOO_LARGE");
        }
        for p in &list {
            if p.flag.is_none() || !p.typed {
                return Err("temMALFORMED");
            }
            if bad_flag(p) {
                return Err("temINVALID_FLAG");
            }
        }
    }
    Ok(())
}

/// `contract::preflightInstanceParameters` and the first half of `…Values`.
fn instance_preflight(list: &Option<Vec<Parameter<'_>>>) -> Checked {
    match list {
        None => Ok(()),
        Some(l) if l.is_empty() => Err("temARRAY_EMPTY"),
        Some(l) if l.len() > MAX_PARAMETERS => Err("temARRAY_TOO_LARGE"),
        Some(l) if l.iter().any(bad_flag) => Err("temINVALID_FLAG"),
        Some(_) => Ok(()),
    }
}

/// The amount a parameter sends along.
fn sent(p: &Parameter<'_>) -> Option<Amount> {
    p.value.filter(|(t, _)| *t == STI_AMOUNT).and_then(|(_, v)| amount(v))
}

/// `contract::preflightFlagParameters`: what a value sends along.
fn sent_preflight(list: &[Parameter<'_>]) -> Checked {
    for p in list {
        match p.flag {
            Some(SEND_AMOUNT) => {
                let Some(a) = sent(p) else { return Err("temMALFORMED") };
                if !positive(&a) {
                    return Err("temBAD_AMOUNT");
                }
                if is_bad_currency(&a.asset) {
                    return Err("temBAD_CURRENCY");
                }
            }
            Some(SEND_NFT) if p.value.is_none_or(|(t, _)| t != STI_UINT256) => return Err("temMALFORMED"),
            Some(AUTHORIZE_TOKEN) => return Err("temDISABLED"),
            _ => {}
        }
    }
    Ok(())
}

/// ContractCreate's and ContractModify's, of the code, its functions and its values.
fn code_preflight(top: &[Field<'_>]) -> Checked {
    let code = value(top, CONTRACT_CODE);
    if (code.is_some() && value(top, CONTRACT_HASH).is_some()) || code.is_some_and(|c| c.len() > MAX_CODE) {
        return Err("temMALFORMED");
    }
    functions_preflight(top)?;
    let (asked, given) = (parameters(top, INSTANCE_PARAMETERS), parameters(top, INSTANCE_PARAMETER_VALUES));
    instance_preflight(&asked)?;
    instance_preflight(&given)?;
    let Some(given) = given else { return Ok(()) };
    if asked.is_some_and(|a| a.len() != given.len()) {
        return Err("temMALFORMED");
    }
    sent_preflight(&given)
}

pub(super) fn preflight(top: &[Field<'_>], tt: u16) -> Checked {
    match tt {
        TT_CREATE => {
            if (flags(top) & (TF_IMMUTABLE | TF_CODE_IMMUTABLE | TF_ABI_IMMUTABLE)).count_ones() > 1 {
                return Err("temINVALID_FLAG");
            }
            if value(top, CONTRACT_CODE).is_none() && value(top, CONTRACT_HASH).is_none() {
                return Err("temMALFORMED");
            }
            code_preflight(top)
        }
        TT_MODIFY => {
            code_preflight(top)?;
            let owner = who(top, OWNER);
            let itself = owner == who(top, ACCOUNT) || owner == Some(who(top, CONTRACT_ACCOUNT).unwrap_or_default());
            if owner.is_some() && itself { Err("temMALFORMED") } else { Ok(()) }
        }
        TT_DELETE => Ok(()),
        TT_CALL => {
            if !(1..=MAX_GAS).contains(&number(top, GAS).unwrap_or(0)) {
                return Err("temBAD_LIMIT");
            }
            let list = parameters(top, PARAMETERS).unwrap_or_default();
            if list.iter().any(bad_flag) {
                return Err("temINVALID_FLAG");
            }
            sent_preflight(&list)
        }
        // ContractClawback, ContractUserDelete: not yet.
        _ => Err("temDISABLED"),
    }
}

fn source_key(hash: &[u8; 32]) -> [u8; 32] {
    index(b'Z', &[hash])
}

/// The most gas a call may have, and the most bytes of code: what the validators voted, or `kDefaultGasLimit` and
/// `kDefaultBytecodeSizeLimit` where the fees' entry says nothing (`Ledger::setup`), as AlphaNet's does. A zero is a vote: no.
fn limits(l: &Ledger<'_>) -> (u32, u32) {
    let fees = l.read(&keylet::fee_settings_key().0, LT_FEE_SETTINGS);
    let of = |f, usual| fees.as_ref().and_then(|e| e.number(f)).unwrap_or(usual);
    (of(GAS_LIMIT, 1_000_000), of(BYTECODE_SIZE_LIMIT, 100_000))
}

/// `ContractCreate::checkContractCode`, without the machine's own check of the code.
fn code_refused(code: &[u8], l: &Ledger<'_>) -> Option<Outcome> {
    let (gas, bytes) = limits(l);
    if code.is_empty() {
        return Some(Code("temMALFORMED", "there is no code"));
    }
    if gas == 0 || bytes == 0 {
        return Some(Code("tefTEMP_DISABLED", "no gas, or no code, is voted"));
    }
    (code.len() > bytes as usize).then_some(Code("tefEXCEEDS_LIMIT", "more code than is voted"))
}

/// The raw bytes of an array of an entry or a transaction (absent: empty).
fn raw<'a>(f: &[Field<'a>], a: F) -> &'a [u8] {
    value(f, a).unwrap_or_default()
}

/// What a transaction asks of code that is there: the same functions, if it names them, and a value for each parameter.
fn installs(top: &[Field<'_>], source: &Entry, changes: bool) -> Option<Outcome> {
    let s = fields(source.bytes()).unwrap_or_default();
    if value(top, FUNCTIONS).is_some() && raw(top, FUNCTIONS) != raw(&s, FUNCTIONS) {
        return Some(Code("temMALFORMED", "not the functions the code has"));
    }
    let (asked, given) = (parameters(&s, INSTANCE_PARAMETERS), parameters(top, INSTANCE_PARAMETER_VALUES));
    // A new contract may leave its values out; one that changes its code may not.
    let missing = changes && asked.is_some() && given.is_none();
    let counted = changes || given.is_some();
    let count = |l: &Option<Vec<Parameter<'_>>>| l.as_ref().map_or(0, Vec::len);
    (missing || (counted && count(&asked) != count(&given))).then_some(Code("temMALFORMED", "not a value for each parameter"))
}

const RUNS: Outcome = Unknown("whether the server's machine takes the code is not looked at");

pub(super) fn apply(top: &[Field<'_>], tt: u16, account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    match tt {
        TT_CREATE => create(top, l),
        TT_MODIFY => modify(top, account, l),
        TT_DELETE => delete(top, account, l),
        _ => call(top, account, l),
    }
}

/// The code a transaction names: its hash, and its entry if it is there.
fn named(top: &[Field<'_>], l: &Ledger<'_>) -> Option<([u8; 32], Option<Entry>)> {
    let id = value(top, CONTRACT_CODE).map(sha512_half).or_else(|| hash(top, CONTRACT_HASH))?;
    Some((id, l.read(&source_key(&id), LT_SOURCE)))
}

fn create(top: &[Field<'_>], l: &Ledger<'_>) -> Outcome {
    let code = value(top, CONTRACT_CODE);
    let Some((_, source)) = named(top, l) else { return Unknown("the code is not read") };
    if code.is_none() && source.is_none() {
        return Code("temMALFORMED", "no code of that hash is there");
    }
    if let Some(refused) = code.and_then(|c| code_refused(c, l)) {
        return refused;
    }
    if let Some(refused) = source.as_ref().and_then(|s| installs(top, s, false)) {
        return refused;
    }
    if code.is_some() { RUNS } else { Code("tesSUCCESS", "a new contract of code that is there") }
}

/// A contract by its account.
fn contract_of(id: &[u8; 20], l: &Ledger<'_>) -> Option<Entry> {
    let key = l.root(id)?.value(CONTRACT_ID).and_then(|k| <[u8; 32]>::try_from(k).ok())?;
    l.read(&key, LT_CONTRACT)
}

fn modify(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let no = |why| Code("tecNO_PERMISSION", why);
    let of = who(top, CONTRACT_ACCOUNT);
    let Some(contract) = contract_of(&of.unwrap_or(*account), l) else { return Code("tecNO_TARGET", "no such contract") };
    if of.is_some() && contract.account(OWNER) != Some(*account) {
        return no("another account's contract");
    }
    let (fixed, code) = (contract.flags(), value(top, CONTRACT_CODE));
    let next = named(top, l);
    if fixed & TF_IMMUTABLE != 0 || (fixed & TF_CODE_IMMUTABLE != 0 && next.is_some()) {
        return no("the contract, or its code, never changes");
    }
    if code.is_none() && next.as_ref().is_some_and(|(_, s)| s.is_none()) {
        return Code("temMALFORMED", "no code of that hash is there");
    }
    if let Some(refused) = code.and_then(|c| code_refused(c, l)) {
        return refused;
    }
    if let (true, Some((_, source))) = (fixed & TF_ABI_IMMUTABLE != 0, &next) {
        let was = contract.value(CONTRACT_HASH).and_then(|k| <[u8; 32]>::try_from(k).ok());
        let Some(was) = was.and_then(|k| l.read(&source_key(&k), LT_SOURCE)) else {
            return Code("tefINTERNAL", "the contract's code is not there");
        };
        let all = |e: &[Field<'_>]| -> Vec<(Vec<u8>, Vec<u8>)> {
            let one = |f: &Vec<Field<'_>>| (raw(f, FUNCTION_NAME).to_vec(), raw(f, PARAMETERS).to_vec());
            list(e, FUNCTIONS).unwrap_or_default().iter().map(one).collect()
        };
        let of = |e: &Entry| all(&fields(e.bytes()).unwrap_or_default());
        let kept = source.as_ref().map_or_else(|| all(top), of);
        if of(&was).iter().any(|f| !kept.contains(f)) {
            return no("a function the contract keeps for good is gone");
        }
    }
    if let Some(refused) = next.as_ref().and_then(|(_, s)| s.as_ref()).and_then(|s| installs(top, s, true)) {
        return refused;
    }
    if who(top, OWNER).is_some_and(|o| l.root(&o).is_none()) {
        return Code("tecNO_TARGET", "no such new owner");
    }
    if code.is_some() { RUNS } else { Code("tesSUCCESS", "changed") }
}

fn delete(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let no = |why| Code("tecNO_PERMISSION", why);
    let Some(id) = who(top, CONTRACT_ACCOUNT) else { return Unknown("the contract is not read") };
    match l.root(&id) {
        None => return Code("terNO_ACCOUNT", "the contract's account does not exist"),
        Some(r) if !r.has(CONTRACT_ID) => return no("the account is no contract"),
        Some(_) => {}
    }
    let Some(contract) = contract_of(&id, l) else { return Code("tecNO_TARGET", "no such contract") };
    if contract.account(OWNER) != Some(*account) || contract.flags() & TF_UNDELETABLE != 0 {
        return no("another account's contract, or one that stays");
    }
    Unknown("whether the contract's account can be deleted is not worked out")
}

fn call(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let (most, _) = limits(l);
    if most == 0 {
        return Code("tefTEMP_DISABLED", "no gas is voted");
    }
    if number(top, GAS).unwrap_or(0) > most {
        return Code("tefEXCEEDS_LIMIT", "more gas than is voted");
    }
    let contract = who(top, CONTRACT_ACCOUNT).and_then(|id| contract_of(&id, l));
    let Some(contract) = contract else { return Code("tecNO_TARGET", "no such contract") };
    let source = contract.value(CONTRACT_HASH).and_then(|k| <[u8; 32]>::try_from(k).ok());
    let Some(source) = source.and_then(|k| l.read(&source_key(&k), LT_SOURCE)) else {
        return Code("tefINTERNAL", "the contract's code is not there");
    };
    let s = fields(source.bytes()).unwrap_or_default();
    let functions = list(&s, FUNCTIONS).unwrap_or_default();
    let Some(function) = functions.iter().find(|f| value(f, FUNCTION_NAME) == value(top, FUNCTION_NAME)) else {
        return Code("tecNO_ENTRY", "the contract has no such function");
    };
    let given = parameters(top, PARAMETERS).unwrap_or_default();
    let asked = parameters(function, PARAMETERS).unwrap_or_default();
    if asked.iter().zip(&given).any(|(a, g)| a.flag.unwrap_or(0) != g.flag.unwrap_or(0)) {
        return Code("tecINVALID_PARAMETERS", "not the parameters the function has");
    }
    // `contract::preclaimFlagParameters`: the XRP it sends along, together, with the fee.
    let mut drops = 0u64;
    let mut other = false;
    for p in given.iter().filter(|p| p.flag.unwrap_or(0) != 0) {
        match sent(p) {
            Some(a) if a.asset == HeldAsset::Xrp => drops = drops.saturating_add(a.mantissa),
            _ => other = true,
        }
    }
    if other {
        return Unknown("whether the caller may send that along is not worked out");
    }
    let fee = value(top, FEE).and_then(xrp_drops).unwrap_or(0);
    match l.liquid(account) {
        Some(has) if drops != 0 && has < drops.saturating_add(fee) => {
            Code("tecUNFUNDED", "less XRP above the caller's reserve than it sends along")
        }
        _ => Unknown("what the contract does is not worked out"),
    }
}

/// The contract's own account.
pub(super) fn writes(top: &[Field<'_>]) -> Option<[u8; 32]> {
    who(top, CONTRACT_ACCOUNT).map(|id| keylet::account_root_key(&id).0)
}
