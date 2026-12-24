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

/// Install both (once is enough; again does nothing).
pub fn install() {
    set_node(Node { signed: verify_with_key, template: |kind| TEMPLATES.get(kind).map(Vec::as_slice) });
}
