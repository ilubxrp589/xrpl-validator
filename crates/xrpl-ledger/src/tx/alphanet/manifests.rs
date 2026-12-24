//! A validator's manifest in the ledger (amendment `OnChainManifests`): `SetManifest.cpp`. The manifest's two signatures stand for the
//! transaction's, which has none, and it uses no sequence. An account's current manifest is there twice, under its master key and under its
//! signing key, each naming the other; what the manifest itself gets wrong is the mempool's to refuse.

use super::*;

const KIND: &str = "Manifest";
const REVOKED: u32 = u32::MAX;

/// `keylet::manifest`: a UOV key goes by its reference.
fn key(public: &Value) -> Option<Hash256> {
    let public = hex::decode(public.as_str()?).ok()?;
    Some(index(b'&', &[&code::manifest_key(&public)]))
}

pub(super) fn set_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const TAKEN: TxResult = TxResult::Own("tefMANIFEST_KEY_IN_USE");
    let m = &tx.fields["Manifest"];
    let me = root(sb, &tx.account).ok_or(TxResult::NoAccount)?;
    let n = u32_of(m, "Sequence").ok_or(TxResult::Malformed)?;
    if let Some(old) = hash(&me, "ManifestID").and_then(|k| json_at(sb, &k)) {
        let was = u32_of(&old, "Sequence").unwrap_or(0);
        no(was == REVOKED, TxResult::Own("tefREVOKED_MANIFEST"))?;
        no(n <= was, TxResult::Own("tefPAST_MANIFEST_SEQ"))?;
    }
    let at = |k: &Value| key(k).and_then(|k| read(sb, &k, KIND));
    no(at(&m["PublicKey"]).is_some_and(|e| account(&e, "Account") != Some(tx.account)), TAKEN)?;
    no(has(m, "SigningPubKey") && at(&m["SigningPubKey"]).is_some(), TAKEN)
}

pub(super) fn set(tx: &TxFields, sb: &mut Sandbox) -> Step {
    const COPIED: [&str; 7] = ["Sequence", "PublicKey", "MasterSignature", "Version", "SigningPubKey", "Signature", "Domain"];
    let m = &tx.fields["Manifest"];
    let mut me = root(sb, &tx.account).ok_or(TxResult::TefInternal)?;
    if let Some(first) = hash(&me, "ManifestID") {
        let old = read(sb, &first, KIND).ok_or(TxResult::TefBadLedger)?;
        if let Some(second) = hash(&old, "ManifestID") {
            sb.delete(second);
        }
        sb.delete(first);
    }
    let master = key(&m["PublicKey"]).ok_or(TxResult::TefInternal)?;
    let signing = Some(m).filter(|m| has(m, "SigningPubKey") && u32_of(m, "Sequence") != Some(REVOKED)).and_then(|m| key(&m["SigningPubKey"]));
    no(sb.exists(&master) || signing.is_some_and(|k| sb.exists(&k)), TxResult::TefBadLedger)?;
    let mut write = |at: Hash256, other: Option<Hash256>| {
        let mut e = json!({"LedgerEntryType": KIND, "Flags": 0, "Account": hex::encode(tx.account)});
        for f in COPIED {
            if has(m, f) {
                e[f] = m[f].clone();
            }
        }
        if let Some(other) = other {
            e["ManifestID"] = json!(hex::encode_upper(other.0));
        }
        put_json(sb, at, &e);
    };
    write(master, signing);
    if let Some(signing) = signing {
        write(signing, Some(master));
    }
    me["ManifestID"] = json!(hex::encode_upper(master.0));
    put_json(sb, keylet::account_root_key(&tx.account), &me);
    Ok(())
}
