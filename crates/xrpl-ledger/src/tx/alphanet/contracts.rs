//! Contracts (amendment `SmartContract`): code in the ledger that anybody may call, with an account of its own, what it keeps for
//! others, and transactions it sends. `ContractCreate.cpp`, `ContractModify.cpp`, `ContractDelete.cpp`, `ContractCall.cpp`,
//! `ContractUtils.cpp`, `ContractHostFuncImpl.cpp`, `STJson.cpp`.

use std::cell::RefCell;
use std::collections::BTreeMap;

use xrpl_core::codec::definitions::{Definitions, FieldDef};
use xrpl_core::codec::field::{decode_vl, encode_vl, FieldId};
use xrpl_host_functions::{HostError, HostResult};

use super::code::{of, run, takes, template, Host, MOST};
use super::*;
use crate::ledger::canon::canon_for_encode;
use crate::tx::misc::{create_pseudo_account, PseudoOwner};

type Id = [u8; 20];

const SOURCE: &str = "ContractSource";
const CONTRACT: &str = "Contract";
const DATA: &str = "ContractData";
/// `tfImmutable`, `tfCodeImmutable`, `tfABIImmutable`, `tfUndeletable`.
const IMMUTABLE: u32 = 0x0001_0000;
const CODE_IMMUTABLE: u32 = 0x0002_0000;
const ABI_IMMUTABLE: u32 = 0x0004_0000;
const UNDELETABLE: u32 = 0x0008_0000;
const SEND_AMOUNT: u32 = 0x0001_0000;
const SEND_TOKEN: u32 = 0x0002_0000;
const INNER: u32 = 0x4000_0000;
const REJECTED: TxResult = TxResult::Own(super::REJECTED);
const BAD_PARAMETERS: TxResult = TxResult::Own("tecINVALID_PARAMETERS");

fn source_key(hash: &Hash256) -> Hash256 {
    index(b'Z', &[&hash.0])
}

fn data_key(owner: &Id, contract: &Id) -> Hash256 {
    index(b'b', &[owner, contract])
}

// ---- what a contract keeps (`STJson`) -------------------------------------------------------------------------------

/// An object by its keys in the order of their bytes, or a list; a place in either may be empty.
#[derive(Clone, PartialEq, Debug)]
pub(super) enum Kept {
    Object(BTreeMap<Vec<u8>, Option<Item>>),
    List(Vec<Option<Item>>),
}

#[derive(Clone, PartialEq, Debug)]
pub(super) enum Item {
    /// The type's number, and the value as a field of that type is written.
    Leaf(u8, Vec<u8>),
    Nested(Kept),
}

const JSON: u8 = 29;

fn prefixed(bytes: &[u8]) -> Vec<u8> {
    [&encode_vl(bytes.len()).unwrap_or_default()[..], bytes].concat()
}

/// The bytes after a length, and what follows them.
fn split_vl(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, used) = decode_vl(bytes).ok()?;
    let rest = &bytes[used..];
    (rest.len() >= len).then(|| rest.split_at(len))
}

impl Item {
    fn bytes(&self) -> Vec<u8> {
        match self {
            Item::Leaf(_, b) => b.clone(),
            Item::Nested(k) => k.blob(),
        }
    }

    /// `STJson::parseValue`: a type and a value of it, and what follows.
    fn read<'b>(defs: &Definitions, bytes: &'b [u8], depth: u8) -> Option<(Item, &'b [u8])> {
        let (kind, rest) = bytes.split_first()?;
        let whole = |n: usize| (rest.len() >= n).then(|| rest.split_at(n));
        let (value, after) = match kind {
            16 => whole(1)?,
            1 => whole(2)?,
            2 => whole(4)?,
            3 => whole(8)?,
            4 => whole(16)?,
            17 | 26 => whole(20)?,
            21 => whole(24)?,
            5 => whole(32)?,
            7 => {
                let (_, after) = split_vl(rest)?;
                rest.split_at(rest.len() - after.len())
            }
            8 => {
                let (id, after) = split_vl(rest)?;
                if !matches!(id.len(), 0 | 20) {
                    return None;
                }
                rest.split_at(rest.len() - after.len())
            }
            6 => whole(match rest.first()? {
                b if b & 0x80 != 0 => 48,
                b if b & 0x20 != 0 => 33,
                _ => 8,
            })?,
            24 => {
                let (_, mut len) = (whole(20)?, 40);
                if rest[..20] == [0; 20] {
                    len = 20;
                } else if rest.get(20..40)? == [&[0; 19][..], &[1]].concat() {
                    len = 44;
                }
                whole(len)?
            }
            29 => {
                let (kept, after) = Kept::read(defs, rest, depth)?;
                return Some((Item::Nested(kept), after));
            }
            _ => return None,
        };
        // An amount or an asset has forms that are none.
        let name = match kind {
            6 => "Amount",
            24 => "Asset",
            _ => return Some((Item::Leaf(*kind, value.to_vec()), after)),
        };
        let field = defs.field(name)?;
        let head = FieldId::new(field.type_code, field.field_code).encode();
        let again = defs.encode(&defs.decode(&[&head[..], value].concat()).ok()?).ok()?;
        Some((Item::Leaf(*kind, again[head.len()..].to_vec()), after))
    }
}

