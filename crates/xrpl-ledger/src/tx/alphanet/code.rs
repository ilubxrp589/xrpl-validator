//! Code that an escrow or a contract carries (amendments `SmartEscrow`, `SmartContract`). The machine that runs it is XRPLF's own
//! (`vendor/xrplf-wasm`), so what it costs is the same to the unit; here is what it asks the ledger: `HostContext.cpp`,
//! `HostFuncImpl*.cpp`, `WasmVM.cpp`. What only a contract may ask is in `contracts.rs`.

use std::cell::{OnceCell, RefCell};
use std::sync::OnceLock;

use xrpl_core::codec::definitions::{Definitions, FieldDef};
use xrpl_core::codec::field::{decode_vl, FieldId};
use xrpl_host_functions::{FloatOrdering, HostError, HostFunctions, HostResult, TraceDataType};

use super::contracts::Contract;
use super::*;
use crate::ledger::canon::canon_for_encode;

/// `kMaxWasmDataLength`.
pub(super) const MOST: usize = 1024;
const SLOTS: usize = 256;
/// The function of an escrow's code (`escrowFunctionName`).
pub(super) const ESCROW: &str = "escrow_finish";

/// What this crate asks the node.
pub struct Node {
    /// Whether a key of any kind signed this message (`verify(PublicKey, …)`).
    pub signed: fn(key: &[u8], message: &[u8], signature: &[u8]) -> bool,
    /// The fields a transaction of a type may have, the common ones among them, and whether it must (`TxFormats`).
    pub template: fn(kind: &str) -> Option<&'static [(String, bool)]>,
    /// The name under which a manifest is stored for one of its keys: the key, or a UOV key's reference.
    pub manifest_key: fn(key: &[u8]) -> Vec<u8>,
    /// The amendment that a validator's key of this kind needs; none for the usual kinds and for what is no key.
    pub key_needs: fn(key: &[u8]) -> Option<&'static str>,
}

pub(super) fn key_needs(key: &[u8]) -> Option<&'static str> {
    (NODE.get()?.key_needs)(key)
}

/// What a manifest's entry for this key goes by.
pub(super) fn manifest_key(key: &[u8]) -> Vec<u8> {
    NODE.get().map_or_else(|| key.to_vec(), |n| (n.manifest_key)(key))
}

static NODE: OnceLock<Node> = OnceLock::new();

thread_local! {
    static USED: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// The fuel the last run on this thread used, which the transaction's metadata holds (`sfGasUsed`); taken away by asking.
pub fn take_fuel() -> Option<u64> {
    USED.take()
}

/// Install the node's side (the first one stays).
pub fn set_node(node: Node) {
    let _ = NODE.set(node);
}

pub(super) fn template(kind: &str) -> Option<&'static [(String, bool)]> {
    (NODE.get()?.template)(kind)
}

/// `runEscrowWasm`: the function's answer, or the code of its failure.
pub(super) fn run(host: &Host<'_, '_>, code: &[u8], gas: u32, function: &str) -> Said<i32> {
    use xrpl_wasm_vm::RunError as E;
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| xrpl_wasm_vm::run(code, u64::from(gas), host, function)));
    // `ctx_.setGasUsed`: known unless the run never began or was the server's own fault.
    USED.set(match &ran {
        Ok(Ok(done)) => Some(done.fuel_used),
        Ok(Err(f)) if matches!(f.error, E::OutOfGas | E::Trap(_) | E::NoMemory | E::Instantiate(_)) => Some(f.fuel_used),
        _ => None,
    });
    match ran {
        Ok(Ok(done)) => Ok(done.result),
        Ok(Err(failed)) => Err(match failed.error {
            E::OutOfGas => TxResult::Own("tecOUT_OF_GAS"),
            E::Trap(_) | E::NoMemory | E::Instantiate(_) => TxResult::Own("tecFAILED_PROCESSING"),
            E::Compile(_) | E::Limit(_) | E::EntryPoint(_) | E::Internal => TxResult::TecInternal,
        }),
        Err(_) => Err(TxResult::TecInternal),
    }
}

/// `preflightEscrowWasm`: whether the machine takes this code, and the function in it.
pub(super) fn takes(code: &[u8], function: &str) -> bool {
    matches!(std::panic::catch_unwind(|| xrpl_wasm_vm::check(code, function)), Ok(Ok(())))
}

