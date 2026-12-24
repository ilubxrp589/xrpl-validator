//! Miscellaneous transaction types — SetRegularKey, SignerListSet, DepositPreauth, Clawback.
//!
//! Simple pass-through transactors for less common transaction types.
//!
//! # DEAD CODE WARNING
//!
//! This module is **not called** by the live validator. Production transaction
//! application is delegated to rippled's C++ engine via FFI — see
//! `crates/xrpl-ffi/src/lib.rs` and `crates/xrpl-node/src/ffi_engine.rs`.
//!
//! This code is retained as a reference implementation / learning artifact.
//! Tests in this module prove the code works in isolation; they do NOT prove
//! the validator is correct.
//!
//! If you are adding a new amendment or tx type: add it to the FFI path,
//! not here. See `ffi/ARCHITECTURE.md` for the architectural decision record.

use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};

/// Helper: decode a 20-byte account ID from a JSON value.
///
/// Accepts 40-char hex (as the probe emits for hex-normalised ACCOUNT_FIELDS)
/// and base58 r-addresses. Clawback's holder is the nested `Amount.issuer`,
/// which the probe never hex-normalises -- decoding it hex-only returned None
/// and wrongly rejected the tx as Malformed.
fn decode_account_id(val: &serde_json::Value) -> Option<[u8; 20]> {
    crate::tx::offer::decode20(val.as_str()?)
}

// ---------------------------------------------------------------------------
// SetRegularKey
// ---------------------------------------------------------------------------

/// SetRegularKey transactor — set or clear the RegularKey on an account.
pub struct SetRegularKeyTransactor;

impl Transactor for SetRegularKeyTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "SetRegularKey" {
            return TxResult::Malformed;
        }
        // No fee floor: a master-signed SetRegularKey on an account whose
        // lsfPasswordSpent is clear has a base fee of ZERO
        // (SetRegularKey::calculateBaseFee, SetRegularKey.cpp:29-49), so
        // Fee: "0" is valid for it. Any other fee-0 SetRegularKey is
        // telINSUF_FEE_P at the gate and never reaches a validated ledger.
        // RegularKey is optional — if absent, clears the key.
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        let data = match sandbox.read(&acct_key) {
            Some(d) => d,
            None => return TxResult::NoAccount,
        };
        let mut acct: serde_json::Value = match serde_json::from_slice(&data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };

        const LSF_PASSWORD_SPENT: u64 = 0x0001_0000;
        const LSF_DISABLE_MASTER: u64 = 0x0010_0000;
        let flags = acct["Flags"].as_u64().unwrap_or(0);

        // `if (!minimumFee(app, ctx_.baseFee, fees, flags)) setFlag(
        // lsfPasswordSpent)` (SetRegularKey.cpp:71): the flag follows the
        // CALCULATED base fee, not the fee paid — zero iff the tx is signed
        // with the sender's master key and the flag is still clear.
        // #106696325 5B7E148E (finding 60) paid 12 drops and mainnet set it
        // all the same; we never set it (Flags 0 vs 65536, PRE-OK).
        if flags & LSF_PASSWORD_SPENT == 0 && Self::master_signed(tx) {
            acct["Flags"] = serde_json::Value::Number((flags | LSF_PASSWORD_SPENT).into());
        }

        if let Some(regular_key) = tx.fields.get("RegularKey") {
            // Set the regular key
            acct["RegularKey"] = regular_key.clone();
        } else {
            // Clearing the key with the master disabled needs a signer list
            // to fall back on (SetRegularKey.cpp:81-83).
            if flags & LSF_DISABLE_MASTER != 0
                && !sandbox.exists(&keylet::signers_key(&tx.account))
            {
                return TxResult::NoAlternativeKey;
            }
            // Clear the regular key
            if let Some(obj) = acct.as_object_mut() {
                obj.remove("RegularKey");
            }
        }

        sandbox.write(acct_key, serde_json::to_vec(&acct).unwrap());
        TxResult::Success
    }
}

impl SetRegularKeyTransactor {
    /// Whether the transaction is signed with the sender's MASTER key:
    /// `calcAccountID(PublicKey(SigningPubKey)) == Account`
    /// (SetRegularKey.cpp:34-36). A multi-signed tx carries an empty
    /// SigningPubKey and a regular-key-signed one derives another account;
    /// neither is the free, password-spending form.
    fn master_signed(tx: &TxFields) -> bool {
        let Some(spk) = tx.fields.get("SigningPubKey").and_then(|v| v.as_str()) else {
            return false;
        };
        let Ok(bytes) = hex::decode(spk) else {
            return false;
        };
        // publicKeyType(): 33 bytes, secp256k1 (0x02/0x03) or ed25519 (0xED).
        if bytes.len() != 33 || !matches!(bytes[0], 0x02 | 0x03 | 0xED) {
            return false;
        }
        xrpl_core::crypto::signing::public_key_to_account_id(&bytes) == tx.account
    }
}

// ---------------------------------------------------------------------------
// SignerListSet
// ---------------------------------------------------------------------------

/// SignerListSet transactor — set or remove a multi-signing signer list.
pub struct SignerListSetTransactor;