impl Kept {
    /// `STJson::add`.
    pub(super) fn blob(&self) -> Vec<u8> {
        let value = |i: &Option<Item>| match i {
            None => prefixed(&[]),
            Some(i) => prefixed(&[&[if let Item::Leaf(k, _) = i { *k } else { JSON }][..], &i.bytes()].concat()),
        };
        let mut body = Vec::new();
        match self {
            Kept::Object(all) => {
                body.push(0);
                all.iter().for_each(|(k, v)| body.extend([prefixed(k), value(v)].concat()));
            }
            Kept::List(all) => {
                body.push(1);
                all.iter().for_each(|v| body.extend(value(v)));
            }
        }
        prefixed(&body)
    }

    /// `STJson::parse`.
    fn read<'b>(defs: &Definitions, bytes: &'b [u8], depth: u8) -> Option<(Kept, &'b [u8])> {
        if depth > 2 {
            return None;
        }
        let (body, after) = split_vl(bytes)?;
        let (kind, mut body) = body.split_first()?;
        let entry = |body: &mut &[u8]| -> Option<Option<Item>> {
            let (value, rest) = split_vl(body)?;
            *body = rest;
            if value.is_empty() {
                return Some(None);
            }
            let (item, left) = Item::read(defs, value, depth + 1)?;
            left.is_empty().then_some(Some(item))
        };
        let kept = match kind {
            0 => {
                let mut all = BTreeMap::new();
                while !body.is_empty() {
                    let (key, rest) = split_vl(body)?;
                    body = rest;
                    if all.insert(key.to_vec(), entry(&mut body)?).is_some() {
                        return None;
                    }
                }
                Kept::Object(all)
            }
            1 => {
                let mut all = Vec::new();
                while !body.is_empty() {
                    let item = entry(&mut body)?;
                    if matches!(item, Some(Item::Nested(Kept::List(_)))) {
                        return None;
                    }
                    all.push(item);
                }
                Kept::List(all)
            }
            _ => return None,
        };
        Some((kept, after))
    }

    /// `STJson::fromBlob`.
    fn from_blob(defs: &Definitions, bytes: &[u8]) -> Option<Kept> {
        Kept::read(defs, bytes, 0).filter(|(_, after)| after.is_empty()).map(|(k, _)| k)
    }

    /// As an entry of the ledger holds it: without its length, which is the field's.
    fn of_entry(defs: &Definitions, entry: &Value) -> Option<Kept> {
        Kept::from_blob(defs, &prefixed(&hex::decode(entry["ContractJson"].as_str()?).ok()?))
    }

    fn json(&self) -> Value {
        let blob = self.blob();
        json!(hex::encode_upper(split_vl(&blob).map_or(&[][..], |(b, _)| b)))
    }

    fn is_empty(&self) -> bool {
        match self {
            Kept::Object(o) => o.is_empty(),
            Kept::List(l) => l.is_empty(),
        }
    }

    /// `getDepth`.
    fn depth(&self) -> u8 {
        let nested = |i: &Option<Item>| if let Some(Item::Nested(k)) = i { Some(1 + k.depth()) } else { None };
        match self {
            Kept::Object(o) => o.values().find_map(nested),
            Kept::List(l) => l.iter().find_map(nested),
        }
        .unwrap_or(0)
    }

    fn object(&mut self) -> Option<&mut BTreeMap<Vec<u8>, Option<Item>>> {
        if let Kept::Object(o) = self { Some(o) } else { None }
    }

    /// `setObjectField`; `None`: it throws.
    fn set(&mut self, key: &str, value: Item) -> Option<()> {
        self.object()?.insert(key.into(), Some(value));
        Some(())
    }

    /// The nested object or list under a key, made if there is none (`fresh`).
    fn under(&mut self, key: &str, wants: fn(&Kept) -> bool, fresh: Kept) -> Option<&mut Kept> {
        let at = self.object()?.entry(key.into()).or_insert(None);
        if !matches!(at, Some(Item::Nested(k)) if wants(k)) {
            *at = Some(Item::Nested(fresh));
        }
        if let Some(Item::Nested(k)) = at { Some(k) } else { None }
    }

    /// `setArrayElementField`.
    fn set_in(&mut self, at: usize, key: &str, value: Item) -> Option<()> {
        let Kept::List(all) = self else { return None };
        if at >= all.len() {
            all.resize(at + 1, None);
        }
        if !matches!(all[at], Some(Item::Nested(_))) {
            all[at] = Some(Item::Nested(Kept::Object(BTreeMap::new())));
        }
        if let Some(Item::Nested(k)) = &mut all[at] { k.set(key, value) } else { None }
    }

    /// `getObjectField`.
    fn get(&self, key: &str) -> Option<&Item> {
        if let Kept::Object(o) = self { o.get(key.as_bytes())?.as_ref() } else { None }
    }

    fn nested(&self, key: &str) -> Option<&Kept> {
        if let Some(Item::Nested(k)) = self.get(key) { Some(k) } else { None }
    }

    /// `getArrayElementField`.
    fn get_in(&self, at: usize, key: &str) -> Option<&Item> {
        let Kept::List(all) = self else { return None };
        if let Some(Item::Nested(k)) = all.get(at)?.as_ref() { k.get(key) } else { None }
    }
}