/// The ledger as code sees it.
pub(super) struct Host<'a, 'b> {
    pub tx: &'a TxFields,
    pub sb: &'a Sandbox<'b>,
    defs: Definitions,
    nothing: FieldDef,
    /// The entry the code belongs to.
    home: Hash256,
    seen: OnceCell<Option<Value>>,
    slots: RefCell<Vec<Option<Value>>>,
    data: RefCell<Option<Vec<u8>>>,
    contract: Option<Contract<'a, 'b>>,
}

impl<'a, 'b> Host<'a, 'b> {
    pub fn new(tx: &'a TxFields, sb: &'a Sandbox<'b>, home: Hash256, contract: Option<Contract<'a, 'b>>) -> Self {
        let nothing = FieldDef { name: String::new(), type_code: 0, field_code: 0, is_vl_encoded: false, is_serialized: false, is_signing: false };
        Host { tx, sb, defs: Definitions::active(), nothing, home, seen: OnceCell::new(), slots: RefCell::new(vec![None; SLOTS]), data: RefCell::new(None), contract }
    }

    /// What the code left in its entry's data.
    pub fn data(&self) -> Option<Vec<u8>> {
        self.data.borrow().clone()
    }

    pub fn into_contract(self) -> Option<Contract<'a, 'b>> {
        self.contract
    }

    fn contract(&self) -> HostResult<&Contract<'a, 'b>> {
        self.contract.as_ref().ok_or(HostError::Unimplemented)
    }

    fn home(&self) -> HostResult<&Value> {
        self.seen.get_or_init(|| json_at(self.sb, &self.home)).as_ref().ok_or(HostError::LedgerObjNotFound)
    }

    /// The entry in a slot, counted from one.
    fn slot<T>(&self, at: i32, read: impl FnOnce(&Value) -> HostResult<T>) -> HostResult<T> {
        let at = usize::try_from(at).ok().filter(|n| (1..=SLOTS).contains(n)).ok_or(HostError::SlotOutRange)?;
        read(self.slots.borrow()[at - 1].as_ref().ok_or(HostError::EmptySlot)?)
    }

    /// `SField::getKnownCodeToField`. A server's definitions add two markers and two sums of an offer, which are no fields
    /// there; 0 and -1 (`sfGeneric`, `sfInvalid`) are fields that nothing has.
    fn field(&self, code: i32) -> HostResult<&FieldDef> {
        if matches!(code, 0 | -1) {
            return Ok(&self.nothing);
        }
        let known = |code: u32| self.defs.field_by_id((code >> 16) as u16, code as u16).filter(|f| !f.name.ends_with("EndMarker") && !f.name.ends_with("_funded"));
        u32::try_from(code).ok().and_then(known).ok_or(HostError::InvalidField)
    }