impl Transactor for SignerListSetTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "SignerListSet" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        // SignerQuorum is required
        let quorum = match tx.fields.get("SignerQuorum").and_then(|v| v.as_u64()) {
            Some(q) => q,
            None => return TxResult::Malformed,
        };
        // Bug 12: If quorum > 0, SignerEntries must be present and non-empty
        if quorum > 0 {
            let entries = tx.fields.get("SignerEntries");
            let is_empty = match entries {
                None => true,
                Some(v) => match v.as_array() {
                    None => true,
                    Some(arr) => arr.is_empty(),
                },
            };
            if is_empty {
                return TxResult::Malformed;
            }
        }
        // Finding 324 (testnet 20864035 fuzz quorum:+1): with entries present
        // the quorum must be reachable — `quorum <= 0 || sum(weights) <
        // quorum` is temBAD_QUORUM (SetSignerList.cpp:325-329).
        if let Some(arr) = tx.fields.get("SignerEntries").and_then(|v| v.as_array()) {
            if !arr.is_empty() {
                let total: u64 = arr
                    .iter()
                    .filter_map(|e| e.get("SignerEntry").and_then(|se| se.get("SignerWeight")).and_then(|w| w.as_u64()))
                    .sum();
                if quorum == 0 || total < quorum {
                    return TxResult::BadQuorum;
                }
            }
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let quorum = match tx.fields.get("SignerQuorum").and_then(|v| v.as_u64()) {
            Some(q) => q,
            None => return TxResult::Malformed,
        };

        let acct_key = keylet::account_root_key(&tx.account);
        // The REAL keylet (rippled keylet::signers): 0x0053 || account || u32 0.
        // The previous fabricated key (no trailing SignerListID) pointed at a
        // key mainnet never touches — #106069820 C9DBE048 deletes a list and
        // we probed sandbox.exists at the wrong key, did nothing, fee-only
        // 1v3 (mainnet deletes the SignerList AND its owner-dir entry).
        let signer_list_key = keylet::signers_key(&tx.account);
        // rippled's `preFeeBalance_` (Transactor.cpp:896): the balance before
        // this transaction's fee. apply_common has already taken the fee.
        let pre_fee_xrp: u128 = crate::tx::offer::json_at(sandbox, &acct_key)
            .and_then(|a| a["Balance"].as_str().and_then(|b| b.parse::<u128>().ok()))
            .unwrap_or(0)
            + tx.account_fee() as u128;

        if quorum == 0 {
            // Quorum of 0 means delete the signer list. Finding 365 (campaign
            // 15 M-16, testnet 6E73BEFE2EAE, multi-signed): destroySignerList
            // refuses while the master key is disabled and there is no
            // regular key — the list is the account's last key — with
            // tecNO_ALTERNATIVE_KEY, list or no list (SignerListSet.cpp:357-
            // 368). We deleted it and locked the account out for good.
            if let Some(a) = crate::tx::offer::json_at(sandbox, &acct_key) {
                const LSF_DISABLE_MASTER: u64 = 0x0010_0000;
                if a["Flags"].as_u64().unwrap_or(0) & LSF_DISABLE_MASTER != 0 && a.get("RegularKey").is_none() {
                    return TxResult::NoAlternativeKey;
                }
            }
            if let Some(data) = sandbox.read(&signer_list_key) {
                let old = serde_json::from_slice::<serde_json::Value>(&data).ok();
                let node_hint = old.as_ref().and_then(|l| {
                    l.get("OwnerNode")
                        .and_then(|v| v.as_str())
                        .and_then(|h| u64::from_str_radix(h, 16).ok())
                });
                // removeSignersFromLedger, as in a replacement below: one unit with lsfOneOwnerCount, else a legacy
                // list's 2 + entries. #107989363 0A9A6F552C51 deleted a 2-entry list from before MultiSignReserve:
                // mainnet's OwnerCount went 14 → 10, ours 14 → 13.
                let dec: i64 = match old.as_ref() {
                    Some(l) if l["Flags"].as_u64().unwrap_or(0) & 0x0001_0000 != 0 => 1,
                    Some(l) => 2 + l["SignerEntries"].as_array().map_or(0, |a| a.len()) as i64,
                    None => 1,
                };
                sandbox.delete(signer_list_key);
                crate::ledger::directory::owner_dir_remove(
                    sandbox, &tx.account, &signer_list_key, node_hint, false,
                );
                crate::tx::offer::owner_count_add(sandbox, &tx.account, -dec);
            }
        } else {
            let mut signers = tx.fields.get("SignerEntries")
                .cloned()
                .unwrap_or(serde_json::Value::Array(vec![]));
            // F83 — rippled sorts the deserialized entries before writing the
            // list (SetSignerList.cpp:66 `std::sort`, SignerEntries::operator<
            // = account order). #106703005 F62BBA1C filed its entries in tx
            // order; mainnet's list is ascending by AccountID.
            if let Some(arr) = signers.as_array_mut() {
                arr.sort_by_key(|e| {
                    e.get("SignerEntry")
                        .and_then(|se| se.get("Account"))
                        .and_then(|a| a.as_str())
                        .and_then(crate::tx::offer::decode20)
                        .unwrap_or([0u8; 20])
                });
            }

            // Finding 136 — rippled `replaceSignerList` (SignerListSet.cpp:
            // 299-355) is remove-then-create, for a fresh list and a
            // replacement alike: `removeSignersFromLedger` = dirRemove at the
            // old list's OwnerNode hint + OwnerCount −1 (lsfOneOwnerCount; a
            // legacy list without the flag gives back 2 + n) + erase; then the
            // reserve check on `preFeeBalance_` for one more object; then a
            // fresh SLE, dirInsert — the key lands at the END of the owner
            // directory, possibly on another page, filed as sfOwnerNode — and
            // OwnerCount +1. #106739411 780DFE9BF728 (rDPdmrS5, 3-signer
            // replace): mainnet rewrites the owner-directory page with the
            // SignerList key moved to the end; we modified the list in place
            // and never touched the directory ("missing" DirectoryNode).
            if let Some(data) = sandbox.read(&signer_list_key) {
                let old = serde_json::from_slice::<serde_json::Value>(&data).ok();
                let hint = old.as_ref().and_then(|l| {
                    l.get("OwnerNode")
                        .and_then(|v| v.as_str())
                        .and_then(|h| u64::from_str_radix(h, 16).ok())
                });
                let dec: i64 = match old.as_ref() {
                    Some(l) if l["Flags"].as_u64().unwrap_or(0) & 0x0001_0000 != 0 => 1,
                    Some(l) => 2 + l["SignerEntries"].as_array().map_or(0, |a| a.len()) as i64,
                    None => 1,
                };
                crate::ledger::directory::owner_dir_remove(
                    sandbox, &tx.account, &signer_list_key, hint, false,
                );
                crate::tx::offer::owner_count_add(sandbox, &tx.account, -dec);
                sandbox.delete(signer_list_key);
            }

            // `checkReserve(preFeeBalance_, ownerCountDelta = 1)` after the
            // removal ("may reduce the reserve, so this is done before checking
            // the reserve"); a tec here rolls the removal back with the rest.
            if let Some(a) = crate::tx::offer::json_at(sandbox, &acct_key) {
                let oc = a["OwnerCount"].as_u64().unwrap_or(0) as u128;
                if pre_fee_xrp < crate::ledger::fees::account_reserve(sandbox, (oc + 1) as u64) as u128 {
                    return TxResult::InsufficientReserve;
                }
            }

            let page = crate::ledger::directory::owner_dir_insert(
                sandbox, &tx.account, &signer_list_key,
            );

            // Mainnet shape: SignerListID 0 and lsfOneOwnerCount (65536,
            // featureMultiSignReserve — every list charges ONE owner unit).
            // F73 — fixIncludeKeyletFields files the keylet's account on the
            // object: `ledgerEntry->setAccountID(sfOwner, account_)`
            // (SetSignerList.cpp:428-431), for a fresh list and a replacement
            // alike. #106699661 55F46ED0: mainnet's one-entry SignerList is 118
            // bytes, ours was 96 — exactly the 22-byte Owner field.
            let signer_list_obj = serde_json::json!({
                "LedgerEntryType": "SignerList",
                "Flags": 65536,
                "Owner": hex::encode(tx.account),
                "SignerQuorum": quorum,
                "SignerEntries": signers,
                "SignerListID": 0,
                "OwnerNode": format!("{page:x}"),
            });

            sandbox.write(signer_list_key, serde_json::to_vec(&signer_list_obj).unwrap());
            crate::tx::offer::owner_count_add(sandbox, &tx.account, 1);
        }

        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// DepositPreauth
// ---------------------------------------------------------------------------

/// DepositPreauth transactor — authorize or deauthorize a sender for preauthorized deposits.

/// `credentials::checkArray` + `credentials::makeSorted` (CredentialHelpers.cpp):
/// 1..=max entries, a non-zero Issuer, a CredentialType of 1..=64 bytes, no
/// duplicate (issuer, type) — then the pairs sorted as rippled's std::set
/// orders them (issuer bytes, then type bytes). Finding 319.
pub(crate) fn credentials_checked_sorted(
    arr: &serde_json::Value,
    max: usize,
) -> Result<Vec<([u8; 20], Vec<u8>)>, TxResult> {
    let Some(items) = arr.as_array() else { return Err(TxResult::Malformed) };
    if items.is_empty() {
        return Err(TxResult::ArrayEmpty);
    }
    if items.len() > max {
        return Err(TxResult::TemArrayTooLarge);
    }
    let mut out: Vec<([u8; 20], Vec<u8>)> = Vec::with_capacity(items.len());
    for c in items {
        let inner = c.get("Credential").unwrap_or(c);
        let Some(issuer) = inner.get("Issuer").and_then(|v| v.as_str()).and_then(crate::tx::offer::decode20) else {
            return Err(TxResult::Malformed);
        };
        if issuer == [0u8; 20] {
            return Err(TxResult::Malformed); // temINVALID_ACCOUNT_ID
        }
        let Some(ct) = inner.get("CredentialType").and_then(|v| v.as_str()).and_then(|h| hex::decode(h).ok()) else {
            return Err(TxResult::Malformed);
        };
        if ct.is_empty() || ct.len() > 64 {
            return Err(TxResult::Malformed);
        }
        if out.iter().any(|(i, t)| *i == issuer && *t == ct) {
            return Err(TxResult::Malformed);
        }
        out.push((issuer, ct));
    }
    out.sort();
    Ok(out)
}

/// The `AuthorizeCredentials` array as rippled files it: sorted, each entry a
/// `Credential` object with Issuer and CredentialType.
fn credentials_array_json(sorted: &[([u8; 20], Vec<u8>)]) -> serde_json::Value {
    serde_json::Value::Array(
        sorted
            .iter()
            .map(|(i, t)| serde_json::json!({"Credential": {"Issuer": hex::encode(i), "CredentialType": hex::encode_upper(t)}}))
            .collect(),
    )
}

pub struct DepositPreauthTransactor;

impl Transactor for DepositPreauthTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "DepositPreauth" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        // Finding 319 (testnet 20864003 D962386A932B, 20864007 7D29BE82C2FE —
        // the campaign's credential-keyed preauths, XLS-70): exactly one of
        // Authorize, Unauthorize, AuthorizeCredentials, UnauthorizeCredentials
        // (DepositPreauth.cpp:50-67); a credentials array passes checkArray.
        let has_auth = tx.fields.get("Authorize").is_some();
        let has_unauth = tx.fields.get("Unauthorize").is_some();
        let cred_auth = tx.fields.get("AuthorizeCredentials");
        let cred_unauth = tx.fields.get("UnauthorizeCredentials");
        let n = has_auth as u8 + has_unauth as u8 + cred_auth.is_some() as u8 + cred_unauth.is_some() as u8;
        if n != 1 {
            return TxResult::Malformed;
        }
        if let Some(arr) = cred_auth.or(cred_unauth) {
            if let Err(e) = credentials_checked_sorted(arr, 8) {
                return e;
            }
        }
        // Bug 14: Cannot authorize yourself
        if let Some(auth_val) = tx.fields.get("Authorize") {
            if let Some(hex_str) = auth_val.as_str() {
                if hex_str == hex::encode(tx.account) {
                    return TxResult::Malformed;
                }
            }
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        // DepositPreauth::preclaim — the authorized account must exist
        // (tecNO_TARGET), the entry must not already exist (tecDUPLICATE);
        // an Unauthorize needs the entry (tecNO_ENTRY).
        if let Some(auth_val) = tx.fields.get("Authorize") {
            let Some(authorized) = decode_account_id(auth_val) else {
                return TxResult::Malformed;
            };
            if !sandbox.exists(&keylet::account_root_key(&authorized)) {
                return TxResult::NoTarget;
            }
            // fixCleanup3_3_0 (DepositPreauth.cpp:110-114): a pseudo-account
            // cannot be preauthorized — before the duplicate test.
            if crate::ledger::amendments::fix_cleanup_3_3_0(sandbox) && is_pseudo_account(sandbox, &authorized) {
                return TxResult::TecPseudoAccount;
            }
            if sandbox.exists(&keylet::deposit_preauth_key(&tx.account, &authorized)) {
                return TxResult::Duplicate;
            }
        } else if let Some(unauth_val) = tx.fields.get("Unauthorize") {
            let Some(unauthorized) = decode_account_id(unauth_val) else {
                return TxResult::Malformed;
            };
            if !sandbox.exists(&keylet::deposit_preauth_key(&tx.account, &unauthorized)) {
                return TxResult::NoEntry;
            }
        } else if let Some(arr) = tx.fields.get("AuthorizeCredentials") {
            // Finding 319: every issuer must exist (tecNO_ISSUER); the entry
            // must not (tecDUPLICATE) — DepositPreauth.cpp:130-147.
            let sorted = match credentials_checked_sorted(arr, 8) {
                Ok(v) => v,
                Err(e) => return e,
            };
            for (issuer, _) in &sorted {
                if !sandbox.exists(&keylet::account_root_key(issuer)) {
                    return TxResult::NoIssuer;
                }
            }
            if sandbox.exists(&keylet::deposit_preauth_credentials_key(&tx.account, &sorted)) {
                return TxResult::Duplicate;
            }
        } else if let Some(arr) = tx.fields.get("UnauthorizeCredentials") {
            let sorted = match credentials_checked_sorted(arr, 8) {
                Ok(v) => v,
                Err(e) => return e,
            };
            if !sandbox.exists(&keylet::deposit_preauth_credentials_key(&tx.account, &sorted)) {
                return TxResult::NoEntry;
            }
        }
        TxResult::Success
    }
    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        if let Some(auth_val) = tx.fields.get("Authorize") {
            // Finding 132 (#106737708 2EDFEDC7, #106737754 EDF9D55A): rippled's
            // DepositPreauth::doApply inserts the entry into the owner
            // directory and records the page (`sfOwnerNode`); the entry, like
            // every ledger entry, carries `Flags` (zero). We wrote the object
            // bare — no Flags, no OwnerNode, no directory entry — so mainnet's
            // directory page read untouched and the object serialized two
            // fields short.
            let authorized = match decode_account_id(auth_val) {
                Some(id) => id,
                None => return TxResult::Malformed,
            };
            let dp_key = keylet::deposit_preauth_key(&tx.account, &authorized);
            if sandbox.exists(&dp_key) {
                return TxResult::Duplicate;
            }
            // Finding 264 (#106919118 488994D99083): a preauth entry counts
            // against the creator's owner reserve — DepositPreauth.cpp:168-173
            // `checkReserve(sleOwner, preFeeBalance_, {ownerCountDelta = 1})`,
            // judged on the balance BEFORE the fee so the fee may dip into
            // the reserve. rKcKQAeu1 authorises rDFdzbujD with 2 XRP less than
            // its reserve at OwnerCount + 1; mainnet tecINSUFFICIENT_RESERVE,
            // we created the entry.
            {
                let (bal, oc) = match crate::tx::offer::json_at(sandbox, &keylet::account_root_key(&tx.account)) {
                    Some(a) => (
                        a["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
                        a["OwnerCount"].as_u64().unwrap_or(0),
                    ),
                    None => return TxResult::NoAccount,
                };
                if bal.saturating_add(tx.account_fee()) < crate::ledger::fees::account_reserve(sandbox, oc + 1) {
                    return TxResult::InsufficientReserve;
                }
            }
            let mut dp_obj = serde_json::json!({
                "LedgerEntryType": "DepositPreauth",
                "Flags": 0,
                "Account": hex::encode(tx.account),
                "Authorize": hex::encode(authorized),
            });
            let owner_node =
                crate::ledger::directory::owner_dir_insert(sandbox, &tx.account, &dp_key);
            dp_obj["OwnerNode"] = serde_json::Value::String(format!("{owner_node:x}"));
            sandbox.write(dp_key, serde_json::to_vec(&dp_obj).unwrap());
            crate::tx::offer::owner_count_add(sandbox, &tx.account, 1);
        } else if let Some(unauth_val) = tx.fields.get("Unauthorize") {
            let unauthorized = match decode_account_id(unauth_val) {
                Some(id) => id,
                None => return TxResult::Malformed,
            };
            let dp_key = keylet::deposit_preauth_key(&tx.account, &unauthorized);
            let Some(data) = sandbox.read(&dp_key) else {
                return TxResult::NoEntry;
            };
            let hint = serde_json::from_slice::<serde_json::Value>(&data)
                .ok()
                .and_then(|o| o.get("OwnerNode").and_then(|v| v.as_str()).map(String::from))
                .and_then(|s| u64::from_str_radix(&s, 16).ok());
            // Finding 242 (#106869297 307EE2842F54): rippled unlinks a
            // DepositPreauth with keepRoot FALSE —
            // `view.dirRemove(keylet::ownerDir(account), page, preauthIndex,
            // false)` (DepositPreauth.cpp:283) — so an owner directory the
            // unauthorize empties loses its ROOT page too. We passed true and
            // left the emptied root behind: rnkdphV8uZ unauthorizes its only
            // preauth, mainnet deletes the object, the root page B5675724 and
            // takes OwnerCount 1 -> 0; we kept the page.
            //
            // Audited against every dirRemove in rippled 3.3.0: this is the
            // ONLY site where we disagreed. Tickets (Transactor.cpp:826),
            // CheckCancel (:79/:89), CheckCash (:586/:596), EscrowFinish
            // (:322/:334/:390), EscrowCancel (:145/:157/:202), OracleDelete
            // (:62), PaymentChannelHelpers (:31) and DIDDelete (:41) all keep
            // the root and so do we; SignerListSet (:208) drops it and so do
            // we.
            crate::ledger::directory::owner_dir_remove(sandbox, &tx.account, &dp_key, hint, false);
            sandbox.delete(dp_key);
            crate::tx::offer::owner_count_add(sandbox, &tx.account, -1);
        } else if let Some(arr) = tx.fields.get("AuthorizeCredentials") {
            let sorted = match credentials_checked_sorted(arr, 8) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let dp_key = keylet::deposit_preauth_credentials_key(&tx.account, &sorted);
            {
                let (bal, oc) = match crate::tx::offer::json_at(sandbox, &keylet::account_root_key(&tx.account)) {
                    Some(a) => (
                        a["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
                        a["OwnerCount"].as_u64().unwrap_or(0),
                    ),
                    None => return TxResult::NoAccount,
                };
                if bal.saturating_add(tx.account_fee()) < crate::ledger::fees::account_reserve(sandbox, oc + 1) {
                    return TxResult::InsufficientReserve;
                }
            }
            let mut dp_obj = serde_json::json!({
                "LedgerEntryType": "DepositPreauth",
                "Flags": 0,
                "Account": hex::encode(tx.account),
                "AuthorizeCredentials": credentials_array_json(&sorted),
            });
            let owner_node = crate::ledger::directory::owner_dir_insert(sandbox, &tx.account, &dp_key);
            dp_obj["OwnerNode"] = serde_json::Value::String(format!("{owner_node:x}"));
            sandbox.write(dp_key, serde_json::to_vec(&dp_obj).unwrap());
            crate::tx::offer::owner_count_add(sandbox, &tx.account, 1);
        } else if let Some(arr) = tx.fields.get("UnauthorizeCredentials") {
            let sorted = match credentials_checked_sorted(arr, 8) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let dp_key = keylet::deposit_preauth_credentials_key(&tx.account, &sorted);
            let Some(data) = sandbox.read(&dp_key) else {
                return TxResult::NoEntry;
            };
            let hint = serde_json::from_slice::<serde_json::Value>(&data)
                .ok()
                .and_then(|o| o.get("OwnerNode").and_then(|v| v.as_str()).map(String::from))
                .and_then(|s| u64::from_str_radix(&s, 16).ok());
            crate::ledger::directory::owner_dir_remove(sandbox, &tx.account, &dp_key, hint, false);
            sandbox.delete(dp_key);
            crate::tx::offer::owner_count_add(sandbox, &tx.account, -1);
        }
        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// Clawback
// ---------------------------------------------------------------------------

/// Clawback transactor — issuer claws back IOU tokens from a holder.
///
/// Simplified: modifies the RippleState (trust line) balance between issuer and holder.
pub struct ClawbackTransactor;

impl Transactor for ClawbackTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "Clawback" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        // Amount is required (IOU or MPT amount to claw back)
        let Some(amount) = tx.fields.get("Amount") else {
            return TxResult::Malformed;
        };
        // MPT arm (Clawback.cpp preflightHelper<MPTIssue>): Holder required,
        // may not be the issuer itself, value positive within the signed cap.
        if let Some((_, v)) = crate::tx::mpt::parse_mpt_amount(amount) {
            let Some(holder) = tx.fields.get("Holder").and_then(|h| decode_account_id(h)) else {
                return TxResult::Malformed;
            };
            if holder == tx.account {
                return TxResult::Malformed;
            }
            if v == 0 || v > crate::tx::mpt::MAX_MPT_AMOUNT {
                return TxResult::BadAmount;
            }
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let amount = match tx.fields.get("Amount") {
            Some(a) => a,
            None => return TxResult::Malformed,
        };
        // Finding 373 (campaign 18 5-10 MPT / 9-1 IOU, testnet A6F33689C9FF,
        // EB4860F45631): Clawback::preclaim refuses an AMM account as the
        // holder — tecPSEUDO_ACCOUNT for any pseudo-account once
        // SingleAssetVault is on, else tecAMM_ACCOUNT on sfAMMID — before
        // either arm's own checks (Clawback.cpp:196-203). The holder is
        // `Holder` for an MPT, the amount's issuer field for an IOU.
        {
            let holder = if amount.get("mpt_issuance_id").is_some() {
                tx.fields.get("Holder").and_then(decode_account_id)
            } else {
                amount.get("issuer").and_then(decode_account_id)
            };
            if let Some(h) = holder {
                // First, Clawback.cpp:189-192: the holder must have an AccountRoot, else
                // terNO_ACCOUNT. The issuer is the sender, which preclaim_common has already
                // seen. This comes ahead of every other test, the issuer's clawback flags
                // included; the IOU arm used to test the flags first, and the 3.3 NoAccount
                // audit (10-13) found it.
                let Some(root) = crate::tx::offer::json_at(sandbox, &keylet::account_root_key(&h)) else {
                    return TxResult::NoAccount;
                };
                let sav = crate::ledger::amendments::enabled(sandbox, crate::ledger::amendments::SINGLE_ASSET_VAULT);
                if sav && is_pseudo_account(sandbox, &h) {
                    return TxResult::TecPseudoAccount;
                }
                if root.get("AMMID").is_some() {
                    return TxResult::TecAmmAccount;
                }
            }
        }

        // MPT arm (Clawback.cpp preclaimHelper<MPTIssue> + applyHelper).
        // rippled's preclaim order decides the code: missing issuance or
        // missing holder MPToken → tecOBJECT_NOT_FOUND; no lsfMPTCanClawback
        // or wrong issuer → tecNO_PERMISSION; a holder whose spendable
        // balance is zero → tecINSUFFICIENT_FUNDS (3EC225FD, l106259185 —
        // the tx still consumes its Ticket, which is all its meta shows).
        // (tecPSEUDO_ACCOUNT / tecAMM_ACCOUNT holders: judged above, F373.)
        if let Some((mptid, value)) = crate::tx::mpt::parse_mpt_amount(amount) {
            let holder = match tx.fields.get("Holder").and_then(|h| decode_account_id(h)) {
                Some(h) => h,
                None => return TxResult::Malformed,
            };
            if !sandbox.exists(&keylet::account_root_key(&holder)) {
                return TxResult::NoAccount;
            }
            let issuance_key = keylet::mpt_issuance_key(&mptid);
            let Some(mut issuance) = sandbox
                .read(&issuance_key)
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            else {
                return TxResult::ObjectNotFound;
            };
            let iflags = issuance.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
            if iflags & crate::tx::mpt::LSF_MPT_CAN_CLAWBACK == 0 {
                return TxResult::NoPermission;
            }
            let issuer_ok = issuance
                .get("Issuer")
                .and_then(|v| v.as_str())
                .and_then(crate::tx::offer::decode20)
                .map(|i| i == tx.account)
                .unwrap_or(false);
            if !issuer_ok {
                return TxResult::NoPermission;
            }
            let token_key = keylet::mptoken_key(&issuance_key, &holder);
            let Some(mut token) = sandbox
                .read(&token_key)
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            else {
                return TxResult::ObjectNotFound;
            };
            crate::tx::alphanet::coupons::settle(sandbox, &issuance, &mut token);
            let spendable = token
                .get("MPTAmount")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            if spendable == 0 {
                return TxResult::InsufficientFunds;
            }
            // Claw min(spendable, amount): holder MPTAmount down (zero is
            // omitted — SoeDefault), issuance OutstandingAmount down
            // (SoeRequired — "0" stays written).
            let claw = spendable.min(value);
            let rest = spendable - claw;
            if rest == 0 {
                if let Some(o) = token.as_object_mut() {
                    o.remove("MPTAmount");
                }
            } else {
                token["MPTAmount"] = serde_json::Value::String(rest.to_string());
            }
            sandbox.write(token_key, serde_json::to_vec(&token).unwrap_or_default());
            let outstanding = issuance
                .get("OutstandingAmount")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            issuance["OutstandingAmount"] =
                serde_json::Value::String(outstanding.saturating_sub(claw).to_string());
            sandbox.write(issuance_key, serde_json::to_vec(&issuance).unwrap_or_default());
            return TxResult::Success;
        }

        // Amount must be an IOU object: {currency, issuer, value}
        let currency_str = match amount.get("currency").and_then(|c| c.as_str()) {
            Some(c) => c,
            None => return TxResult::Malformed,
        };
        let holder = match amount.get("issuer").and_then(|i| decode_account_id(i)) {
            Some(id) => id,
            None => return TxResult::Malformed,
        };
        // The amount must be positive (temBAD_AMOUNT); the exact value is read where it is moved.
        match amount.get("value").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()) {
            Some(v) if v > 0.0 => {}
            _ => return TxResult::BadAmount,
        }

        // Build the currency code (20 bytes)
        let currency = {
            let mut code = [0u8; 20];
            if currency_str.len() == 3 {
                code[12] = currency_str.as_bytes()[0];
                code[13] = currency_str.as_bytes()[1];
                code[14] = currency_str.as_bytes()[2];
            } else if currency_str.len() == 40 {
                if let Ok(bytes) = hex::decode(currency_str) {
                    if bytes.len() == 20 {
                        code.copy_from_slice(&bytes);
                    }
                }
            }
            code
        };

        // Finding 351 (devnet #5489422 953947B4, a fuzzer's Clawback from an issuer that never
        // enabled clawback). The order is Clawback::preclaim's:
        // - the holder must exist (terNO_ACCOUNT, Clawback.cpp:189-192, tested above ahead of
        //   both arms);
        // - then preclaimHelper<Issue> (Clawback.cpp:99-145): the issuer must carry
        //   lsfAllowTrustLineClawback and not lsfNoFreeze (tecNO_PERMISSION);
        // - the line must exist (tecNO_LINE, not tecNO_ENTRY);
        // - the balance must sit on the holder's side (tecNO_PERMISSION);
        // - the holder must hold something (tecINSUFFICIENT_FUNDS).
        // We used to read the line first and say tecNO_ENTRY / tesSUCCESS.
        {
            const LSF_ALLOW_TRUSTLINE_CLAWBACK: u64 = 0x8000_0000;
            const LSF_NO_FREEZE: u64 = 0x0020_0000;
            let iflags = crate::tx::offer::json_at(sandbox, &keylet::account_root_key(&tx.account))
                .and_then(|a| a["Flags"].as_u64())
                .unwrap_or(0);
            if iflags & LSF_ALLOW_TRUSTLINE_CLAWBACK == 0 || iflags & LSF_NO_FREEZE != 0 {
                return TxResult::NoPermission;
            }
        }
        // The issuer (sender of clawback) and the holder define the trust line
        let line_key = keylet::ripple_state_key(&tx.account, &holder, &currency);

        let line_data = match sandbox.read(&line_key) {
            Some(d) => d,
            None => return TxResult::NoLine,
        };

        let line: serde_json::Value = match serde_json::from_slice(&line_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };

        // RippleState Balance is from low account's perspective.
        // Positive balance means low account holds tokens issued by high account.
        // Negative balance means high account holds tokens issued by low account.
        let balance_str = line["Balance"]["value"].as_str().unwrap_or("0");
        let balance: f64 = balance_str.parse().unwrap_or(0.0);

        // Determine direction: if issuer (tx.account) is the low account,
        // the holder's balance is negative from low's perspective.
        let issuer_is_low = tx.account < holder;
        let holder_balance = if issuer_is_low { -balance } else { balance };

        if holder_balance < 0.0 {
            // The balance sits on the ISSUER's side: tecNO_PERMISSION (Clawback.cpp:117-125).
            return TxResult::NoPermission;
        }
        if holder_balance <= 0.0 {
            // Holder has no tokens to claw back: tecINSUFFICIENT_FUNDS (:142).
            return TxResult::InsufficientFunds;
        }

        // Finding 403 (mainnet #107263299 DC750F7C1704): rippled moves min(accountHolds, Amount) from the
        // holder to the issuer with `directSendNoFee` (Clawback.cpp `applyHelper<Issue>`): exact decimal
        // amounts, and `rippleCredit`'s line mechanics. The engine subtracted in f64 and wrote
        // 0.00000000049476… where 200,000.0000000005 − 200,000 is 0.0000000005. The sign checks above can
        // stay in f64: parsing keeps the sign and the non-zero-ness of every IOU value.
        let asset = crate::flow::steps::Asset { currency, issuer: Some(tx.account) };
        let (claw_negative, claw_me) = crate::tx::offer::signed_value(amount);
        let claw = crate::flow::amounts::IouAmount::from_me(claw_negative, claw_me);
        let mut ps = crate::flow::payment_sandbox::PaymentSandbox::new(sandbox);
        let spendable = crate::flow::view::account_holds_iou(
            &ps,
            &holder,
            &asset,
            crate::flow::view::FreezeHandling::IgnoreFreeze,
            crate::flow::view::AuthHandling::IgnoreAuth,
        );
        crate::flow::view::ripple_credit_pub(&mut ps, &holder, &tx.account, &asset, spendable.min(claw));

        TxResult::Success
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::sandbox::Sandbox;
    use crate::ledger::state::LedgerState;
    use xrpl_core::types::Hash256;

    /// Finding 333: owner, accepted credential, expired credential, stranger.
    #[test]
    fn account_in_domain_admits_the_owner_and_accepted_unexpired_credentials() {
        let owner = [0x31u8; 20];
        let issuer = [0x32u8; 20];
        let holder = [0x33u8; 20];
        let expired = [0x34u8; 20];
        let stranger = [0x35u8; 20];
        let mut state = make_state(&[(owner, 1_000_000_000)]);
        let dkey = Hash256([0x77u8; 32]);
        let pd = serde_json::json!({
            "LedgerEntryType": "PermissionedDomain", "Flags": 0, "Owner": hex::encode(owner), "Sequence": 1,
            "AcceptedCredentials": [{"Credential": {"Issuer": hex::encode(issuer), "CredentialType": "ABCD"}}],
        });
        state.state_map.insert(dkey, serde_json::to_vec(&pd).unwrap()).unwrap();
        for (who, flags, exp) in [(holder, 0x0001_0000u64, None), (expired, 0x0001_0000, Some(5u64)), (stranger, 0, None)] {
            let mut cred = serde_json::json!({
                "LedgerEntryType": "Credential", "Subject": hex::encode(who), "Issuer": hex::encode(issuer),
                "CredentialType": "ABCD", "Flags": flags,
            });
            if let Some(e) = exp {
                cred["Expiration"] = serde_json::Value::from(e);
            }
            let key = crate::tx::credential::credential_key(&who, &issuer, &hex::decode("ABCD").unwrap());
            state.state_map.insert(key, serde_json::to_vec(&cred).unwrap()).unwrap();
        }
        let sb = Sandbox::new(&state); // close_time 10 > Expiration 5 ⇒ expired
        assert!(account_in_domain(&sb, &owner, &dkey));
        assert!(account_in_domain(&sb, &holder, &dkey));
        assert!(!account_in_domain(&sb, &expired, &dkey));
        assert!(!account_in_domain(&sb, &stranger, &dkey), "unaccepted credential");
        assert!(!account_in_domain(&sb, &owner, &Hash256([0x78u8; 32])), "missing domain");
    }

    fn make_state(accounts: &[([u8; 20], u64)]) -> LedgerState {
        let header = LedgerHeader {
            sequence: 100,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 10,
            close_time_resolution: 10,
            close_flags: 0,
        };
        let mut state = LedgerState::new_unverified(header);
        for (id, balance) in accounts {
            let acct = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": hex::encode(id),
                "Balance": balance.to_string(),
                "Sequence": 1,
                "OwnerCount": 0,
            });
            let key = keylet::account_root_key(id);
            state.state_map.insert(key, serde_json::to_vec(&acct).unwrap()).unwrap();
        }
        state
    }

    fn read_owner_count(sandbox: &Sandbox, id: &[u8; 20]) -> u64 {
        let key = keylet::account_root_key(id);
        let data = sandbox.read(&key).expect("account not found");
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        v["OwnerCount"].as_u64().unwrap_or(0)
    }

    #[test]
    fn set_regular_key() {
        let alice = [0x01u8; 20];
        let state = make_state(&[(alice, 50_000_000)]);

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: alice,
            tx_type: "SetRegularKey".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "RegularKey": hex::encode([0xFFu8; 20]),
            }),
            inner_batch: false,
        };

        assert_eq!(SetRegularKeyTransactor.preflight(&tx), TxResult::Success);
        assert_eq!(SetRegularKeyTransactor.preclaim(&tx, &sandbox), TxResult::Success);
        assert_eq!(SetRegularKeyTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        // Verify key was set
        let acct_key = keylet::account_root_key(&alice);
        let data = sandbox.read(&acct_key).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["RegularKey"].as_str().unwrap(), hex::encode([0xFFu8; 20]));
    }

    /// A master-signed SetRegularKey on a fresh account is the free form:
    /// its base fee is zero, so `!minimumFee(...)` SPENDS the password
    /// (lsfPasswordSpent) whatever fee the sender actually paid
    /// (SetRegularKey.cpp:71; #106696325 5B7E148E paid 12 drops, finding 60).
    #[test]
    fn master_signed_regular_key_spends_the_password_whatever_fee_is_paid() {
        let master_pk = [0x02u8; 33];
        let alice = xrpl_core::crypto::signing::public_key_to_account_id(&master_pk);
        let state = make_state(&[(alice, 50_000_000)]);
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: alice,
            tx_type: "SetRegularKey".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "RegularKey": hex::encode([0xFFu8; 20]),
                "SigningPubKey": hex::encode_upper(master_pk),
            }),
            inner_batch: false,
        };
        assert_eq!(SetRegularKeyTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
        let data = sandbox.read(&keylet::account_root_key(&alice)).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["Flags"].as_u64().unwrap_or(0) & 0x0001_0000, 0x0001_0000);
        assert_eq!(v["RegularKey"].as_str().unwrap(), hex::encode([0xFFu8; 20]));

        // Fee 0 is the canonical free form — valid, same effect.
        let free = TxFields { fee: 0, ..tx.clone() };
        assert_eq!(SetRegularKeyTransactor.preflight(&free), TxResult::Success);
    }

    /// Signed with a regular key (SigningPubKey derives someone else) or
    /// multi-signed (empty SigningPubKey): the base fee is the normal one and
    /// the password stays armed.
    #[test]
    fn regular_or_multi_signed_regular_key_keeps_the_password_armed() {
        let alice = [0x01u8; 20];
        let state = make_state(&[(alice, 50_000_000)]);
        for spk in [hex::encode_upper([0x03u8; 33]), String::new()] {
            let mut sandbox = Sandbox::new(&state);
            let tx = TxFields {
                account: alice,
                tx_type: "SetRegularKey".to_string(),
                fee: 12,
                sequence: 1,
                ticket_seq: None,
                last_ledger_seq: None,
                fields: serde_json::json!({
                    "RegularKey": hex::encode([0xFFu8; 20]),
                    "SigningPubKey": spk,
                }),
                inner_batch: false,
            };
            assert_eq!(SetRegularKeyTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
            let data = sandbox.read(&keylet::account_root_key(&alice)).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(v["Flags"].as_u64().unwrap_or(0) & 0x0001_0000, 0);
        }
    }

    /// Clearing the key with the master disabled and no signer list is
    /// tecNO_ALTERNATIVE_KEY (SetRegularKey.cpp:81-83).
    #[test]
    fn clear_regular_key_with_master_disabled_needs_a_signer_list() {
        let alice = [0x01u8; 20];
        let mut state = make_state(&[(alice, 50_000_000)]);
        let key = keylet::account_root_key(&alice);
        let mut acct: serde_json::Value =
            serde_json::from_slice(&state.state_map.lookup(&key).unwrap()).unwrap();
        acct["Flags"] = serde_json::json!(0x0010_0000u64);
        acct["RegularKey"] = serde_json::json!(hex::encode([0xAAu8; 20]));
        state.state_map.insert(key, serde_json::to_vec(&acct).unwrap()).unwrap();
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: alice,
            tx_type: "SetRegularKey".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({"SigningPubKey": hex::encode_upper([0x03u8; 33])}),
            inner_batch: false,
        };
        assert_eq!(SetRegularKeyTransactor.do_apply(&tx, &mut sandbox), TxResult::NoAlternativeKey);
    }

    #[test]
    fn clear_regular_key() {
        let alice = [0x01u8; 20];
        let state = make_state(&[(alice, 50_000_000)]);

        let mut sandbox = Sandbox::new(&state);

        // First set
        let set_tx = TxFields {
            account: alice,
            tx_type: "SetRegularKey".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({"RegularKey": hex::encode([0xAAu8; 20])}),
            inner_batch: false,
        };
        SetRegularKeyTransactor.do_apply(&set_tx, &mut sandbox);

        // Then clear (no RegularKey field)
        let clear_tx = TxFields {
            account: alice,
            tx_type: "SetRegularKey".to_string(),
            fee: 12,
            sequence: 2,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({}),
            inner_batch: false,
        };
        assert_eq!(SetRegularKeyTransactor.do_apply(&clear_tx, &mut sandbox), TxResult::Success);

        let acct_key = keylet::account_root_key(&alice);
        let data = sandbox.read(&acct_key).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert!(v.get("RegularKey").is_none());
    }

    #[test]
    fn signer_list_set_and_remove() {
        let alice = [0x01u8; 20];
        let state = make_state(&[(alice, 50_000_000)]);

        let mut sandbox = Sandbox::new(&state);

        // Set signer list with quorum=2
        let set_tx = TxFields {
            account: alice,
            tx_type: "SignerListSet".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "SignerQuorum": 2,
                "SignerEntries": [
                    {"SignerEntry": {"Account": hex::encode([0x02u8; 20]), "SignerWeight": 1}},
                    {"SignerEntry": {"Account": hex::encode([0x03u8; 20]), "SignerWeight": 1}},
                ]
            }),
            inner_batch: false,
        };

        assert_eq!(SignerListSetTransactor.preflight(&set_tx), TxResult::Success);
        assert_eq!(SignerListSetTransactor.do_apply(&set_tx, &mut sandbox), TxResult::Success);
        assert_eq!(read_owner_count(&sandbox, &alice), 1);

        // Remove signer list (quorum=0)
        let remove_tx = TxFields {
            account: alice,
            tx_type: "SignerListSet".to_string(),
            fee: 12,
            sequence: 2,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({"SignerQuorum": 0}),
            inner_batch: false,
        };

        assert_eq!(SignerListSetTransactor.do_apply(&remove_tx, &mut sandbox), TxResult::Success);
        assert_eq!(read_owner_count(&sandbox, &alice), 0);
    }

    /// #107989363 0A9A6F552C51: deleting a list from before MultiSignReserve (no lsfOneOwnerCount) gives back
    /// 2 + its entries, not one. Mainnet's OwnerCount went 14 → 10 for a 2-entry list; ours went 14 → 13.
    #[test]
    fn removing_a_legacy_signer_list_gives_back_two_plus_its_entries() {
        let alice = [0x01u8; 20];
        let state = make_state(&[(alice, 50_000_000)]);
        let mut sandbox = Sandbox::new(&state);
        let tx = |sequence, fields| TxFields {
            account: alice,
            tx_type: "SignerListSet".to_string(),
            fee: 12,
            sequence,
            ticket_seq: None,
            last_ledger_seq: None,
            fields,
            inner_batch: false,
        };
        let set = tx(
            1,
            serde_json::json!({
                "SignerQuorum": 2,
                "SignerEntries": [
                    {"SignerEntry": {"Account": hex::encode([0x02u8; 20]), "SignerWeight": 1}},
                    {"SignerEntry": {"Account": hex::encode([0x03u8; 20]), "SignerWeight": 1}},
                ]
            }),
        );
        assert_eq!(SignerListSetTransactor.do_apply(&set, &mut sandbox), TxResult::Success);

        // Make it a legacy list: no lsfOneOwnerCount, charged 2 + 2 entries, beside 10 other objects.
        let key = keylet::signers_key(&alice);
        let mut list: serde_json::Value = serde_json::from_slice(&sandbox.read(&key).unwrap()).unwrap();
        list["Flags"] = 0.into();
        sandbox.write(key, serde_json::to_vec(&list).unwrap());
        crate::tx::offer::owner_count_add(&mut sandbox, &alice, 13);
        assert_eq!(read_owner_count(&sandbox, &alice), 14);

        let remove = tx(2, serde_json::json!({"SignerQuorum": 0}));
        assert_eq!(SignerListSetTransactor.do_apply(&remove, &mut sandbox), TxResult::Success);
        assert_eq!(read_owner_count(&sandbox, &alice), 10);
        assert!(!sandbox.exists(&key));
    }

    #[test]
    fn deposit_preauth_authorize_and_unauthorize() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let state = make_state(&[(alice, 50_000_000), (bob, 50_000_000)]);

        let mut sandbox = Sandbox::new(&state);

        // Authorize bob
        let auth_tx = TxFields {
            account: alice,
            tx_type: "DepositPreauth".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Authorize": hex::encode(bob),
            }),
            inner_batch: false,
        };

        assert_eq!(DepositPreauthTransactor.preflight(&auth_tx), TxResult::Success);
        assert_eq!(DepositPreauthTransactor.do_apply(&auth_tx, &mut sandbox), TxResult::Success);

        let dp_key = keylet::deposit_preauth_key(&alice, &bob);
        assert!(sandbox.exists(&dp_key));
        assert_eq!(read_owner_count(&sandbox, &alice), 1);

        // Unauthorize bob
        let unauth_tx = TxFields {
            account: alice,
            tx_type: "DepositPreauth".to_string(),
            fee: 12,
            sequence: 2,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Unauthorize": hex::encode(bob),
            }),
            inner_batch: false,
        };

        assert_eq!(DepositPreauthTransactor.do_apply(&unauth_tx, &mut sandbox), TxResult::Success);
        assert!(!sandbox.exists(&dp_key));
        assert_eq!(read_owner_count(&sandbox, &alice), 0);
    }

    #[test]
    fn deposit_preauth_both_fields_rejected() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let tx = TxFields {
            account: alice,
            tx_type: "DepositPreauth".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Authorize": hex::encode(bob),
                "Unauthorize": hex::encode(bob),
            }),
            inner_batch: false,
        };
        assert_eq!(DepositPreauthTransactor.preflight(&tx), TxResult::Malformed);
    }

    #[test]
    fn clawback_reduces_trust_line_balance() {
        let issuer = [0x01u8; 20]; // low account
        let holder = [0x02u8; 20]; // high account
        let mut state = make_state(&[(issuer, 50_000_000), (holder, 50_000_000)]);

        {
            // The issuer enabled clawback (lsfAllowTrustLineClawback).
            let k = keylet::account_root_key(&issuer);
            let mut a: serde_json::Value = serde_json::from_slice(&Sandbox::new(&state).read(&k).unwrap()).unwrap();
            a["Flags"] = serde_json::json!(0x8000_0000u64);
            state.state_map.insert(k, serde_json::to_vec(&a).unwrap()).unwrap();
        }

        let mut sandbox = Sandbox::new(&state);

        // Create a trust line with holder balance of 100 USD
        // issuer < holder, so Balance is -100 from low's perspective
        // (negative means high account holds tokens from low account's issuance)
        let currency_code = {
            let mut code = [0u8; 20];
            code[12] = b'U';
            code[13] = b'S';
            code[14] = b'D';
            code
        };
        let line_key = keylet::ripple_state_key(&issuer, &holder, &currency_code);
        let line_obj = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": {"currency": "USD", "issuer": "0000000000000000000000000000000000000000", "value": "-100"},
            "LowLimit": {"currency": "USD", "issuer": hex::encode(issuer), "value": "0"},
            "HighLimit": {"currency": "USD", "issuer": hex::encode(holder), "value": "1000"},
            "Flags": 0,
        });
        sandbox.write(line_key, serde_json::to_vec(&line_obj).unwrap());

        // Issuer claws back 30 USD
        let tx = TxFields {
            account: issuer,
            tx_type: "Clawback".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": {
                    "currency": "USD",
                    "issuer": hex::encode(holder),
                    "value": "30"
                }
            }),
            inner_batch: false,
        };

        assert_eq!(ClawbackTransactor.preflight(&tx), TxResult::Success);
        assert_eq!(ClawbackTransactor.preclaim(&tx, &sandbox), TxResult::Success);
        assert_eq!(ClawbackTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        // Balance should now be -70 (holder has 70 USD left)
        let data = sandbox.read(&line_key).unwrap();
        let line: serde_json::Value = serde_json::from_slice(&data).unwrap();
        let balance: f64 = line["Balance"]["value"].as_str().unwrap().parse().unwrap();
        assert!((balance - (-70.0)).abs() < 0.001);
    }

    #[test]
    fn clawback_decodes_base58_holder_issuer() {
        // The probe never hex-normalises the nested Amount.issuer, so Clawback
        // sees the holder as a base58 r-address. A hex-only decode returned
        // None -> Malformed, wrongly dropping a tx mainnet applies (a spurious
        // reject is consensus-relevant). offer::decode20 handles base58.
        let issuer = [0x01u8; 20];
        let holder_addr = "rNR6vtb85KWJyTs86mcHB2UqNVwgnaBGRF";
        let holder =
            crate::tx::offer::decode20(holder_addr).expect("base58 holder must decode");
        let mut state = make_state(&[(issuer, 50_000_000), (holder, 50_000_000)]);

        {
            // The issuer enabled clawback (lsfAllowTrustLineClawback).
            let k = keylet::account_root_key(&issuer);
            let mut a: serde_json::Value = serde_json::from_slice(&Sandbox::new(&state).read(&k).unwrap()).unwrap();
            a["Flags"] = serde_json::json!(0x8000_0000u64);
            state.state_map.insert(k, serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let mut sandbox = Sandbox::new(&state);

        let currency_code = {
            let mut code = [0u8; 20];
            code[12] = b'U';
            code[13] = b'S';
            code[14] = b'D';
            code
        };
        let line_key = keylet::ripple_state_key(&issuer, &holder, &currency_code);
        let (low, high) = if issuer < holder {
            (hex::encode(issuer), hex::encode(holder))
        } else {
            (hex::encode(holder), hex::encode(issuer))
        };
        let bal = if issuer < holder { "-100" } else { "100" };
        let line_obj = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": {"currency": "USD", "issuer": "0000000000000000000000000000000000000000", "value": bal},
            "LowLimit": {"currency": "USD", "issuer": low, "value": "0"},
            "HighLimit": {"currency": "USD", "issuer": high, "value": "1000"},
            "Flags": 0,
        });
        sandbox.write(line_key, serde_json::to_vec(&line_obj).unwrap());

        let tx = TxFields {
            account: issuer,
            tx_type: "Clawback".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            // base58 issuer, exactly as the probe feeds it.
            fields: serde_json::json!({
                "Amount": { "currency": "USD", "issuer": holder_addr, "value": "30" }
            }),
            inner_batch: false,
        };
        // Was Malformed before the fix (base58 holder failed the hex-only decode).
        assert_eq!(
            ClawbackTransactor.do_apply(&tx, &mut sandbox),
            TxResult::Success
        );
    }

    #[test]
    fn clawback_no_trust_line_fails() {
        let issuer = [0x01u8; 20];
        // The holder exists (else terNO_ACCOUNT); only its line is missing.
        let mut state = make_state(&[(issuer, 50_000_000), ([0x02u8; 20], 50_000_000)]);

        {
            // The issuer enabled clawback (lsfAllowTrustLineClawback).
            let k = keylet::account_root_key(&issuer);
            let mut a: serde_json::Value = serde_json::from_slice(&Sandbox::new(&state).read(&k).unwrap()).unwrap();
            a["Flags"] = serde_json::json!(0x8000_0000u64);
            state.state_map.insert(k, serde_json::to_vec(&a).unwrap()).unwrap();
        }

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: issuer,
            tx_type: "Clawback".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": {
                    "currency": "USD",
                    "issuer": hex::encode([0x02u8; 20]),
                    "value": "50"
                }
            }),
            inner_batch: false,
        };
        // Finding 351: a missing line is tecNO_LINE (Clawback.cpp:114).
        assert_eq!(ClawbackTransactor.do_apply(&tx, &mut sandbox), TxResult::NoLine);
    }

    /// fixCleanup3_4_0's domain helpers: `valid_domain` (preclaim, read-only)
    /// and `verify_valid_domain` (do_apply, deletes the expired credential).
    #[test]
    fn valid_domain_and_verify_valid_domain_under_fixcleanup340() {
        let owner = [0x31u8; 20];
        let issuer = [0x32u8; 20];
        let holder = [0x33u8; 20];
        let expired = [0x34u8; 20];
        let stranger = [0x35u8; 20];
        let mut state = make_state(&[(owner, 1_000_000_000), (expired, 1_000_000_000)]);
        let dkey = Hash256([0x77u8; 32]);
        let pd = serde_json::json!({
            "LedgerEntryType": "PermissionedDomain", "Flags": 0, "Owner": hex::encode(owner), "Sequence": 1,
            "AcceptedCredentials": [{"Credential": {"Issuer": hex::encode(issuer), "CredentialType": "ABCD"}}],
        });
        state.state_map.insert(dkey, serde_json::to_vec(&pd).unwrap()).unwrap();
        let mut keys = std::collections::HashMap::new();
        for (who, flags, exp) in [(holder, 0x0001_0000u64, None), (expired, 0x0001_0000, Some(5u64)), (stranger, 0, None)] {
            let mut cred = serde_json::json!({
                "LedgerEntryType": "Credential", "Subject": hex::encode(who), "Issuer": hex::encode(issuer),
                "CredentialType": "ABCD", "Flags": flags,
            });
            if let Some(e) = exp {
                cred["Expiration"] = serde_json::Value::from(e);
            }
            let key = crate::tx::credential::credential_key(&who, &issuer, &hex::decode("ABCD").unwrap());
            state.state_map.insert(key, serde_json::to_vec(&cred).unwrap()).unwrap();
            keys.insert(who, key);
        }
        let mut sb = Sandbox::new(&state); // close_time 10 > Expiration 5 ⇒ expired
        assert_eq!(domain_owner(&sb, &dkey), Some(owner));
        assert_eq!(valid_domain(&sb, &dkey, &holder), TxResult::Success);
        assert_eq!(valid_domain(&sb, &dkey, &expired), TxResult::Expired);
        assert_eq!(valid_domain(&sb, &dkey, &stranger), TxResult::NoAuth, "unaccepted credential");
        assert_eq!(valid_domain(&sb, &Hash256([0x78u8; 32]), &holder), TxResult::ObjectNotFound);
        assert_eq!(verify_valid_domain(&mut sb, &holder, &dkey), TxResult::Success);
        assert!(sb.exists(&keys[&holder]), "a live credential is untouched");
        assert_eq!(verify_valid_domain(&mut sb, &expired, &dkey), TxResult::Expired);
        assert!(!sb.exists(&keys[&expired]), "the expired credential is deleted");
        assert_eq!(verify_valid_domain(&mut sb, &stranger, &dkey), TxResult::NoPermission);
        assert!(!is_pseudo_account(&sb, &owner));
        let akey = keylet::account_root_key(&owner);
        let mut a: serde_json::Value = serde_json::from_slice(&sb.read(&akey).unwrap()).unwrap();
        a["AMMID"] = serde_json::Value::String("00".repeat(32));
        sb.write(akey, serde_json::to_vec(&a).unwrap());
        assert!(is_pseudo_account(&sb, &owner));
    }

    /// F1 class: every rippled read of a DomainID is `keylet::permissionedDomain(id)`,
    /// typed ltPERMISSIONED_DOMAIN (PermissionedDEXHelpers.cpp:34, CredentialHelpers.cpp
    /// :212, Payment.cpp:490, OfferCreate.cpp:250, PermissionedDomainSet.cpp:67,
    /// PermissionedDomainDelete.cpp:31): a key naming any other entry is no domain. We
    /// read it untyped, and an owner DirectoryNode (whose Owner is its account) passed
    /// for a domain that account owns: OfferCreate rested a domain offer, a payment to
    /// self entered the domain books, PermissionedDomainSet rewrote the directory and
    /// PermissionedDomainDelete deleted it; an Escrow was tecNO_PERMISSION, not tecNO_ENTRY.
    #[test]
    fn a_domain_id_naming_another_entry_type_is_no_domain() {
        let owner = [0x31u8; 20];
        let mut state = make_state(&[(owner, 1_000_000_000)]);
        let escrow = keylet::escrow_key(&owner, 3);
        let dir = keylet::owner_dir_key(&owner);
        for (key, obj) in [
            (escrow, serde_json::json!({
                "LedgerEntryType": "Escrow", "Flags": 0, "Account": hex::encode(owner),
                "Destination": hex::encode(owner), "Amount": "5000000", "FinishAfter": 1000, "OwnerNode": "0",
            })),
            (dir, serde_json::json!({
                "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": hex::encode(owner),
                "RootIndex": hex::encode_upper(dir.0), "Indexes": [hex::encode_upper(escrow.0)],
            })),
        ] {
            state.state_map.insert(key, serde_json::to_vec(&obj).unwrap()).unwrap();
        }
        let mut sb = Sandbox::new(&state);
        assert!(!account_in_domain(&sb, &owner, &dir));
        assert_eq!(domain_owner(&sb, &dir), None);
        assert_eq!(valid_domain(&sb, &dir, &owner), TxResult::ObjectNotFound);
        assert_eq!(verify_valid_domain(&mut sb, &owner, &dir), TxResult::ObjectNotFound);
        let t = |tx_type: &str, domain: Hash256| TxFields {
            account: owner, tx_type: tx_type.into(), fee: 12, sequence: 1, ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "DomainID": hex::encode_upper(domain.0),
                "AcceptedCredentials": [{"Credential": {"Issuer": hex::encode(owner), "CredentialType": "4B5943"}}],
            }),
            inner_batch: false,
        };
        assert_eq!(PermissionedDomainSetTransactor.do_apply(&t("PermissionedDomainSet", dir), &mut sb), TxResult::NoEntry);
        for key in [dir, escrow] {
            assert_eq!(
                PermissionedDomainDeleteTransactor.do_apply(&t("PermissionedDomainDelete", key), &mut sb),
                TxResult::NoEntry,
            );
        }
        let after: serde_json::Value = serde_json::from_slice(&sb.read(&dir).unwrap()).unwrap();
        assert!(after.get("AcceptedCredentials").is_none() && sb.exists(&escrow), "nothing written, nothing deleted");
    }
}