// ---- a call as its code sees it -------------------------------------------------------------------------------------

/// What a call works with beside the ledger (`ContractContext`).
pub(super) struct Contract<'a, 'b> {
    tx: &'a TxFields,
    sb: &'a Sandbox<'b>,
    defs: Definitions,
    account: Id,
    /// The values the contract was made with, and those of the call.
    made_with: Vec<Value>,
    called_with: Vec<Value>,
    now: RefCell<Now<'b>>,
}

/// What changes while the code runs.
struct Now<'b> {
    /// What is kept for whom, and whether that was changed.
    data: BTreeMap<Id, (bool, Kept)>,
    changes: usize,
    built: Vec<Value>,
    next: u32,
    /// The ledger after what was sent so far.
    view: Option<Sandbox<'b>>,
    sent: Vec<Value>,
    events: usize,
}

impl<'a, 'b> Contract<'a, 'b> {
    fn new(tx: &'a TxFields, sb: &'a Sandbox<'b>, account: Id, made_with: Vec<Value>, called_with: Vec<Value>) -> Self {
        let next = root(sb, &account).and_then(|r| u32_of(&r, "Sequence")).unwrap_or(0);
        let now = Now { data: BTreeMap::new(), changes: 0, built: Vec::new(), next, view: None, sent: Vec::new(), events: 0 };
        Contract { tx, sb, defs: Definitions::active(), account, made_with, called_with, now: RefCell::new(now) }
    }

    /// `getFieldBytesFromSTData`.
    pub(super) fn parameter(&self, defs: &Definitions, made: bool, at: i32, kind: i32) -> HostResult<Vec<u8>> {
        let (Ok(at), Ok(kind)) = (usize::try_from(at), u16::try_from(kind)) else { return Err(HostError::InvalidParams) };
        let value = if made { &self.made_with } else { &self.called_with }.get(at).ok_or(HostError::IndexOutOfBounds)?;
        let mut one = json!({ "ParameterValue": value });
        canon_for_encode(&mut one);
        let field = defs.field("ParameterValue").ok_or(HostError::InternalFatal)?;
        let bytes = defs.encode(&one).map_err(|_| HostError::InvalidParams)?;
        let bytes = &bytes[FieldId::new(field.type_code, field.field_code).encode().len()..];
        let (of, value) = bytes.split_first_chunk::<2>().ok_or(HostError::InvalidParams)?;
        if u16::from_be_bytes(*of) != kind {
            return Err(HostError::InvalidParams);
        }
        Ok(match kind {
            1..=3 => value.iter().rev().copied().collect(),
            7 | 8 => split_vl(value).ok_or(HostError::InternalFatal)?.0.to_vec(),
            _ => value.to_vec(),
        })
    }

    /// `getDataOrCache`.
    fn data_of(&self, owner: &Id) -> HostResult<Kept> {
        if root(self.sb, owner).is_none() {
            return Err(HostError::InvalidAccount);
        }
        let mut now = self.now.borrow_mut();
        if let Some((_, kept)) = now.data.get(owner) {
            return Ok(kept.clone());
        }
        let entry = read(self.sb, &data_key(owner, &self.account), DATA).ok_or(HostError::LedgerObjNotFound)?;
        let kept = Kept::of_entry(&self.defs, &entry).ok_or(HostError::InternalFatal)?;
        now.data.insert(*owner, (false, kept.clone()));
        Ok(kept)
    }

    /// The four `getData…Field`: a field of the object, of an object in it, of an object in the list, or of one in a list in it.
    pub(super) fn kept(&self, owner: &[u8], at: Option<i32>, key: &str, nested: Option<&str>) -> HostResult<Vec<u8>> {
        let at = at.map(usize::try_from).transpose().map_err(|_| HostError::IndexOutOfBounds)?;
        let data = self.data_of(&of(owner)?)?;
        let is_list = matches!(data, Kept::List(_));
        if at.is_some() && is_list != nested.is_none() {
            return Err(HostError::InvalidState);
        }
        let item = match (at, nested) {
            (None, None) => data.get(key),
            (None, Some(n)) => data.nested(key).and_then(|k| k.get(n)),
            (Some(i), None) => data.get_in(i, key),
            (Some(i), Some(n)) => data.nested(key).and_then(|k| k.get_in(i, n)),
        };
        Ok(item.ok_or(HostError::InvalidField)?.bytes())
    }