    /// The value of a field an object has.
    fn value<'v>(&self, of: &'v Value, field: &FieldDef) -> HostResult<&'v Value> {
        of.get(&field.name).filter(|v| field.is_serialized && !v.is_null()).ok_or(HostError::FieldNotFound)
    }

    /// `getAnyFieldData`: a leaf's bytes as code reads them, whole numbers from their smallest byte.
    fn leaf(&self, field: &FieldDef, value: &Value) -> HostResult<Vec<u8>> {
        if matches!(field.type_code, OBJECT | ARRAY | VECTOR256) {
            return Err(HostError::NotLeafField);
        }
        let mut one = json!({});
        one[&field.name] = value.clone();
        canon_for_encode(&mut one);
        let bytes = self.defs.encode(&one).map_err(|_| HostError::InternalFatal)?;
        let mut bytes = bytes[FieldId::new(field.type_code, field.field_code).encode().len()..].to_vec();
        match field.type_code {
            BLOB | ACCOUNT => {
                let (_, prefix) = decode_vl(&bytes).map_err(|_| HostError::InternalFatal)?;
                bytes.drain(..prefix);
                if field.type_code == BLOB && bytes.len() > MOST {
                    return Err(HostError::DataFieldTooLarge);
                }
            }
            UINT16 | UINT32 | UINT64 | INT32 | INT64 => bytes.reverse(),
            ISSUE => {
                if let Some(HeldAsset::Mpt(id)) = crate::tx::mpt::parse_asset(value) {
                    return Ok(id.to_vec());
                }
            }
            _ => {}
        }
        Ok(bytes)
    }

    /// `locateField`.
    fn locate(&self, of: &Value, path: &[u8]) -> HostResult<Found> {
        if path.is_empty() || path.len() % 4 != 0 {
            return Err(HostError::LocatorMalformed);
        }
        let mut steps = path.chunks_exact(4).map(|s| i32::from_le_bytes([s[0], s[1], s[2], s[3]]));
        let first = self.field(steps.next().unwrap_or(0))?;
        let (mut kind, mut at) = (first.clone(), self.value(of, first)?.clone());
        let nth = |list: &Value, n: i32| -> HostResult<Value> {
            usize::try_from(n).ok().and_then(|n| list.get(n)).cloned().ok_or(HostError::IndexOutOfBounds)
        };
        for step in steps {
            match kind.type_code {
                ARRAY => {
                    let (name, inner) = nth(&at, step)?.as_object().and_then(|w| w.iter().next()).map(|(k, v)| (k.clone(), v.clone())).ok_or(HostError::InternalFatal)?;
                    kind = self.defs.field(&name).ok_or(HostError::InternalFatal)?.clone();
                    at = inner;
                }
                OBJECT => {
                    let field = self.field(step)?;
                    at = self.value(&at, field)?.clone();
                    kind = field.clone();
                }
                VECTOR256 => return Ok(Found::Hash(nth(&at, step)?)),
                _ => return Err(HostError::LocatorMalformed),
            }
        }
        Ok(Found::Field(kind, at))
    }

    fn found(&self, f: Found) -> HostResult<Vec<u8>> {
        match f {
            Found::Field(field, v) => self.leaf(&field, &v),
            Found::Hash(v) => v.as_str().and_then(|h| hex::decode(h).ok()).ok_or(HostError::InternalFatal),
        }
    }

    fn array_len(&self, of: &Value, field: i32) -> HostResult<i32> {
        let field = self.field(field)?;
        if !matches!(field.type_code, ARRAY | VECTOR256) {
            return Err(HostError::NoArray);
        }
        Found::Field(field.clone(), self.value(of, field)?.clone()).len()
    }

    /// `parseST<STAmount>`.
    fn amount(&self, bytes: &[u8]) -> Option<Amount> {
        let whole = match bytes.first()? {
            b if b & 0x80 != 0 => 48,
            b if b & 0x20 != 0 => 33,
            _ => 8,
        };
        let field = self.defs.field("Amount").filter(|_| bytes.len() == whole)?;
        let one = [&FieldId::new(field.type_code, field.field_code).encode()[..], bytes].concat();
        Amount::from_json(self.defs.decode(&one).ok()?.get("Amount")?)
    }
}

const UINT16: u16 = 1;
const UINT32: u16 = 2;
const UINT64: u16 = 3;
const BLOB: u16 = 7;
const ACCOUNT: u16 = 8;
const INT32: u16 = 10;
const INT64: u16 = 11;
const OBJECT: u16 = 14;
const ARRAY: u16 = 15;
const VECTOR256: u16 = 19;
const ISSUE: u16 = 24;

/// Where a path leads: a field, or one hash of a list of them.
enum Found {
    Field(FieldDef, Value),
    Hash(Value),
}

impl Found {
    fn len(&self) -> HostResult<i32> {
        match self {
            Found::Field(f, v) if matches!(f.type_code, ARRAY | VECTOR256) => {
                v.as_array().and_then(|a| i32::try_from(a.len()).ok()).ok_or(HostError::InternalFatal)
            }
            _ => Err(HostError::NoArray),
        }
    }
}

/// The answer's bytes where they fit, and how many there are.
pub(super) fn put(out: &mut [u8], bytes: &[u8]) -> HostResult<usize> {
    if let Some(room) = out.get_mut(..bytes.len()) {
        room.copy_from_slice(bytes);
    }
    Ok(bytes.len())
}

/// Some bytes of a fixed number.
pub(super) fn of<const N: usize>(bytes: &[u8]) -> HostResult<[u8; N]> {
    bytes.try_into().map_err(|_| HostError::InvalidParams)
}

fn nobody(ids: &[[u8; 20]]) -> HostResult<()> {
    if ids.contains(&[0; 20]) { Err(HostError::InvalidAccount) } else { Ok(()) }
}

/// A key made of one account and a number.
fn by_seq(key: fn(&[u8; 20], u32) -> Hash256, account: &[u8], n: u32, out: &mut [u8]) -> HostResult<usize> {
    let id = of(account)?;
    nobody(&[id])?;
    put(out, &key(&id, n).0)
}

fn by_owner(key: fn(&[u8; 20]) -> Hash256, account: &[u8], out: &mut [u8]) -> HostResult<usize> {
    let id = of(account)?;
    nobody(&[id])?;
    put(out, &key(&id).0)
}

