//! Feature `pq`: what the ledger crate asks the node when it runs an escrow's code or a contract
//! (`xrpl_ledger::tx::alphanet::code`): every kind of signature, and which fields a transaction may have.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::Value;
use xrpl_ledger::tx::alphanet::code::{set_node, Node};

use crate::mempool::verify_with_key;

type Template = Vec<(String, bool)>;

/// `TxFormats`, as AlphaNet's own `server_definitions` say.
static TEMPLATES: LazyLock<HashMap<String, Template>> = LazyLock::new(|| {
    let all: Value = serde_json::from_str(crate::numbering::ALPHANET_C755B98_JSON).unwrap_or_default();
    let formats = all.pointer("/result/TRANSACTION_FORMATS").or(all.get("TRANSACTION_FORMATS")).cloned().unwrap_or_default();
    let list = |v: &Value| -> Template {
        v.as_array().into_iter().flatten().filter_map(|f| Some((f["name"].as_str()?.to_string(), f["optionality"] == 0))).collect()
    };
    let common = list(&formats["common"]);
    let types = formats.as_object().into_iter().flatten().filter(|(name, _)| *name != "common");
    types.map(|(name, own)| (name.clone(), common.iter().cloned().chain(list(own)).collect())).collect()
});

/// Install all of it (once is enough; again does nothing).
pub fn install() {
    xrpl_ledger::tx::alphanet::confidential::set_lattice(&crate::alphanet_lattice::Wire);
    xrpl_ledger::tx::alphanet::moves::set_receipts(&crate::alphanet_receipts::Risc0);
    xrpl_ledger::tx::alphanet::ballots::set_curve(&crate::alphanet_curve::Secp256k1);
    set_node(Node {
        signed: verify_with_key,
        template: |kind| TEMPLATES.get(kind).map(Vec::as_slice),
        manifest_key: |key| crate::pq::validator_reference(key).filter(|_| crate::pq::is_uov_key_form(key)).map_or_else(|| key.to_vec(), |r| r.to_vec()),
        key_needs,
    });
}

/// `publicKeyType`, of the kinds that an amendment switches on. A UOV key goes by its reference.
fn key_needs(key: &[u8]) -> Option<&'static str> {
    use crate::pq;
    const P256: (usize, u8) = (65, 0xF6);
    Some(match key {
        k if pq::is_validator_reference(k) => "QuantumUOV",
        k if pq::is_slhdsa_key(k) => "QuantumSphincs",
        k if pq::is_dilithium_key(k) => "Quantum",
        k if (k.len(), k.first().copied().unwrap_or(0)) == P256 => "Passkey",
        k if pq::is_falcon_key(k) => "QuantumFalcon",
        k if pq::is_shrincs_key(k) => "QuantumShrincs",
        k if pq::is_mldsa65_key(k) => "QuantumMLDSA65",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A validator with a post-quantum key can be put on the list of those that are away, while its amendment is on.
    #[test]
    fn a_validators_key_needs_its_amendment() {
        let key = |first: u8, len: usize| [vec![first], vec![7; len - 1]].concat();
        assert_eq!(key_needs(&key(0x11, 1312)), Some("Quantum"));
        assert_eq!(key_needs(&key(0xF6, 65)), Some("Passkey"));
        assert_eq!(key_needs(&key(0x11, 1952)), Some("QuantumMLDSA65"));
        for none in [key(0xED, 33), key(0x02, 33), key(0x11, 65), key(0x11, 20), vec![]] {
            assert_eq!(key_needs(&none), None);
        }
    }
}