    /// The four `setData…Field`. An empty value takes the field of the object away.
    pub(super) fn keep(&self, owner: &[u8], at: Option<i32>, key: &str, nested: Option<&str>, value: &[u8]) -> HostResult<i32> {
        let owner = of(owner)?;
        let at = at.map(usize::try_from).transpose().map_err(|_| HostError::IndexOutOfBounds)?;
        let gone = value.is_empty() && at.is_none() && nested.is_none();
        let item = if gone {
            None
        } else {
            if value.len() > MOST {
                return Err(HostError::DataFieldTooLarge);
            }
            let read = Item::read(&self.defs, value, 1).filter(|(_, left)| left.is_empty());
            Some(read.ok_or(HostError::InvalidParams)?.0)
        };
        if at.is_some_and(|i| i >= MOST) {
            return Err(HostError::IndexOutOfBounds);
        }
        let mut data = match self.data_of(&owner) {
            Err(HostError::LedgerObjNotFound) => Kept::Object(BTreeMap::new()),
            other => other?,
        };
        let is_list = matches!(data, Kept::List(_));
        if at.is_some() && nested.is_none() {
            // A list, or nothing yet.
            if !is_list {
                if !data.is_empty() {
                    return Err(HostError::InvalidState);
                }
                data = Kept::List(Vec::new());
            }
        } else if is_list {
            return Err(HostError::InvalidState);
        }
        let deep = match &item {
            Some(Item::Nested(k)) => 1 + k.depth(),
            _ => 0,
        };
        let inside = u8::from(at.is_some() || nested.is_some());
        let done = match (item, at, nested) {
            _ if deep > 0 && inside + deep > 1 => None,
            (None, ..) => data.object().map(|o| {
                o.remove(key.as_bytes());
            }),
            (Some(v), None, None) => data.set(key, v),
            (Some(v), None, Some(n)) => data.under(key, |_| true, Kept::Object(BTreeMap::new())).and_then(|k| k.set(n, v)),
            (Some(v), Some(i), None) => data.set_in(i, key, v),
            (Some(v), Some(i), Some(n)) => data.under(key, |k| matches!(k, Kept::List(_)), Kept::List(Vec::new())).and_then(|k| k.set_in(i, n, v)),
        };
        done.ok_or(HostError::InvalidParams)?;
        self.changed(owner, data, gone)
    }

    /// `setDataCache`.
    fn changed(&self, owner: Id, data: Kept, only_less: bool) -> HostResult<i32> {
        let mut now = self.now.borrow_mut();
        if now.changes >= 1000 {
            return Err(HostError::InvalidState);
        }
        if data.blob().len() > MOST {
            return Err(HostError::DataFieldTooLarge);
        }
        let spare = i128::from(balance(self.sb, &owner)) - i128::from(reserve(self.sb, &owner, 0));
        if !only_less && spare < i128::from(fees::reserve_inc(self.sb).max(1)) {
            return Err(HostError::InvalidState);
        }
        now.changes += 1;
        now.data.insert(owner, (true, data));
        Ok(0)
    }

    pub(super) fn build(&self, defs: &Definitions, kind: i32) -> HostResult<i32> {
        let kind = u16::try_from(kind).map_err(|_| HostError::InvalidParams)?;
        let name = defs.transaction_type_name(kind).filter(|n| may_be_sent(n)).ok_or(HostError::SubmitTxnFailure)?;
        let mut now = self.now.borrow_mut();
        let mut tx = json!({"TransactionType": name, "Fee": "0", "Flags": INNER, "Sequence": now.next,
            "Account": hex::encode(self.account), "SigningPubKey": ""});
        if let Some(network) = self.tx.fields.get("NetworkID") {
            tx["NetworkID"] = network.clone();
        }
        now.built.push(tx);
        now.next = now.next.wrapping_add(1);
        Ok(now.built.len() as i32 - 1)
    }

    pub(super) fn add(&self, at: usize, field: &FieldDef, data: &[u8]) -> HostResult<i32> {
        let mut now = self.now.borrow_mut();
        let tx = now.built.get_mut(at).ok_or(HostError::IndexOutOfBounds)?;
        let kind = tx["TransactionType"].as_str().unwrap_or_default();
        if !template(kind).is_some_and(|t| t.iter().any(|(name, _)| *name == field.name)) {
            return Err(HostError::FieldNotFound);
        }
        let one = [&FieldId::new(field.type_code, field.field_code).encode()[..], data].concat();
        let read = self.defs.decode(&one).ok().filter(|v| v.as_object().is_some_and(|o| o.len() == 1));
        tx[&field.name] = read.ok_or(HostError::InvalidParams)?[&field.name].take();
        Ok(0)
    }

    pub(super) fn send_built(&self, defs: &Definitions, at: usize) -> HostResult<i32> {
        let mut tx = {
            let mut now = self.now.borrow_mut();
            let tx = now.built.get_mut(at).ok_or(HostError::IndexOutOfBounds)?;
            tx["Flags"] = json!(flags(tx) | INNER);
            tx.clone()
        };
        canon_for_encode(&mut tx);
        if !complete(&tx) {
            return Err(HostError::SubmitTxnFailure);
        }
        self.sent(defs, tx)
    }

    pub(super) fn send(&self, defs: &Definitions, mut tx: Value) -> HostResult<i32> {
        if !complete(&tx) {
            return Err(HostError::InvalidParams);
        }
        if flags(&tx) & INNER == 0 {
            let id = crate::tx::batch::txn_id(&tx).ok_or(HostError::InvalidParams)?;
            tx["Flags"] = json!(flags(&tx) | INNER);
            tx[crate::tx::batch::FILED_AS] = json!(id);
        }
        self.sent(defs, tx)
    }