/// Two accounts that are not one.
fn two(a: &[u8], b: &[u8]) -> HostResult<([u8; 20], [u8; 20])> {
    let (a, b) = (of(a)?, of(b)?);
    nobody(&[a, b])?;
    if a == b { Err(HostError::InvalidParams) } else { Ok((a, b)) }
}

/// `parseAsset`, of a pool: a currency and who issues it.
fn currency(bytes: &[u8]) -> HostResult<([u8; 20], [u8; 20])> {
    let zero = [0; 20];
    match bytes.len() {
        // A multi-purpose token: a pool's key is not made of one here.
        24 => Ok((zero, [0xFF; 20])),
        20 if bytes == zero => Ok((zero, zero)),
        40 if bytes[..20] != zero => Ok((of(&bytes[..20])?, of(&bytes[20..])?)),
        _ => Err(HostError::InvalidParams),
    }
}

// ---- numbers of twelve bytes ----------------------------------------------------------------------------------------

/// `Number::checkedRoundingMode`.
fn rounding(mode: i32) -> HostResult<Rounding> {
    match mode {
        0 => Ok(Rounding::ToNearest),
        1 => Ok(Rounding::TowardsZero),
        2 => Ok(Rounding::Downward),
        3 => Ok(Rounding::Upward),
        _ => Err(HostError::FloatInputMalformed),
    }
}

/// `floatDecode`.
fn number(bytes: &[u8], how: Rounding) -> Option<Number> {
    let (m, e) = bytes.split_first_chunk::<8>()?;
    Number::new(i64::from_be_bytes(*m), i32::from_be_bytes(e.try_into().ok()?), how).ok()
}

/// A number's two parts: zero's exponent is the least there is.
fn parts(n: &Number) -> (i64, i32) {
    if n.is_zero() { (0, i32::MIN) } else { n.external() }
}

fn float(out: &mut [u8], n: Result<Number, crate::tx::number::NumberError>) -> HostResult<usize> {
    let (m, e) = parts(&n.map_err(|_| HostError::FloatComputationError)?);
    put(out, &[&m.to_be_bytes()[..], &e.to_be_bytes()].concat())
}

type Sum = fn(Number, Number, Rounding) -> Result<Number, crate::tx::number::NumberError>;

fn floats(x: &[u8], y: &[u8], out: &mut [u8], mode: i32, sum: Sum) -> HostResult<usize> {
    let how = rounding(mode)?;
    let read = |b| number(b, how).ok_or(HostError::FloatInputMalformed);
    float(out, sum(read(x)?, read(y)?, how))
}

impl HostFunctions for Host<'_, '_> {
    fn get_ledger_sqn(&self, out: &mut [u8]) -> HostResult<usize> {
        put(out, &(self.sb.base().header.sequence + 1).to_le_bytes())
    }
    fn get_parent_ledger_time(&self, out: &mut [u8]) -> HostResult<usize> {
        put(out, &now(self.sb).to_le_bytes())
    }
    fn get_parent_ledger_hash(&self, out: &mut [u8]) -> HostResult<usize> {
        // The engine keeps the parent's own hash there (`pseudo_account_address` reads it too).
        put(out, &self.sb.base().header.parent_hash.0)
    }
    fn get_base_fee(&self, out: &mut [u8]) -> HostResult<usize> {
        put(out, &u32::try_from(base_fee(self.sb)).map_err(|_| HostError::InternalFatal)?.to_le_bytes())
    }
    fn is_amendment_enabled(&self, amendment: &[u8]) -> HostResult<i32> {
        if amendment.len() == 32 && amendments::enabled(self.sb, &hex::encode_upper(amendment)) {
            return Ok(1);
        }
        if amendment.len() > 64 {
            return Err(HostError::DataFieldTooLarge);
        }
        // An unknown name's hash is no enabled amendment's either.
        Ok(i32::from(std::str::from_utf8(amendment).is_ok_and(|name| enabled(self.sb, name))))
    }
    fn cache_ledger_obj(&self, id: &[u8], slot: i32) -> HostResult<i32> {
        let key = Hash256(of(id)?);
        let mut slots = self.slots.borrow_mut();
        let at = match usize::try_from(slot) {
            Ok(0) => slots.iter().position(Option::is_none).ok_or(HostError::SlotsFull)?,
            Ok(n) if n <= SLOTS => n - 1,
            _ => return Err(HostError::SlotOutRange),
        };
        slots[at] = json_at(self.sb, &key);
        if slots[at].is_some() { Ok(at as i32 + 1) } else { Err(HostError::LedgerObjNotFound) }
    }

