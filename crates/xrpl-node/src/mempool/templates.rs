//! Feature `pq`, AlphaNet's profile: which fields a transaction of a type may and must have, and which a ledger entry of a
//! type may have, as the network's own `server_definitions` say (`2E6A6538…`, AlphaNet's `c755b98`; until 2026-12-21
//! `42FEACC3…`, whose formats are the same for every type it has).
//!
//! The confidential and ballot types, `c755b98`'s two key moves, and since 2026-12-23 the types of
//! [`super::alphanet_types`]. Not checked: the templates of the objects inside an array.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use serde_json::Value;

use super::stobject::{get, Field};

type F = (u8, u8);

/// The fields it requires and the ones it allows (with the common fields), by code; names for the messages.
struct Template {
    required: Vec<(F, String)>,
    allowed: HashSet<F>,
}

struct Formats {
    flags: HashMap<String, u32>,
    transactions: HashMap<u16, Template>,
    entries: HashMap<u16, HashSet<F>>,
}

/// Not a pseudo-transaction (100 and above that no account sends), and not what `pq_tx.rs` reads from its bytes.
fn covered(tt: u16) -> bool {
    use super::{alphanet_types, confidential, key_moves};
    tt < 100
        || confidential::is_confidential(tt)
        || confidential::is_ballot(tt)
        || matches!(tt, key_moves::TT_QUANTUM_RECOVER | key_moves::TT_PAYCHAN_ROTATE)
        || alphanet_types::feature_of(tt).is_some()
}

static FORMATS: LazyLock<Formats> = LazyLock::new(|| {
    let mut out = Formats { flags: HashMap::new(), transactions: HashMap::new(), entries: HashMap::new() };
    let Ok(v) = serde_json::from_str::<Value>(crate::numbering::ALPHANET_C755B98_JSON) else { return out };
    let r = v.get("result").unwrap_or(&v);
    let defs = crate::numbering::alphanet();
    let code = |name: &str| defs.field(name).and_then(|d| Some((u8::try_from(d.type_code).ok()?, u8::try_from(d.field_code).ok()?)));
    let list = |section: &str, name: &str| -> Vec<(String, u64)> {
        r.pointer(&format!("/{section}/{name}"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|e| Some((e.get("name")?.as_str()?.to_string(), e.get("optionality")?.as_u64()?)))
                    .collect()
            })
            .unwrap_or_default()
    };
    let numbers = |section: &str| -> Vec<(String, u16)> {
        let map = r.get(section).and_then(Value::as_object);
        map.into_iter().flatten().filter_map(|(n, x)| Some((n.clone(), u16::try_from(x.as_u64()?).ok()?))).collect()
    };
    for (name, flags) in r.get("TRANSACTION_FLAGS").and_then(Value::as_object).into_iter().flatten() {
        let all = flags.as_object().into_iter().flatten().filter_map(|(_, f)| u32::try_from(f.as_u64()?).ok());
        out.flags.insert(name.clone(), all.fold(0, |a, b| a | b));
    }
    let common = list("TRANSACTION_FORMATS", "common");
    for (name, tt) in numbers("TRANSACTION_TYPES").into_iter().filter(|(_, tt)| covered(*tt)) {
        let mut t = Template { required: Vec::new(), allowed: HashSet::new() };
        for (field, optionality) in common.iter().chain(list("TRANSACTION_FORMATS", &name).iter()) {
            let Some(c) = code(field) else { continue };
            t.allowed.insert(c);
            // `optionality`: 0 soeREQUIRED, 1 soeOPTIONAL, 2 soeDEFAULT.
            if *optionality == 0 {
                t.required.push((c, field.clone()));
            }
        }
        out.transactions.insert(tt, t);
    }
    let common = list("LEDGER_ENTRY_FORMATS", "common");
    for (name, ty) in numbers("LEDGER_ENTRY_TYPES") {
        let own = list("LEDGER_ENTRY_FORMATS", &name);
        out.entries.insert(ty, common.iter().chain(own.iter()).filter_map(|(f, _)| code(f)).collect());
    }
    out
});

/// `STObject::applyTemplate` (`STObject.cpp:160-205`, from `STTx.cpp:77`, `:94`): the fields the type requires, and none
/// outside its format. xrpld throws while it builds the transaction, so `submit` answers `invalidTransaction`.
pub(crate) fn check(top: &[Field<'_>], tt: u16) -> Result<(), String> {
    let Some(t) = FORMATS.transactions.get(&tt) else { return Ok(()) };
    // Read with another network's numbers: these are not its templates.
    if crate::numbering::active().hash() != crate::numbering::alphanet().hash() {
        return Ok(());
    }
    // XRPLF's newer firewall branches give two of the Firewall's types fields that AlphaNet's build does not know.
    if super::authority::firewall::next() && super::alphanet_types::is_a_firewalls(tt) {
        return Ok(());
    }
    if let Some((_, name)) = t.required.iter().find(|((ty, f), _)| get(top, *ty, *f).is_none()) {
        return Err(format!("invalidTransaction: Field '{name}' is required but missing."));
    }
    if let Some(x) = top.iter().find(|x| !t.allowed.contains(&(x.t, x.f))) {
        let name = crate::numbering::alphanet()
            .field_by_id(u16::from(x.t), u16::from(x.f))
            .map_or_else(|| format!("({}, {})", x.t, x.f), |d| d.name.clone());
        return Err(format!("invalidTransaction: Field '{name}' found in disallowed location."));
    }
    Ok(())
}

/// The flags a transaction of this type may have, those every type may have among them.
pub(crate) fn flags_of(kind: &str) -> u32 {
    let of = |k: &str| FORMATS.flags.get(k).copied().unwrap_or(0);
    of("universal") | of(kind)
}

/// Whether a ledger entry of type `ty` may have the field: xrpld throws when it reads one that its template does not have
/// (`STObject::getFieldByValue`), and reads one that is only absent as its type's zero.
pub(crate) fn entry_may_have(ty: u16, field: F) -> bool {
    FORMATS.entries.get(&ty).is_some_and(|f| f.contains(&field))
}