    /// A transaction of the contract's own account, tried on the ledger as those before left it. Its result's number.
    fn sent(&self, defs: &Definitions, tx: Value) -> HostResult<i32> {
        const ANOTHERS: [&str; 4] = ["Sponsor", "SponsorFlags", "SponsorSignature", "CounterpartySignature"];
        let kind = tx["TransactionType"].as_str().unwrap_or_default();
        if account(&tx, "Account") != Some(self.account) || !may_be_sent(kind) || ANOTHERS.iter().any(|f| has(&tx, f)) {
            return Err(HostError::SubmitTxnFailure);
        }
        let mut now = self.now.borrow_mut();
        let view = now.view.get_or_insert_with(|| {
            let mut view = Sandbox::new(self.sb.base_ref());
            view.restore_snapshot(self.sb.snapshot());
            view
        });
        let (result, applied) = crate::tx::batch::try_inner(&tx, view);
        if applied {
            now.sent.push(tx);
        }
        defs.transaction_result_code(result.code_str()).map_err(|_| HostError::InternalFatal)
    }

    pub(super) fn event(&self, _name: &str, data: &[u8]) -> HostResult<i32> {
        if data.len() > MOST {
            return Err(HostError::DataFieldTooLarge);
        }
        Kept::from_blob(&self.defs, data).ok_or(HostError::InvalidParams)?;
        let mut now = self.now.borrow_mut();
        if now.events >= 1000 {
            return Err(HostError::InvalidState);
        }
        // An event is in the transaction's metadata only.
        now.events += 1;
        Ok(0)
    }
}

/// `Emitable::isEmitable`: every type but these.
fn may_be_sent(kind: &str) -> bool {
    const NEVER: [&str; 12] = [
        "SetRegularKey", "SignerListSet", "DepositPreauth", "AccountDelete", "DelegateSet", "Batch", "LoanSet", "ContractUserDelete",
        "ContractCall", "EnableAmendment", "SetFee", "UNLModify",
    ];
    !NEVER.contains(&kind) && template(kind).is_some()
}

/// `STObject::applyTemplate`: what the type requires is there, and nothing it does not know.
fn complete(tx: &Value) -> bool {
    let Some(t) = tx["TransactionType"].as_str().and_then(template) else { return false };
    let known = |name: &String| t.iter().any(|(n, _)| n == name);
    t.iter().all(|(n, required)| !required || has(tx, n)) && tx.as_object().is_some_and(|o| o.keys().all(known))
}

// ---- payments that come with a call ---------------------------------------------------------------------------------

/// A list of `{"Parameter": …}`.
fn parameters(of: &Value, list: &str) -> Vec<Value> {
    of[list].as_array().into_iter().flatten().map(|p| p["Parameter"].clone()).collect()
}

fn flag(p: &Value) -> u32 {
    u32_of(p, "ParameterFlag").unwrap_or(0)
}

fn paid(p: &Value) -> Said<Amount> {
    amount(&p["ParameterValue"], "value").ok_or(TxResult::TefException)
}

fn token(p: &Value) -> Said<Hash256> {
    hash(&p["ParameterValue"], "value").ok_or(TxResult::TefException)
}

/// `preclaimFlagParameters`.
fn can_send(sb: &Sandbox, from: &Id, to: &Id, all: &[Value], fee: u64) -> Step {
    let mut costs: Vec<Amount> = Vec::new();
    for p in all {
        match flag(p) {
            SEND_AMOUNT => {
                let a = paid(p)?;
                let by = issuer(&a.asset);
                let free = a.asset == HeldAsset::Xrp || by == *from || by == *to;
                let cost = if free { a } else { holding::add_transfer_fee(&a, holding::asset_transfer_rate(sb, &a.asset)).map_err(|_| TxResult::TefException)? };
                match costs.iter_mut().find(|c| c.asset == cost.asset) {
                    Some(c) => *c = vaults::plus(c, &cost)?,
                    None => costs.push(cost),
                }
            }
            SEND_TOKEN => {
                no(crate::tx::nftoken::held(sb, from, &token(p)?).is_none(), TxResult::NoEntry)?;
            }
            _ => {}
        }
    }
    costs.iter().try_for_each(|c| can_transfer(sb, from, to, c, fee))
}

/// `canTransferFT`, as contracts ask it.
fn can_transfer(sb: &Sandbox, from: &Id, to: &Id, a: &Amount, fee: u64) -> Step {
    const DEFAULT_RIPPLE: u32 = 0x0080_0000;
    let by = issuer(&a.asset);
    let (auth, frozen) = match &a.asset {
        HeldAsset::Xrp => {
            let free = i128::from(holding::xrp_liquid(sb, from)) - i128::from(fee);
            return no(free < i128::from(a.mantissa), TxResult::Unfunded);
        }
        HeldAsset::Iou { currency, .. } => {
            let r = root(sb, &by).ok_or(TxResult::NoIssuer)?;
            no(flags(&r) & DEFAULT_RIPPLE == 0, TxResult::NoRipple)?;
            no(!sb.exists(&keylet::ripple_state_key(from, &by, currency)), TxResult::NoLine)?;
            (AuthType::Legacy, TxResult::Frozen)
        }
        HeldAsset::Mpt(id) => {
            let key = keylet::mpt_issuance_key(id);
            no(!sb.exists(&key) || !sb.exists(&keylet::mptoken_key(&key, from)), TxResult::ObjectNotFound)?;
            (AuthType::WeakAuth, TxResult::Locked)
        }
    };
    for id in [from, to] {
        step(holding::require_auth(sb, &a.asset, id, auth))?;
    }
    no(holding::is_frozen(sb, from, &a.asset) || holding::is_frozen(sb, to, &a.asset), frozen)?;
    let held = holding::account_holds(sb, from, &a.asset, false, false);
    no(held.is_zero() || held.negative || held.number() < a.number(), TxResult::InsufficientFunds)?;
    no(matches!(a.asset, HeldAsset::Iou { .. }) && !can_add(&held, a), TxResult::PrecisionLoss)
}