    fn get_tx_field(&self, field: i32, out: &mut [u8]) -> HostResult<usize> {
        let field = self.field(field)?;
        put(out, &self.leaf(field, self.value(&self.tx.fields, field)?)?)
    }
    fn get_current_ledger_obj_field(&self, field: i32, out: &mut [u8]) -> HostResult<usize> {
        let field = self.field(field)?;
        put(out, &self.leaf(field, self.value(self.home()?, field)?)?)
    }
    fn get_ledger_obj_field(&self, slot: i32, field: i32, out: &mut [u8]) -> HostResult<usize> {
        let field = self.field(field)?;
        put(out, &self.slot(slot, |e| self.leaf(field, self.value(e, field)?))?)
    }
    fn get_tx_nested_field(&self, path: &[u8], out: &mut [u8]) -> HostResult<usize> {
        put(out, &self.found(self.locate(&self.tx.fields, path)?)?)
    }
    fn get_current_ledger_obj_nested_field(&self, path: &[u8], out: &mut [u8]) -> HostResult<usize> {
        well_formed(path)?;
        put(out, &self.found(self.locate(self.home()?, path)?)?)
    }
    fn get_ledger_obj_nested_field(&self, slot: i32, path: &[u8], out: &mut [u8]) -> HostResult<usize> {
        well_formed(path)?;
        put(out, &self.slot(slot, |e| self.found(self.locate(e, path)?))?)
    }
    fn get_tx_array_len(&self, field: i32) -> HostResult<i32> {
        self.array_len(&self.tx.fields, field)
    }
    fn get_current_ledger_obj_array_len(&self, field: i32) -> HostResult<i32> {
        if matches!(self.field(field)?.type_code, ARRAY | VECTOR256) { self.array_len(self.home()?, field) } else { Err(HostError::NoArray) }
    }
    fn get_ledger_obj_array_len(&self, slot: i32, field: i32) -> HostResult<i32> {
        if !matches!(self.field(field)?.type_code, ARRAY | VECTOR256) {
            return Err(HostError::NoArray);
        }
        self.slot(slot, |e| self.array_len(e, field))
    }
    fn get_tx_nested_array_len(&self, path: &[u8]) -> HostResult<i32> {
        self.locate(&self.tx.fields, path)?.len()
    }
    fn get_current_ledger_obj_nested_array_len(&self, path: &[u8]) -> HostResult<i32> {
        well_formed(path)?;
        self.locate(self.home()?, path)?.len()
    }
    fn get_ledger_obj_nested_array_len(&self, slot: i32, path: &[u8]) -> HostResult<i32> {
        well_formed(path)?;
        self.slot(slot, |e| self.locate(e, path)?.len())
    }

    fn check_signature(&self, message: &[u8], signature: &[u8], key: &[u8]) -> HostResult<i32> {
        let needs = match (key.len(), key.first().copied().unwrap_or(0)) {
            (33, 0xED | 0x02 | 0x03) | (1312, _) | (65, 0xF6) => None,
            // A reference to a published key, or a validator's: a kind of key, and it signs nothing here.
            (21, 0xF1) | (33, 0xF2) => return Ok(0),
            (897, 0x09) => Some("QuantumFalcon"),
            (49, 0xF7) => Some("QuantumShrincs"),
            (33, 0xF5) => Some("QuantumSphincs"),
            (1952, _) => Some("QuantumMLDSA65"),
            _ => return Err(HostError::InvalidParams),
        };
        if needs.is_some_and(|a| !enabled(self.sb, a)) {
            return Err(HostError::InvalidParams);
        }
        let node = NODE.get().ok_or(HostError::InternalFatal)?;
        Ok(i32::from((node.signed)(key, message, signature)))
    }