// ---------------------------------------------------------------------------
// DID — DIDSet / DIDDelete (DIDSet.cpp / DIDDelete.cpp; ⚠ no mainnet
// specimen in any fixture window — blind source port, the scout is the
// verifier when one lands).
// ---------------------------------------------------------------------------

/// Shared create tail (DIDSet.cpp addSLE): reserve on the CURRENT (post-fee)
/// balance, insert, owner-dir link, OwnerCount+1.
fn add_owned_object(
    sandbox: &mut Sandbox,
    owner: &[u8; 20],
    key: xrpl_core::types::Hash256,
    mut obj: serde_json::Value,
) -> TxResult {
    let acct_key = keylet::account_root_key(owner);
    let Some(acct) = crate::tx::offer::json_at(sandbox, &acct_key) else {
        return TxResult::NoAccount;
    };
    let balance = acct["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let oc = acct["OwnerCount"].as_u64().unwrap_or(0);
    if balance < crate::ledger::fees::account_reserve(sandbox, oc + 1) {
        return TxResult::InsufficientReserve;
    }
    let node = crate::ledger::directory::owner_dir_insert(sandbox, owner, &key);
    obj["OwnerNode"] = serde_json::Value::String(format!("{node:x}"));
    sandbox.write(key, serde_json::to_vec(&obj).unwrap_or_default());
    crate::tx::offer::owner_count_add(sandbox, owner, 1);
    TxResult::Success
}

/// Shared delete tail (DIDDelete.cpp deleteSLE): dir unlink (keep_root),
/// OwnerCount-1, erase. tecNO_ENTRY when the object is absent.
fn delete_owned_object(
    sandbox: &mut Sandbox,
    owner: &[u8; 20],
    key: xrpl_core::types::Hash256,
) -> TxResult {
    let Some(obj) = crate::tx::offer::json_at(sandbox, &key) else {
        return TxResult::NoEntry;
    };
    let hint = obj
        .get("OwnerNode")
        .and_then(|v| v.as_str())
        .and_then(|h| u64::from_str_radix(h, 16).ok());
    crate::ledger::directory::owner_dir_remove(sandbox, owner, &key, hint, true);
    crate::tx::offer::owner_count_add(sandbox, owner, -1);
    sandbox.delete(key);
    TxResult::Success
}

pub struct DIDSetTransactor;

impl Transactor for DIDSetTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "DIDSet" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        // At least one of the three payload fields must appear (preflight
        // temEMPTY_DID is a tem; the tec arm is handled in do_apply).
        if ["URI", "DIDDocument", "Data"].iter().all(|f| tx.fields.get(f).is_none()) {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        if !sandbox.exists(&keylet::account_root_key(&tx.account)) {
            return TxResult::NoAccount;
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let key = keylet::did_key(&tx.account);
        let update = |obj: &mut serde_json::Value| {
            for f in ["URI", "DIDDocument", "Data"] {
                if let Some(v) = tx.fields.get(f).and_then(|v| v.as_str()) {
                    if v.is_empty() {
                        obj.as_object_mut().map(|o| o.remove(f));
                    } else {
                        obj[f] = serde_json::Value::String(v.to_string());
                    }
                }
            }
        };
        if let Some(mut did) = crate::tx::offer::json_at(sandbox, &key) {
            update(&mut did);
            if ["URI", "DIDDocument", "Data"].iter().all(|f| did.get(f).is_none()) {
                return TxResult::EmptyDid;
            }
            sandbox.write(key, serde_json::to_vec(&did).unwrap_or_default());
            return TxResult::Success;
        }
        // Finding 187: `sfFlags` is soeREQUIRED on the DID ledger format, so a
        // freshly created DID serialises `Flags: 0` right after its type —
        // `22 00000000` — whether or not DIDSet touches it. #106796939
        // B4CE24D232CE (rDcohNUmBA sets Data): mainnet's object is 112 bytes,
        // ours 107, the five missing bytes being exactly that field.
        let mut did = serde_json::json!({
            "LedgerEntryType": "DID",
            "Flags": 0u64,
            "Account": hex::encode(tx.account),
        });
        update(&mut did);
        if ["URI", "DIDDocument", "Data"].iter().all(|f| did.get(f).is_none()) {
            return TxResult::EmptyDid; // fixEmptyDID
        }
        add_owned_object(sandbox, &tx.account, key, did)
    }
}

pub struct DIDDeleteTransactor;

impl Transactor for DIDDeleteTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "DIDDelete" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        if !sandbox.exists(&keylet::account_root_key(&tx.account)) {
            return TxResult::NoAccount;
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        delete_owned_object(sandbox, &tx.account, keylet::did_key(&tx.account))
    }
}