/// `doApplyFlagParameters`.
fn send(sb: &mut Sandbox, from: &Id, to: &Id, all: &[Value]) -> Step {
    for p in all {
        match flag(p) {
            SEND_AMOUNT => step(holding::account_send(sb, from, to, &paid(p)?, false))?,
            SEND_TOKEN => step(crate::tx::nftoken::transfer_token(sb, from, to, &token(p)?))?,
            _ => {}
        }
    }
    Ok(())
}

// ---- making, changing, deleting -------------------------------------------------------------------------------------

/// `sourceHash`: of the code the transaction carries, or the one it names.
fn source_hash(tx: &TxFields) -> Said<Hash256> {
    match tx.fields["ContractCode"].as_str() {
        Some(code) => Ok(Hash256(sha512_half(&hex::decode(code).map_err(|_| TxResult::Malformed)?))),
        None => hash(&tx.fields, "ContractHash").ok_or(TxResult::Malformed),
    }
}

/// How often a source is in use.
fn uses(source: &Value) -> u64 {
    source["ReferenceCount"].as_str().and_then(|n| u64::from_str_radix(n, 16).ok()).or(source["ReferenceCount"].as_u64()).unwrap_or(0)
}

fn put_uses(sb: &mut Sandbox, k: Hash256, mut source: Value, n: u64) {
    if n == 0 {
        return sb.delete(k);
    }
    source["ReferenceCount"] = json!(format!("{n:x}"));
    put_json(sb, k, &source);
}

/// The source of this hash has a use more; made if nobody used it.
fn use_source(tx: &TxFields, sb: &mut Sandbox, id: &Hash256) {
    let k = source_key(id);
    if let Some(source) = read(sb, &k, SOURCE) {
        let n = uses(&source) + 1;
        return put_uses(sb, k, source, n);
    }
    let mut source = json!({"LedgerEntryType": SOURCE, "Flags": 0, "ContractHash": hex::encode_upper(id.0)});
    for f in ["ContractCode", "Functions", "InstanceParameters"] {
        if let Some(v) = tx.fields.get(f) {
            source[f] = v.clone();
        }
    }
    put_uses(sb, k, source, 1);
}

/// `checkContractCode`, and what an installed source asks of the transaction.
fn check_source(tx: &TxFields, sb: &Sandbox) -> Step {
    let source = read(sb, &source_key(&source_hash(tx)?), SOURCE);
    no(!has(&tx.fields, "ContractCode") && source.is_none(), TxResult::Malformed)?;
    if let Some(code) = tx.fields["ContractCode"].as_str().and_then(|c| hex::decode(c).ok()) {
        let limit = |f| fee_setting(sb, f);
        no(limit("BytecodeSizeLimit") == 0 || limit("GasLimit") == 0, TxResult::Own("tefTEMP_DISABLED"))?;
        no(code.len() as u64 > limit("BytecodeSizeLimit"), TxResult::Own("tefEXCEEDS_LIMIT"))?;
        for f in tx.fields["Functions"].as_array().into_iter().flatten() {
            let name = hex::decode(f["Function"]["FunctionName"].as_str().unwrap_or_default()).unwrap_or_default();
            no(!std::str::from_utf8(&name).is_ok_and(|n| takes(&code, n)), TxResult::Own("temINVALID_BYTECODE"))?;
        }
    }
    let Some(source) = source else { return Ok(()) };
    no(has(&tx.fields, "Functions") && tx.fields["Functions"] != source["Functions"], TxResult::Malformed)?;
    if has(&tx.fields, "InstanceParameterValues") {
        let count = |v: &Value| v.as_array().map_or(0, Vec::len);
        no(count(&source["InstanceParameters"]) != count(&tx.fields["InstanceParameterValues"]), TxResult::Malformed)?;
    }
    Ok(())
}

pub(super) fn create_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    check_source(tx, sb)
}

pub(super) fn create(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let id = source_hash(tx)?;
    use_source(tx, sb, &id);
    let seq = sequence(tx);
    let k = index(b'c', &[&id.0, &tx.account, &seq.to_be_bytes()]);
    let account = create_pseudo_account(sb, &k, PseudoOwner::Own("ContractID"))?;
    let mut e = json!({"LedgerEntryType": CONTRACT, "ContractAccount": hex::encode(account), "Owner": hex::encode(tx.account),
        "Flags": flags(&tx.fields), "Sequence": seq, "ContractHash": hex::encode_upper(id.0)});
    for f in ["InstanceParameterValues", "URI"] {
        if let Some(v) = tx.fields.get(f) {
            e[f] = v.clone();
        }
    }
    let all = parameters(&tx.fields, "InstanceParameterValues");
    can_send(sb, &tx.account, &account, &all, 0)?;
    send(sb, &tx.account, &account, &all)?;
    e["OwnerNode"] = listed(sb, &account, &k);
    owner_count_add(sb, &account, 1);
    put_json(sb, k, &e);
    Ok(())
}