    fn account_keylet(&self, account: &[u8], out: &mut [u8]) -> HostResult<usize> {
        by_owner(keylet::account_root_key, account, out)
    }
    fn amm_keylet(&self, a: &[u8], b: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let ((ca, ia), (cb, ib)) = (currency(a)?, currency(b)?);
        if a.len() == 24 || b.len() == 24 || (ca, ia) == (cb, ib) {
            return Err(HostError::InvalidParams);
        }
        put(out, &keylet::amm_key(&ca, &ia, &cb, &ib).0)
    }
    fn check_keylet(&self, account: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        by_seq(keylet::check_key, account, seq, out)
    }
    fn credential_keylet(&self, subject: &[u8], issuer: &[u8], kind: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let (subject, issuer) = (of(subject)?, of(issuer)?);
        nobody(&[subject, issuer])?;
        if !(1..=64).contains(&kind.len()) {
            return Err(HostError::InvalidParams);
        }
        put(out, &keylet::credential_key(&subject, &issuer, kind).0)
    }
    fn delegate_keylet(&self, account: &[u8], authorize: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let (a, b) = two(account, authorize)?;
        put(out, &keylet::delegate_key(&a, &b).0)
    }
    fn deposit_preauth_keylet(&self, account: &[u8], authorize: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let (a, b) = two(account, authorize)?;
        put(out, &keylet::deposit_preauth_key(&a, &b).0)
    }
    fn did_keylet(&self, account: &[u8], out: &mut [u8]) -> HostResult<usize> {
        by_owner(keylet::did_key, account, out)
    }
    fn escrow_keylet(&self, account: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        by_seq(keylet::escrow_key, account, seq, out)
    }
    fn trust_line_keylet(&self, a: &[u8], b: &[u8], currency: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let currency = of::<20>(currency)?;
        let (a, b) = two(a, b)?;
        if currency == [0; 20] {
            return Err(HostError::InvalidParams);
        }
        put(out, &keylet::ripple_state_key(&a, &b, &currency).0)
    }
    fn mptoken_issuance_keylet(&self, issuer: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        by_seq(|id, seq| keylet::mpt_issuance_key(&mpt_id(id, seq)), issuer, seq, out)
    }
    fn mptoken_keylet(&self, id: &[u8], holder: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let (id, holder) = (of::<24>(id)?, of::<20>(holder)?);
        if id == [0; 24] {
            return Err(HostError::InvalidParams);
        }
        nobody(&[holder])?;
        put(out, &keylet::mptoken_key(&keylet::mpt_issuance_key(&id), &holder).0)
    }
    fn nftoken_offer_keylet(&self, account: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        by_seq(keylet::nft_offer_key, account, seq, out)
    }
    fn offer_keylet(&self, account: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        by_seq(keylet::offer_key, account, seq, out)
    }
    fn oracle_keylet(&self, account: &[u8], document: u32, out: &mut [u8]) -> HostResult<usize> {
        by_seq(keylet::oracle_key, account, document, out)
    }
    fn paychannel_keylet(&self, account: &[u8], destination: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        let (a, b) = two(account, destination)?;
        put(out, &keylet::pay_channel_key(&a, &b, seq).0)
    }
    fn permissioned_domain_keylet(&self, account: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        by_seq(keylet::permissioned_domain_key, account, seq, out)
    }
    fn signer_list_keylet(&self, account: &[u8], out: &mut [u8]) -> HostResult<usize> {
        by_owner(keylet::signers_key, account, out)
    }
    fn ticket_keylet(&self, account: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        by_seq(keylet::ticket_key, account, seq, out)
    }
    fn vault_keylet(&self, account: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        by_seq(keylet::vault_key, account, seq, out)
    }
    fn sponsorship_keylet(&self, sponsor: &[u8], sponsee: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let (a, b) = two(sponsor, sponsee)?;
        put(out, &index(b'>', &[&a, &b]).0)
    }
    fn loan_broker_keylet(&self, owner: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        by_seq(keylet::loan_broker_key, owner, seq, out)
    }
    fn loan_keylet(&self, broker: &[u8], seq: u32, out: &mut [u8]) -> HostResult<usize> {
        let broker = Hash256(of(broker)?);
        if broker.0 == [0; 32] {
            return Err(HostError::InvalidParams);
        }
        put(out, &keylet::loan_key(&broker, seq).0)
    }

    fn sha512_half(&self, data: &[u8], out: &mut [u8]) -> HostResult<usize> {
        put(out, &sha512_half(data))
    }
    /// A line in a node's own log: nothing a ledger holds.
    fn trace(&self, _: &str, _: TraceDataType, _: &[u8]) -> HostResult<()> {
        Ok(())
    }
    fn update_data(&self, data: &[u8]) -> HostResult<i32> {
        if data.len() > MOST {
            return Err(HostError::DataFieldTooLarge);
        }
        *self.data.borrow_mut() = Some(data.to_vec());
        Ok(data.len() as i32)
    }