// ---------------------------------------------------------------------------
// PermissionedDomain — Set / Delete (⚠ blind source port, no specimen).
// ---------------------------------------------------------------------------

pub struct PermissionedDomainSetTransactor;

impl Transactor for PermissionedDomainSetTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "PermissionedDomainSet" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("AcceptedCredentials").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(true) {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        if !sandbox.exists(&keylet::account_root_key(&tx.account)) {
            return TxResult::NoAccount;
        }
        // rippled PermissionedDomainSet::preclaim (PermissionedDomainSet.cpp:57-62): every
        // accepted credential's issuer must have an AccountRoot, else tecNO_ISSUER. This runs
        // ahead of the DomainID checks (missing → tecNO_ENTRY, not the owner → tecNO_PERMISSION,
        // :64-72), which do_apply below makes in that order.
        for cred in tx.fields.get("AcceptedCredentials").and_then(|v| v.as_array()).into_iter().flatten() {
            let Some(issuer) = cred["Credential"].get("Issuer").and_then(decode_account_id) else {
                return TxResult::Malformed; // rippled's preflight (credentials::checkArray) refuses it
            };
            if !sandbox.exists(&keylet::account_root_key(&issuer)) {
                return TxResult::NoIssuer;
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        // credentials::makeSorted orders by (issuer, credential type).
        let mut creds: Vec<serde_json::Value> = tx
            .fields
            .get("AcceptedCredentials")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        creds.sort_by_key(|c| {
            let inner = c.get("Credential").unwrap_or(c);
            (
                inner
                    .get("Issuer")
                    .and_then(|v| v.as_str())
                    .and_then(crate::tx::offer::decode20)
                    .unwrap_or([0u8; 20]),
                inner
                    .get("CredentialType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_uppercase(),
            )
        });
        let sorted = serde_json::Value::Array(creds);

        if let Some(domain_hex) = tx.fields.get("DomainID").and_then(|v| v.as_str()) {
            // Modify: replace the credential list on the existing domain.
            let Ok(kb) = hex::decode(domain_hex) else { return TxResult::Malformed };
            let Ok(karr) = <[u8; 32]>::try_from(kb.as_slice()) else {
                return TxResult::Malformed;
            };
            let key = xrpl_core::types::Hash256(karr);
            let Some(mut pd) = read_domain(sandbox, &key) else {
                // preclaim in rippled: missing domain (or another entry type) -> tecNO_ENTRY
                return TxResult::NoEntry;
            };
            let owner_ok = pd
                .get("Owner")
                .and_then(|v| v.as_str())
                .and_then(crate::tx::offer::decode20)
                .map(|o| o == tx.account)
                .unwrap_or(false);
            if !owner_ok {
                return TxResult::NoPermission;
            }
            pd["AcceptedCredentials"] = sorted;
            sandbox.write(key, serde_json::to_vec(&pd).unwrap_or_default());
            return TxResult::Success;
        }
        let seq = if tx.uses_ticket() { tx.ticket_seq.unwrap_or(0) } else { tx.sequence };
        let key = keylet::permissioned_domain_key(&tx.account, seq);
        // Finding 308 (#107074173 06F51E33BB43, r9avT7's first domain): the
        // object rippled files carries `Flags: 0` — `sle->setFieldU32(sfFlags,
        // 0)` is part of the create in PermissionedDomainSet::doApply, so the
        // serialized entry is 5 bytes longer than one without it (the
        // Oracle lesson of finding 293 again).
        let pd = serde_json::json!({
            "LedgerEntryType": "PermissionedDomain",
            "Flags": 0,
            "Owner": hex::encode(tx.account),
            "Sequence": seq,
            "AcceptedCredentials": sorted,
        });
        add_owned_object(sandbox, &tx.account, key, pd)
    }
}

/// `view.read(keylet::permissionedDomain(id))`: the PermissionedDomain at `domain`. The
/// keylet is typed ltPERMISSIONED_DOMAIN, so a DomainID naming any other entry (an owner
/// directory, whose Owner is its account, would pass for a domain that account owns)
/// reads as no domain at all.
pub(crate) fn read_domain(sandbox: &Sandbox, domain: &xrpl_core::types::Hash256) -> Option<serde_json::Value> {
    crate::tx::offer::json_at(sandbox, domain)
        .filter(|pd| pd.get("LedgerEntryType").and_then(|t| t.as_str()) == Some("PermissionedDomain"))
}

/// Finding 333 — `permissioned_dex::accountInDomain` (PermissionedDEXHelpers.
/// cpp:28-56): the domain's Owner is in it; anyone else needs, for one of the
/// domain's AcceptedCredentials, a Credential object keyed (account, Issuer,
/// CredentialType) that is lsfAccepted and not expired — `checkExpired` is
/// `parentCloseTime > Expiration`. A missing domain admits nobody.
pub(crate) fn account_in_domain(sandbox: &Sandbox, account: &[u8; 20], domain: &xrpl_core::types::Hash256) -> bool {
    let Some(pd) = read_domain(sandbox, domain) else { return false };
    if pd.get("Owner").and_then(|v| v.as_str()).and_then(crate::tx::offer::decode20) == Some(*account) {
        return true;
    }
    let now = sandbox.base().close_time() as u64;
    let Some(creds) = pd.get("AcceptedCredentials").and_then(|v| v.as_array()) else { return false };
    creds.iter().any(|c| {
        let inner = c.get("Credential").unwrap_or(c);
        let Some(issuer) = inner.get("Issuer").and_then(|v| v.as_str()).and_then(crate::tx::offer::decode20) else {
            return false;
        };
        let Some(ct) = inner.get("CredentialType").and_then(|v| v.as_str()).and_then(|h| hex::decode(h).ok()) else {
            return false;
        };
        let key = crate::tx::credential::credential_key(account, &issuer, &ct);
        let Some(cred) = crate::tx::offer::json_at(sandbox, &key) else { return false };
        if cred["Flags"].as_u64().unwrap_or(0) & 0x0001_0000 == 0 {
            return false; // not lsfAccepted
        }
        let exp = cred.get("Expiration").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        now <= exp
    })
}

/// The domain's Owner, when the PermissionedDomain object is in hand.
pub(crate) fn domain_owner(sandbox: &Sandbox, domain: &xrpl_core::types::Hash256) -> Option<[u8; 20]> {
    read_domain(sandbox, domain)?
        .get("Owner")
        .and_then(|v| v.as_str())
        .and_then(crate::tx::offer::decode20)
}

/// The subject's credential key for each entry of the domain's AcceptedCredentials.
fn domain_credential_keys(pd: &serde_json::Value, subject: &[u8; 20]) -> Vec<xrpl_core::types::Hash256> {
    let Some(creds) = pd.get("AcceptedCredentials").and_then(|v| v.as_array()) else { return Vec::new() };
    creds
        .iter()
        .filter_map(|c| {
            let inner = c.get("Credential").unwrap_or(c);
            let issuer = inner.get("Issuer").and_then(|v| v.as_str()).and_then(crate::tx::offer::decode20)?;
            let ct = inner.get("CredentialType").and_then(|v| v.as_str()).and_then(|h| hex::decode(h).ok())?;
            Some(crate::tx::credential::credential_key(subject, &issuer, &ct))
        })
        .collect()
}

/// rippled `credentials::validDomain` (CredentialHelpers.cpp:208) — the
/// fixCleanup3_4_0 preclaim form: tecOBJECT_NOT_FOUND without the domain;
/// for each listed credential type the subject's credential is read — an
/// expired one (`parentCloseTime > Expiration`) is noted, an accepted
/// unexpired one answers tesSUCCESS; else tecEXPIRED when an expired one was
/// seen, tecNO_AUTH otherwise. Callers map tecEXPIRED → pass (so do_apply can
/// delete) and tecNO_AUTH → tecNO_PERMISSION.
pub(crate) fn valid_domain(sandbox: &Sandbox, domain: &xrpl_core::types::Hash256, subject: &[u8; 20]) -> TxResult {
    let Some(pd) = read_domain(sandbox, domain) else { return TxResult::ObjectNotFound };
    let now = sandbox.base().close_time() as u64;
    let mut found_expired = false;
    for key in domain_credential_keys(&pd, subject) {
        let Some(cred) = crate::tx::offer::json_at(sandbox, &key) else { continue };
        let exp = cred.get("Expiration").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        if now > exp {
            found_expired = true;
            continue;
        }
        if cred["Flags"].as_u64().unwrap_or(0) & 0x0001_0000 != 0 {
            return TxResult::Success;
        }
    }
    if found_expired { TxResult::Expired } else { TxResult::NoAuth }
}

/// rippled `verifyValidDomain` (CredentialHelpers.cpp:335) — the
/// fixCleanup3_4_0 do_apply form on the mutable view: every EXPIRED credential
/// of the subject that the domain lists is deleted (they survive a tecEXPIRED
/// through `apply::settle_expired`, rippled's processPersistentChanges), then
/// any accepted survivor is tesSUCCESS, else tecEXPIRED when something was
/// deleted, else tecNO_PERMISSION.
pub(crate) fn verify_valid_domain(sandbox: &mut Sandbox, subject: &[u8; 20], domain: &xrpl_core::types::Hash256) -> TxResult {
    let Some(pd) = read_domain(sandbox, domain) else { return TxResult::ObjectNotFound };
    let now = sandbox.base().close_time() as u64;
    let keys = domain_credential_keys(&pd, subject);
    let mut found_expired = false;
    let mut survivors = Vec::new();
    for key in keys {
        let Some(cred) = crate::tx::offer::json_at(sandbox, &key) else { continue };
        let exp = cred.get("Expiration").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        if now > exp {
            crate::tx::credential::delete_credential_object(sandbox, &key);
            found_expired = true;
        } else {
            survivors.push(cred);
        }
    }
    if survivors.iter().any(|c| c["Flags"].as_u64().unwrap_or(0) & 0x0001_0000 != 0) {
        return TxResult::Success;
    }
    if found_expired { TxResult::Expired } else { TxResult::NoPermission }
}

/// rippled `isPseudoAccount` — an AccountRoot carrying a designator field
/// (sfAMMID / sfVaultID / sfLoanBrokerID); such an account cannot submit
/// transactions and only stores assets for the object that owns it.
/// Finding 356 — rippled `verifyDepositPreauth` (CredentialHelpers.cpp:419):
/// `cleanupExpiredCredentials` first — every CredentialIDs entry whose
/// Expiration is at or before the parent close time is DELETED and the
/// transaction is tecEXPIRED (the deletions stand: a tec keeps them) — then
/// `checkDepositPreauth`: a destination flagged lsfDepositAuth admits `src`
/// only when src == dst, a DepositPreauth(dst, src) object exists, or the
/// transaction's credentials name a DepositPreauth(dst, sorted (Issuer,
/// CredentialType)) object; otherwise tecNO_PERMISSION. EscrowFinish
/// (EscrowFinish.cpp:316) and PaymentChannelClaim
/// (PaymentChannelClaim.cpp:167) call it right after the destination is
/// known to exist; Payment keeps its own copy (it carries the base-reserve
/// XRP exception). EscrowFinish never asked (campaign 14, testnet
/// CFD60CB8BA7A: rLwpxA2x finishes rFSyfuyX's escrow into rfbxt9z4 under
/// DepositAuth without a preauth — testnet tecNO_PERMISSION, ours paid).
pub(crate) fn verify_deposit_preauth(
    sandbox: &mut Sandbox,
    tx: &TxFields,
    src: &[u8; 20],
    dst: &[u8; 20],
    dst_root: &serde_json::Value,
) -> TxResult {
    let cred_ids: Vec<xrpl_core::types::Hash256> = tx
        .fields
        .get("CredentialIDs")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .filter_map(|h| hex::decode(h).ok())
                .filter_map(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                .map(xrpl_core::types::Hash256)
                .collect()
        })
        .unwrap_or_default();
    if !cred_ids.is_empty() {
        let now = sandbox.base().close_time() as u64;
        let mut expired = false;
        for k in &cred_ids {
            let exp = crate::tx::offer::json_at(sandbox, k).and_then(|c| c.get("Expiration").and_then(|v| v.as_u64()));
            if exp.is_some_and(|e| now > e) {
                crate::tx::credential::delete_credential_object(sandbox, k);
                expired = true;
            }
        }
        if expired {
            return TxResult::Expired;
        }
    }
    if dst_root["Flags"].as_u64().unwrap_or(0) & 0x0100_0000 == 0 || src == dst {
        return TxResult::Success;
    }
    if sandbox.read(&keylet::deposit_preauth_key(dst, src)).is_some() {
        return TxResult::Success;
    }
    if cred_ids.is_empty() {
        return TxResult::NoPermission;
    }
    // `authorizedDepositPreauth`: the credentials' (Issuer, CredentialType)
    // pairs, sorted and unique, name the preauth object.
    let mut sorted: Vec<([u8; 20], Vec<u8>)> = Vec::new();
    for k in &cred_ids {
        let Some(c) = crate::tx::offer::json_at(sandbox, k) else { return TxResult::NoPermission };
        let (Some(issuer), Some(ct)) = (
            c.get("Issuer").and_then(|v| v.as_str()).and_then(crate::tx::offer::decode20),
            c.get("CredentialType").and_then(|v| v.as_str()).and_then(|h| hex::decode(h).ok()),
        ) else {
            return TxResult::NoPermission;
        };
        sorted.push((issuer, ct));
    }
    sorted.sort();
    sorted.dedup();
    if sandbox.read(&keylet::deposit_preauth_credentials_key(dst, &sorted)).is_none() {
        return TxResult::NoPermission;
    }
    TxResult::Success
}

/// One candidate of rippled `pseudoAccountAddress` (AccountRootHelpers.cpp:
/// 499-513): `ripesha(sha512Half(attempt, parentHash, pseudoOwnerKey))`, the
/// attempt a big-endian u16. Attempt 0 is mainnet-verified (AMM rNgZoYRTk…,
/// #105666951).
pub(crate) fn pseudo_account_candidate(
    parent_hash: &xrpl_core::types::Hash256,
    owner_key: &xrpl_core::types::Hash256,
    attempt: u16,
) -> [u8; 20] {
    let mut pre = [0u8; 66];
    pre[..2].copy_from_slice(&attempt.to_be_bytes());
    pre[2..34].copy_from_slice(&parent_hash.0);
    pre[34..66].copy_from_slice(&owner_key.0);
    let seed = crate::shamap::hash::sha512_half(&pre);
    xrpl_core::crypto::signing::public_key_to_account_id(&seed.0)
}

/// rippled `pseudoAccountAddress` (AccountRootHelpers.cpp:499-513): the first
/// of `kMaxAccountAttempts` = 256 candidates that has no AccountRoot; None
/// (rippled's zero account) when every one is taken. An address is only a
/// hash of the parent ledger and the owner object's key, so anyone who has
/// seen the parent close can fund a candidate ahead of the transaction.
pub(crate) fn pseudo_account_address(sandbox: &Sandbox, owner_key: &xrpl_core::types::Hash256) -> Option<[u8; 20]> {
    const MAX_ACCOUNT_ATTEMPTS: u16 = 256;
    let parent = sandbox.base().header.parent_hash;
    (0..MAX_ACCOUNT_ATTEMPTS)
        .map(|attempt| pseudo_account_candidate(&parent, owner_key, attempt))
        .find(|id| !sandbox.exists(&keylet::account_root_key(id)))
}

/// The three pseudo-account designator fields — the AccountRoot fields
/// flagged `SField::kSmdPseudoAccount` (sfields.macro:186, :206, :209;
/// `getPseudoAccountFields`, AccountRootHelpers.cpp:521-546) — and so the
/// three kinds of object that own a pseudo-account.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PseudoOwner {
    /// `sfAMMID`: an AMM pool.
    Amm,
    /// `sfVaultID`: a Vault (VaultCreate.cpp:197).
    Vault,
    /// `sfLoanBrokerID`: a LoanBroker (LoanBrokerSet.cpp:261).
    LoanBroker,
    /// One of AlphaNet's own (`tx::alphanet`), by its field's name.
    Own(&'static str),
}

impl PseudoOwner {
    /// The designator field's JSON name.
    pub const fn field_name(self) -> &'static str {
        match self {
            PseudoOwner::Amm => "AMMID",
            PseudoOwner::Vault => "VaultID",
            PseudoOwner::LoanBroker => "LoanBrokerID",
            PseudoOwner::Own(name) => name,
        }
    }
}