/// A contract by its account: its key and itself.
fn contract(sb: &Sandbox, account: &Id) -> Option<(Hash256, Value)> {
    let k = hash(&root(sb, account)?, "ContractID")?;
    Some((k, read(sb, &k, CONTRACT)?))
}

/// Whose contract the transaction means: the one it names, or the account's own.
fn meant(tx: &TxFields) -> Id {
    account(&tx.fields, "ContractAccount").unwrap_or(tx.account)
}

pub(super) fn modify_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let denied = TxResult::NoPermission;
    let (_, e) = contract(sb, &meant(tx)).ok_or(TxResult::NoTarget)?;
    no(has(&tx.fields, "ContractAccount") && account(&e, "Owner") != Some(tx.account), denied)?;
    let fixed = flags(&e);
    let new_code = has(&tx.fields, "ContractCode") || has(&tx.fields, "ContractHash");
    no(fixed & IMMUTABLE != 0 || (fixed & CODE_IMMUTABLE != 0 && new_code), denied)?;
    if new_code {
        let source = read(sb, &source_key(&source_hash(tx)?), SOURCE);
        no(!has(&tx.fields, "ContractCode") && source.is_none(), TxResult::Malformed)?;
        if fixed & ABI_IMMUTABLE != 0 {
            let old = hash(&e, "ContractHash").and_then(|h| read(sb, &source_key(&h), SOURCE)).ok_or(TxResult::TefInternal)?;
            let new = source.as_ref().map_or(&tx.fields["Functions"], |s| &s["Functions"]);
            let kept = |f: &Value| {
                new.as_array().into_iter().flatten().any(|n| {
                    let same = |x: &str| n["Function"].get(x).unwrap_or(&json!([])) == f["Function"].get(x).unwrap_or(&json!([]));
                    same("FunctionName") && same("Parameters")
                })
            };
            no(!old["Functions"].as_array().into_iter().flatten().all(kept), denied)?;
        }
        check_source(tx, sb)?;
        if let Some(source) = &source {
            no(has(source, "InstanceParameters") && !has(&tx.fields, "InstanceParameterValues"), TxResult::Malformed)?;
        }
    }
    match account(&tx.fields, "Owner") {
        Some(to) => no(root(sb, &to).is_none(), TxResult::NoTarget),
        None => Ok(()),
    }
}

pub(super) fn modify(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (k, mut e) = contract(sb, &meant(tx)).ok_or(TxResult::TefInternal)?;
    if has(&tx.fields, "ContractCode") || has(&tx.fields, "ContractHash") {
        let id = source_hash(tx)?;
        let old = source_key(&hash(&e, "ContractHash").ok_or(TxResult::TefInternal)?);
        use_source(tx, sb, &id);
        e["ContractHash"] = json!(hex::encode_upper(id.0));
        drop_use(sb, old)?;
    }
    if let Some(v) = tx.fields.get("InstanceParameterValues") {
        e["InstanceParameterValues"] = v.clone();
    }
    if let Some(to) = account(&tx.fields, "Owner") {
        e["Owner"] = json!(hex::encode(to));
    }
    put_json(sb, k, &e);
    Ok(())
}

fn drop_use(sb: &mut Sandbox, k: Hash256) -> Step {
    let source = read(sb, &k, SOURCE).ok_or(TxResult::TefInternal)?;
    let n = uses(&source).saturating_sub(1);
    put_uses(sb, k, source, n);
    Ok(())
}

pub(super) fn delete_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const REQUIRE_TAG: u32 = 0x0002_0000;
    let account_of = meant(tx);
    let r = root(sb, &account_of).ok_or(TxResult::NoAccount)?;
    no(!has(&r, "ContractID"), TxResult::NoPermission)?;
    let (_, e) = contract(sb, &account_of).ok_or(TxResult::NoTarget)?;
    no(account(&e, "Owner") != Some(tx.account) || flags(&e) & UNDELETABLE != 0, TxResult::NoPermission)?;
    let to = root(sb, &tx.account).ok_or(TxResult::NoDst)?;
    no(flags(&to) & REQUIRE_TAG != 0 && !has(&tx.fields, "DestinationTag"), TxResult::DstTagNeeded)?;
    step(crate::tx::account::nothing_owed(sb, &account_of, &r, 0, None))
}

pub(super) fn delete(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let account = meant(tx);
    let (_, e) = contract(sb, &account).ok_or(TxResult::TefInternal)?;
    drop_use(sb, source_key(&hash(&e, "ContractHash").ok_or(TxResult::TefInternal)?))?;
    // Its account is closed as anybody's is, what it holds going to the owner.
    let mut closing = tx.clone();
    closing.account = account;
    closing.fields["Destination"] = json!(hex::encode(tx.account));
    step(crate::tx::account::AccountDeleteTransactor.do_apply(&closing, sb))
}