    fn get_nft(&self, account: &[u8], id: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let (account, id) = (of::<20>(account)?, of::<32>(id)?);
        nobody(&[account])?;
        if id == [0; 32] {
            return Err(HostError::InvalidParams);
        }
        let token = crate::tx::nftoken::held(self.sb, &account, &Hash256(id)).ok_or(HostError::LedgerObjNotFound)?;
        let uri = token["URI"].as_str().and_then(|u| hex::decode(u).ok()).ok_or(HostError::FieldNotFound)?;
        put(out, &uri)
    }
    fn get_nft_issuer(&self, id: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let id = of::<32>(id)?;
        if id[4..24] == [0; 20] {
            return Err(HostError::InvalidParams);
        }
        put(out, &id[4..24])
    }
    fn get_nft_taxon(&self, id: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let id = of::<32>(id)?;
        let word = |at: usize| u32::from_be_bytes([id[at], id[at + 1], id[at + 2], id[at + 3]]);
        put(out, &(word(24) ^ word(28).wrapping_mul(384_160_001).wrapping_add(2459)).to_le_bytes())
    }
    fn get_nft_flags(&self, id: &[u8]) -> HostResult<i32> {
        let id = of::<32>(id)?;
        Ok(i32::from(u16::from_be_bytes([id[0], id[1]])))
    }
    fn get_nft_transfer_fee(&self, id: &[u8]) -> HostResult<i32> {
        let id = of::<32>(id)?;
        Ok(i32::from(u16::from_be_bytes([id[2], id[3]])))
    }
    fn get_nft_sequence(&self, id: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let id = of::<32>(id)?;
        put(out, &u32::from_be_bytes([id[28], id[29], id[30], id[31]]).to_le_bytes())
    }

    fn float_from_int(&self, x: i64, out: &mut [u8], mode: i32) -> HostResult<usize> {
        float(out, Number::new(x, 0, rounding(mode)?))
    }
    fn float_from_uint(&self, x: &[u8], out: &mut [u8], mode: i32) -> HostResult<usize> {
        let x = u64::from_le_bytes(of(x)?);
        float(out, Number::from_parts(false, u128::from(x), 0, rounding(mode)?))
    }
    fn float_from_stamount(&self, amount: &[u8], out: &mut [u8], mode: i32) -> HostResult<usize> {
        let a = self.amount(amount).ok_or(HostError::InvalidParams)?;
        rounding(mode)?;
        float(out, Ok(a.number()))
    }
    fn float_from_stnumber(&self, bytes: &[u8], out: &mut [u8], mode: i32) -> HostResult<usize> {
        let how = rounding(mode);
        let n = number(bytes, how.unwrap_or(Rounding::ToNearest)).ok_or(HostError::InvalidParams)?;
        how?;
        float(out, Ok(n))
    }
    fn float_to_int(&self, x: &[u8], out: &mut [u8], mode: i32) -> HostResult<usize> {
        let how = rounding(mode)?;
        let n = number(x, how).ok_or(HostError::FloatInputMalformed)?;
        put(out, &n.to_drops(how).map_err(|_| HostError::FloatComputationError)?.to_le_bytes())
    }
    fn float_to_mant_exp(&self, x: &[u8], mantissa: &mut [u8], exponent: &mut [u8]) -> HostResult<usize> {
        let (m, e) = parts(&number(x, Rounding::ToNearest).ok_or(HostError::FloatInputMalformed)?);
        Ok(put(mantissa, &m.to_le_bytes())? + put(exponent, &e.to_le_bytes())?)
    }
    fn float_from_mant_exp(&self, mantissa: i64, exponent: i32, out: &mut [u8], mode: i32) -> HostResult<usize> {
        let n = Number::new(mantissa, exponent, rounding(mode)?).map_err(|_| HostError::FloatInputMalformed)?;
        float(out, Ok(n))
    }
    fn float_compare(&self, x: &[u8], y: &[u8]) -> HostResult<FloatOrdering> {
        let read = |b| number(b, Rounding::ToNearest).ok_or(HostError::FloatInputMalformed);
        let (x, y) = (read(x)?, read(y)?);
        Ok(if x < y {
            FloatOrdering::Less
        } else if x == y {
            FloatOrdering::Equal
        } else {
            FloatOrdering::Greater
        })
    }
    fn float_add(&self, x: &[u8], y: &[u8], out: &mut [u8], mode: i32) -> HostResult<usize> {
        floats(x, y, out, mode, Number::add)
    }
    fn float_subtract(&self, x: &[u8], y: &[u8], out: &mut [u8], mode: i32) -> HostResult<usize> {
        floats(x, y, out, mode, Number::sub)
    }
    fn float_multiply(&self, x: &[u8], y: &[u8], out: &mut [u8], mode: i32) -> HostResult<usize> {
        floats(x, y, out, mode, Number::mul)
    }
    fn float_divide(&self, x: &[u8], y: &[u8], out: &mut [u8], mode: i32) -> HostResult<usize> {
        floats(x, y, out, mode, Number::div)
    }
    fn float_power(&self, x: &[u8], n: i32, out: &mut [u8], mode: i32) -> HostResult<usize> {
        let n = u32::try_from(n).ok().filter(|n| *n <= 32_768).ok_or(HostError::FloatInputMalformed)?;
        let how = rounding(mode)?;
        let x = number(x, how).ok_or(HostError::FloatInputMalformed)?;
        if x.is_zero() && n == 0 {
            return Err(HostError::InvalidParams);
        }
        float(out, x.power_frac(n, 1, how))
    }