/// rippled `createPseudoAccount(view, pseudoOwnerKey, ownerField)`
/// (AccountRootHelpers.cpp:556-599): the AccountRoot of the object at
/// `owner_key`, written at the first free of the 256 candidate addresses
/// (`pseudoAccountAddress`, :499-513) — tecDUPLICATE when none is free
/// (:563-567). The root (:575-596): a zero XRP balance; Sequence 0 once
/// SingleAssetVault or LendingProtocol is enabled, the sequence of the
/// ledger being built before (:581-589); lsfDisableMaster | lsfDefaultRipple
/// | lsfDepositAuth; and `owner_field` holding the owner object's key.
/// Returns the new account's id; the caller links and funds it.
pub(crate) fn create_pseudo_account(
    sandbox: &mut Sandbox,
    owner_key: &xrpl_core::types::Hash256,
    owner_field: PseudoOwner,
) -> Result<[u8; 20], TxResult> {
    const LSF_DISABLE_MASTER: u64 = 0x0010_0000;
    const LSF_DEFAULT_RIPPLE: u64 = 0x0080_0000;
    const LSF_DEPOSIT_AUTH: u64 = 0x0100_0000;
    let Some(account) = pseudo_account_address(sandbox, owner_key) else {
        return Err(TxResult::Duplicate);
    };
    let sequence =
        if crate::ledger::amendments::pseudo_account_sequence_is_zero(sandbox) { 0 } else { sandbox.base().header.sequence + 1 };
    let mut root = serde_json::json!({
        "LedgerEntryType": "AccountRoot",
        "Account": hex::encode(account),
        "Balance": "0",
        "Sequence": sequence,
        "OwnerCount": 0,
        "Flags": LSF_DISABLE_MASTER | LSF_DEFAULT_RIPPLE | LSF_DEPOSIT_AUTH,
    });
    root[owner_field.field_name()] = serde_json::Value::String(hex::encode_upper(owner_key.0));
    sandbox.write(keylet::account_root_key(&account), serde_json::to_vec(&root).unwrap_or_default());
    Ok(account)
}