// ---- a call ---------------------------------------------------------------------------------------------------------

/// The function the call names, among those of the contract's source.
fn function(tx: &TxFields, sb: &Sandbox, e: &Value) -> Said<(Value, Option<Value>)> {
    let source = hash(e, "ContractHash").and_then(|h| read(sb, &source_key(&h), SOURCE)).ok_or(TxResult::TefInternal)?;
    let all = source["Functions"].as_array().into_iter().flatten().map(|f| &f["Function"]);
    let f = all.filter(|f| f["FunctionName"] == tx.fields["FunctionName"]).last().cloned();
    Ok((source, f))
}

pub(super) fn call_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let limit = fee_setting(sb, "GasLimit");
    no(limit == 0, TxResult::Own("tefTEMP_DISABLED"))?;
    no(u64::from(u32_of(&tx.fields, "Gas").unwrap_or(0)) > limit, TxResult::Own("tefEXCEEDS_LIMIT"))?;
    let to = account(&tx.fields, "ContractAccount").ok_or(TxResult::Malformed)?;
    let (_, e) = contract(sb, &to).ok_or(TxResult::NoTarget)?;
    let f = function(tx, sb, &e)?.1.ok_or(TxResult::NoEntry)?;
    let given = parameters(&tx.fields, "Parameters");
    no(parameters(&f, "Parameters").iter().zip(&given).any(|(a, b)| flag(a) != flag(b)), BAD_PARAMETERS)?;
    can_send(sb, &tx.account, &to, &given, tx.fee)
}

pub(super) fn call(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let to = account(&tx.fields, "ContractAccount").ok_or(TxResult::Malformed)?;
    let (k, e) = contract(sb, &to).ok_or(TxResult::TefInternal)?;
    let (source, f) = function(tx, sb, &e)?;
    let f = f.ok_or(TxResult::TefInternal)?;
    let given = parameters(&tx.fields, "Parameters");
    send(sb, &tx.account, &to, &given)?;
    let wanted = parameters(&f, "Parameters");
    let of = |p: &Value, x: &str| p[x]["type"].clone();
    no(wanted.len() != given.len() || wanted.iter().zip(&given).any(|(w, g)| of(w, "ParameterType") != of(g, "ParameterValue")), BAD_PARAMETERS)?;
    let code = hex::decode(source["ContractCode"].as_str().unwrap_or_default()).map_err(|_| TxResult::TefInternal)?;
    let name = hex::decode(tx.fields["FunctionName"].as_str().unwrap_or_default()).map_err(|_| TxResult::TefInternal)?;
    let name = String::from_utf8(name).map_err(|_| TxResult::TecInternal)?;
    let values = |all: Vec<Value>| all.into_iter().map(|p| p["ParameterValue"].clone()).collect();
    let made_with = values(parameters(&e, "InstanceParameterValues"));
    let now = {
        let contract = Contract::new(tx, sb, to, made_with, values(given));
        let host = Host::new(tx, sb, k, Some(contract));
        let said = run(&host, &code, u32_of(&tx.fields, "Gas").unwrap_or(0), &name)?;
        no(said < 0, REJECTED)?;
        host.into_contract().ok_or(TxResult::TecInternal)?.now.into_inner()
    };
    for (owner, (changed, data)) in &now.data {
        if *changed {
            store(sb, owner, &to, data)?;
        }
    }
    if now.sent.is_empty() || crate::tx::batch::apply_sent(tx, &now.sent, sb) {
        return Ok(());
    }
    crate::tx::batch::discard_inners();
    Err(REJECTED)
}

/// `setContractData`: what a contract keeps for an account, which pays the reserve of it.
fn store(sb: &mut Sandbox, owner: &Id, contract: &Id, data: &Kept) -> Step {
    const PER_ITEM: usize = 512;
    let items = |bytes: usize| bytes.div_ceil(PER_ITEM) as i64;
    let k = data_key(owner, contract);
    let old = read(sb, &k, DATA);
    let had = old.as_ref().map(|e| prefixed(&hex::decode(e["ContractJson"].as_str().unwrap_or_default()).unwrap_or_default()).len());
    let (had, need) = (had.map_or(0, items), items(data.blob().len()));
    if data.is_empty() {
        if let Some(e) = old {
            crate::ledger::directory::owner_dir_remove(sb, owner, &k, page(&e, "OwnerNode"), false);
            sb.delete(k);
            owner_count_add(sb, owner, -had);
        }
        return Ok(());
    }
    if need > had {
        no(balance(sb, owner) < reserve(sb, owner, (need - had) as u64), TxResult::InsufficientReserve)?;
    }
    if need != had {
        owner_count_add(sb, owner, need - had);
    }
    let e = match old {
        Some(mut e) => {
            e["ContractJson"] = data.json();
            e
        }
        None => {
            let node = listed(sb, owner, &k);
            json!({"LedgerEntryType": DATA, "Flags": 0, "ContractJson": data.json(), "Owner": hex::encode(owner),
                "ContractAccount": hex::encode(contract), "OwnerNode": node})
        }
    };
    put_json(sb, k, &e);
    Ok(())
}