    fn instance_param(&self, at: i32, kind: i32, out: &mut [u8]) -> HostResult<usize> {
        put(out, &self.contract()?.parameter(&self.defs, true, at, kind)?)
    }
    fn function_param(&self, at: i32, kind: i32, out: &mut [u8]) -> HostResult<usize> {
        put(out, &self.contract()?.parameter(&self.defs, false, at, kind)?)
    }
    fn get_data_object_field(&self, account: &[u8], key: &str, out: &mut [u8]) -> HostResult<usize> {
        put(out, &self.contract()?.kept(account, None, key, None)?)
    }
    fn get_data_nested_object_field(&self, account: &[u8], key: &str, nested: &str, out: &mut [u8]) -> HostResult<usize> {
        put(out, &self.contract()?.kept(account, None, key, Some(nested))?)
    }
    fn get_data_array_element_field(&self, account: &[u8], key: &str, at: i32, out: &mut [u8]) -> HostResult<usize> {
        put(out, &self.contract()?.kept(account, Some(at), key, None)?)
    }
    fn get_data_nested_array_element_field(&self, account: &[u8], key: &str, at: i32, nested: &str, out: &mut [u8]) -> HostResult<usize> {
        put(out, &self.contract()?.kept(account, Some(at), key, Some(nested))?)
    }
    fn set_data_object_field(&self, account: &[u8], key: &str, value: &[u8]) -> HostResult<i32> {
        self.contract()?.keep(account, None, key, None, value)
    }
    fn set_data_nested_object_field(&self, account: &[u8], key: &str, nested: &str, value: &[u8]) -> HostResult<i32> {
        self.contract()?.keep(account, None, key, Some(nested), value)
    }
    fn set_data_array_element_field(&self, account: &[u8], key: &str, at: i32, value: &[u8]) -> HostResult<i32> {
        self.contract()?.keep(account, Some(at), key, None, value)
    }
    fn set_data_nested_array_element_field(&self, account: &[u8], key: &str, at: i32, nested: &str, value: &[u8]) -> HostResult<i32> {
        self.contract()?.keep(account, Some(at), key, Some(nested), value)
    }
    fn build_txn(&self, kind: i32) -> HostResult<i32> {
        self.contract()?.build(&self.defs, kind)
    }
    fn add_txn_field(&self, at: i32, field: i32, data: &[u8]) -> HostResult<i32> {
        let contract = self.contract()?;
        let at = usize::try_from(at).map_err(|_| HostError::IndexOutOfBounds)?;
        if data.len() > MOST {
            return Err(HostError::DataFieldTooLarge);
        }
        contract.add(at, self.field(field)?, data)
    }
    fn emit_built_txn(&self, at: i32, out: &mut [u8]) -> HostResult<usize> {
        let contract = self.contract()?;
        let at = usize::try_from(at).map_err(|_| HostError::IndexOutOfBounds)?;
        put(out, &contract.send_built(&self.defs, at)?.to_le_bytes())
    }
    fn emit_txn(&self, tx: &[u8], out: &mut [u8]) -> HostResult<usize> {
        let contract = self.contract()?;
        if tx.len() > MOST {
            return Err(HostError::DataFieldTooLarge);
        }
        put(out, &contract.send(&self.defs, self.defs.decode(tx).map_err(|_| HostError::InvalidParams)?)?.to_le_bytes())
    }
    fn emit_event(&self, name: &str, data: &[u8]) -> HostResult<i32> {
        self.contract()?.event(name, data)
    }
}

/// `invokeWithLocator`'s own check, ahead of what the path is looked up in.
fn well_formed(path: &[u8]) -> HostResult<()> {
    if path.is_empty() || path.len() % 4 != 0 { Err(HostError::LocatorMalformed) } else { Ok(()) }
}

/// `makeMptID`.
fn mpt_id(issuer: &[u8; 20], seq: u32) -> [u8; 24] {
    let mut id = [0; 24];
    id[..4].copy_from_slice(&seq.to_be_bytes());
    id[4..].copy_from_slice(issuer);
    id
}