pub(crate) fn is_pseudo_account(sandbox: &Sandbox, account: &[u8; 20]) -> bool {
    crate::tx::offer::json_at(sandbox, &keylet::account_root_key(account)).is_some_and(|a| is_pseudo_root(&a))
}

/// `getPseudoAccountFields()`: the AccountRoot fields flagged `kSmdPseudoAccount` in the main network's rippled.
pub(crate) const PSEUDO_FIELDS: [&str; 3] = ["AMMID", "VaultID", "LoanBrokerID"];
/// Those that only AlphaNet's build has: no account of another network can carry one.
pub(crate) const ALPHANET_PSEUDO_FIELDS: [&str; 5] = ["LoanID", "ContractID", "OptionPairID", "VaultManagerID", "PerpExchangeID"];

/// `isPseudoAccount(sle)`, of an account's root.
pub(crate) fn is_pseudo_root(root: &serde_json::Value) -> bool {
    PSEUDO_FIELDS.iter().chain(&ALPHANET_PSEUDO_FIELDS).any(|f| root.get(*f).is_some())
}

pub struct PermissionedDomainDeleteTransactor;

impl Transactor for PermissionedDomainDeleteTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "PermissionedDomainDelete" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("DomainID").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        if !sandbox.exists(&keylet::account_root_key(&tx.account)) {
            return TxResult::NoAccount;
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let Some(kb) = tx
            .fields
            .get("DomainID")
            .and_then(|v| v.as_str())
            .and_then(|s| hex::decode(s).ok())
        else {
            return TxResult::Malformed;
        };
        let Ok(karr) = <[u8; 32]>::try_from(kb.as_slice()) else { return TxResult::Malformed };
        let key = xrpl_core::types::Hash256(karr);
        let Some(pd) = read_domain(sandbox, &key) else {
            return TxResult::NoEntry;
        };
        let owner_ok = pd
            .get("Owner")
            .and_then(|v| v.as_str())
            .and_then(crate::tx::offer::decode20)
            .map(|o| o == tx.account)
            .unwrap_or(false);
        if !owner_ok {
            return TxResult::NoPermission;
        }
        delete_owned_object(sandbox, &tx.account, key)
    }


}

/// fixCleanup3_3_0 — DepositPreauth.cpp:110-114: a pseudo-account cannot be
/// preauthorized — tecPSEUDO_ACCOUNT, after tecNO_TARGET and before
/// tecDUPLICATE.
#[cfg(test)]
mod pseudo_preauth_tests {
    use super::*;
    use crate::ledger::amendments as am;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::state::LedgerState;
    use xrpl_core::types::Hash256;

    #[test]
    fn fixcleanup330_refuses_to_preauthorize_a_pseudo_account() {
        let owner = [0x01u8; 20];
        let plain = [0x02u8; 20];
        let pseudos = [([0x41u8; 20], "AMMID"), ([0x42u8; 20], "VaultID"), ([0x43u8; 20], "LoanBrokerID")];
        let build = |amendments: &[&str]| {
            let mut state = LedgerState::new_unverified(LedgerHeader {
                sequence: 100, total_coins: 100_000_000_000_000_000,
                parent_hash: Hash256([0; 32]), transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
                parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
            });
            let mut put = |id: [u8; 20], designator: Option<&str>| {
                let mut a = serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": "50000000",
                    "Sequence": 1, "OwnerCount": 0, "Flags": 0,
                });
                if let Some(f) = designator {
                    a[f] = serde_json::json!("AB".repeat(32));
                }
                state.state_map.insert(keylet::account_root_key(&id), serde_json::to_vec(&a).unwrap()).unwrap();
            };
            put(owner, None);
            put(plain, None);
            for (id, f) in pseudos {
                put(id, Some(f));
            }
            let amend = serde_json::json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": amendments});
            state.state_map.insert(keylet::amendments_key(), serde_json::to_vec(&amend).unwrap()).unwrap();
            state
        };
        let verdict = |state: &LedgerState, authorize: [u8; 20]| {
            let tx = TxFields {
                account: owner, tx_type: "DepositPreauth".to_string(), fee: 12, sequence: 1, ticket_seq: None,
                last_ledger_seq: None, fields: serde_json::json!({"Authorize": hex::encode(authorize)}), inner_batch: false,
            };
            DepositPreauthTransactor.preclaim(&tx, &Sandbox::new(state))
        };
        let before = build(&[]);
        let after = build(&[am::FIX_CLEANUP_3_3_0]);
        for (id, f) in pseudos {
            assert_eq!(verdict(&before, id), TxResult::Success, "before the amendment {f}");
            assert_eq!(verdict(&after, id), TxResult::TecPseudoAccount, "{f}");
        }
        assert_eq!(verdict(&after, plain), TxResult::Success, "an ordinary account");
        assert_eq!(verdict(&after, [0x99u8; 20]), TxResult::NoTarget, "a missing account is judged first");
        // The pseudo-account test comes before the duplicate one (:110-119).
        let mut dup = after.clone();
        let amm = pseudos[0].0;
        dup.state_map.insert(keylet::deposit_preauth_key(&owner, &amm), b"{}".to_vec()).unwrap();
        assert_eq!(verdict(&dup, amm), TxResult::TecPseudoAccount);
        dup.state_map.insert(keylet::deposit_preauth_key(&owner, &plain), b"{}".to_vec()).unwrap();
        assert_eq!(verdict(&dup, plain), TxResult::Duplicate);
    }
}

/// rippled `createPseudoAccount(view, pseudoOwnerKey, ownerField)`
/// (AccountRootHelpers.cpp:556-599) for the two new owners — a Vault
/// (`sfVaultID`, VaultCreate.cpp:197) and a LoanBroker (`sfLoanBrokerID`,
/// LoanBrokerSet.cpp:261). AMMCreate's use of it is covered where it always
/// was (`tx::amm`).
#[cfg(test)]
mod create_pseudo_account_tests {
    use super::*;
    use crate::ledger::amendments as am;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::keylet::vault_devnet_fixture::object;
    use crate::ledger::state::LedgerState;
    use serde_json::json;
    use xrpl_core::types::Hash256;

    const PARENT: Hash256 = Hash256([0x5A; 32]);
    const OWNER_KEY: Hash256 = Hash256([0x84; 32]);

    fn state(amendments: &[&str]) -> LedgerState {
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: 100, total_coins: 100_000_000_000_000_000,
            parent_hash: PARENT, transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
            parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
        });
        let amend = json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": amendments});
        state.state_map.insert(keylet::amendments_key(), serde_json::to_vec(&amend).unwrap()).unwrap();
        state
    }

    fn occupy(state: &mut LedgerState, attempt: u16) -> [u8; 20] {
        let id = pseudo_account_candidate(&PARENT, &OWNER_KEY, attempt);
        let root = json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": "1000000", "Sequence": 77, "OwnerCount": 0, "Flags": 0});
        state.state_map.insert(keylet::account_root_key(&id), serde_json::to_vec(&root).unwrap()).unwrap();
        id
    }

    /// The root rippled builds (:575-596): the account, a zero XRP balance,
    /// Sequence 0 once SingleAssetVault or LendingProtocol is enabled (the
    /// sequence of the ledger being built before), lsfDisableMaster |
    /// lsfDefaultRipple | lsfDepositAuth, and the owner field holding the
    /// owner object's key. OwnerCount is a required field of an AccountRoot
    /// and so present at zero.
    #[test]
    fn the_root_is_rippleds_for_each_owner_field() {
        for (field, amendments, sequence) in [
            (PseudoOwner::Vault, vec![am::SINGLE_ASSET_VAULT], 0),
            (PseudoOwner::LoanBroker, vec![am::SINGLE_ASSET_VAULT, am::LENDING_PROTOCOL], 0),
            (PseudoOwner::LoanBroker, vec![am::LENDING_PROTOCOL], 0),
            (PseudoOwner::Amm, vec![am::SINGLE_ASSET_VAULT], 0),
            (PseudoOwner::Amm, vec![], 101),
        ] {
            let st = state(&amendments);
            let mut sb = Sandbox::new(&st);
            let id = create_pseudo_account(&mut sb, &OWNER_KEY, field).expect("created");
            assert_eq!(id, pseudo_account_candidate(&PARENT, &OWNER_KEY, 0));
            let root = crate::tx::offer::json_at(&sb, &keylet::account_root_key(&id)).unwrap();
            assert_eq!(root, json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": "0", "Sequence": sequence,
                "OwnerCount": 0, "Flags": 0x0190_0000u64, field.field_name(): hex::encode_upper(OWNER_KEY.0),
            }), "{field:?}");
            assert!(is_pseudo_account(&sb, &id));
        }
        assert_eq!(
            [PseudoOwner::Amm.field_name(), PseudoOwner::Vault.field_name(), PseudoOwner::LoanBroker.field_name()],
            ["AMMID", "VaultID", "LoanBrokerID"]
        );
    }

    /// :563-567 — the first of the 256 candidate addresses with no
    /// AccountRoot; tecDUPLICATE when every one is taken, and nothing is
    /// written.
    #[test]
    fn the_address_is_the_first_free_candidate_or_tec_duplicate() {
        let mut st = state(&[am::SINGLE_ASSET_VAULT]);
        let squatter = occupy(&mut st, 0);
        occupy(&mut st, 1);
        let mut sb = Sandbox::new(&st);
        let id = create_pseudo_account(&mut sb, &OWNER_KEY, PseudoOwner::Vault).expect("created");
        assert_eq!(id, pseudo_account_candidate(&PARENT, &OWNER_KEY, 2));
        let kept = crate::tx::offer::json_at(&sb, &keylet::account_root_key(&squatter)).unwrap();
        assert!(kept.get("VaultID").is_none() && kept["Sequence"] == 77, "{kept}");

        for i in 2..256 {
            occupy(&mut st, i);
        }
        let mut sb = Sandbox::new(&st);
        assert_eq!(create_pseudo_account(&mut sb, &OWNER_KEY, PseudoOwner::Vault), Err(TxResult::Duplicate));
        assert_eq!(sb.modification_count(), 0);
    }

    /// The real pseudo-accounts on devnet (ledger 7131244) carry exactly the
    /// fields this writes — plus the stamp, and a balance and owner count
    /// that have moved since: Sequence 0, Flags 0x01900000, and the owner
    /// field holding the Vault's / LoanBroker's index.
    #[test]
    fn devnet_pseudo_accounts_have_this_shape() {
        for (name, owner, field) in [
            ("vault_pseudo_xrp", "vault_xrp", PseudoOwner::Vault),
            ("vault_pseudo_usd", "vault_usd_closed_ended", PseudoOwner::Vault),
            ("loan_broker_pseudo_usd", "loan_broker_usd", PseudoOwner::LoanBroker),
        ] {
            let (theirs, _) = object(name);
            let (owner, _) = object(owner);
            let owner_key = Hash256(hex::decode(owner["index"].as_str().unwrap()).unwrap().try_into().unwrap());
            let st = state(&[am::SINGLE_ASSET_VAULT, am::LENDING_PROTOCOL]);
            let mut sb = Sandbox::new(&st);
            let id = create_pseudo_account(&mut sb, &owner_key, field).unwrap();
            let ours = crate::tx::offer::json_at(&sb, &keylet::account_root_key(&id)).unwrap();
            let mut names: Vec<&str> = theirs.as_object().unwrap().keys().map(String::as_str).collect();
            names.retain(|k| !["index", "PreviousTxnID", "PreviousTxnLgrSeq"].contains(k));
            let mut our_names: Vec<&str> = ours.as_object().unwrap().keys().map(String::as_str).collect();
            names.sort_unstable();
            our_names.sort_unstable();
            assert_eq!(our_names, names, "{name}");
            for same in ["Flags", "Sequence", "LedgerEntryType", field.field_name()] {
                assert_eq!(ours[same], theirs[same], "{name}.{same}");
            }
        }
    }
}
