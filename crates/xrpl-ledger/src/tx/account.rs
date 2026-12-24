//! AccountSet and AccountDelete transactions.
//!
//! AccountSet: modify account flags, domain, transfer rate, etc.
//! AccountDelete: remove an account (requires OwnerCount=0, high fee).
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

/// AccountSet transactor.
/// rippled `dirIsEmpty(view, keylet::ownerDir(id))`: no root page, or a
/// root with no entries and no next page.
fn owner_dir_is_empty(sandbox: &Sandbox, id: &[u8; 20]) -> bool {
    let Some(root) = crate::tx::offer::json_at(sandbox, &keylet::owner_dir_key(id)) else { return true };
    let entries = root.get("Indexes").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty());
    let next = root
        .get("IndexNext")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|x| u64::from_str_radix(x, 16).ok())))
        .unwrap_or(0);
    !entries && next == 0
}

pub struct AccountSetTransactor;

impl Transactor for AccountSetTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "AccountSet" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        // Finding 314 (fuzz setflag:10 on 107060755 3BF114A758BD): SetAccount
        // preflight — asfAuthorizedNFTokenMinter must come with NFTokenMinter,
        // and clearing it must not (SetAccount.cpp:176-224). Finding 364
        // (campaign 15 G-25, testnet 29318A81B45B): that is ALL preflight
        // says — NFTokenMinter without SetFlag 10 lands tesSUCCESS and the
        // field is simply ignored (doApply writes it only under SetFlag 10).
        let set_flag = tx.fields.get("SetFlag").and_then(|f| f.as_u64());
        let clear_flag = tx.fields.get("ClearFlag").and_then(|f| f.as_u64());
        let has_minter = tx.fields.get("NFTokenMinter").is_some();
        if set_flag == Some(10) && !has_minter {
            return TxResult::Malformed;
        }
        if clear_flag == Some(10) && has_minter {
            return TxResult::Malformed;
        }
        // Finding 321 (testnet 20864013 fuzz transferrate:overmax): a
        // TransferRate below QUALITY_ONE (unless 0, which clears) or above
        // 2 × QUALITY_ONE is temBAD_TRANSFER_RATE (SetAccount.cpp:128-140).
        if let Some(r) = tx.fields.get("TransferRate").and_then(|v| v.as_u64()) {
            if (r != 0 && r < 1_000_000_000) || r > 2_000_000_000 {
                return TxResult::BadTransferRate;
            }
        }
        TxResult::Success
    }

    /// fixCleanup3_5_0 (B-N3, ae2c8c62c, AccountSet.cpp:143-155 at tag 3.5.0):
    /// a non-empty `MessageKey` that is a weak Ed25519 key is temMALFORMED.
    /// rippled checks it after TransferRate / TickSize and before the
    /// NFTokenMinter rules; every check of ours that can fail with it is
    /// either earlier (temBAD_TRANSFER_RATE) or the same code (the minter
    /// rules' temMALFORMED), so it can follow ours.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        let basic = self.preflight(tx);
        if !basic.is_success() {
            return basic;
        }
        if crate::ledger::amendments::fix_cleanup_3_5_0(rules) {
            let mk = tx.fields.get("MessageKey").and_then(|v| v.as_str()).and_then(|h| hex::decode(h).ok());
            if mk.is_some_and(|k| crate::ledger::preflight::is_weak_ed25519_key(&k)) {
                return TxResult::Malformed;
            }
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        let Some(acct) = crate::tx::offer::json_at(sandbox, &acct_key) else {
            return TxResult::NoAccount;
        };
        // AccountSet::preclaim (AccountSet.cpp:168-221), in its order.
        // Finding 363 (campaign 15 R-16 / R-19 / E-6, testnet B2729B55BFFF,
        // B6030DD7D279, 3FD3C715789B): the RequireAuth and clawback owner
        // tests lived in do_apply, AFTER the master-key tests, and the clawback
        // one was skipped when the flag was already on. rippled judges all
        // three here, before doApply ever looks at the signature:
        //   1. RequireAuth (tf or asf) not yet set and the owner directory is
        //      not empty → tecOWNERS;
        //   2. SetFlag 16: NoFreeze set → tecNO_PERMISSION, else a non-empty
        //      owner directory → tecOWNERS — whether or not clawback is
        //      already on (F86's gate, #106703565 9709366F);
        //   3. SetFlag 6 with clawback on → tecNO_PERMISSION (F323).
        const LSF_REQUIRE_AUTH: u64 = 0x0004_0000;
        const LSF_NO_FREEZE: u64 = 0x0020_0000;
        const LSF_CLAWBACK: u64 = 0x8000_0000;
        const TF_REQUIRE_AUTH: u64 = 0x0004_0000;
        let flags_in = acct["Flags"].as_u64().unwrap_or(0);
        let set_flag = tx.fields.get("SetFlag").and_then(|f| f.as_u64());
        let tf = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        let set_require_auth = tf & TF_REQUIRE_AUTH != 0 || set_flag == Some(2);
        if set_require_auth && flags_in & LSF_REQUIRE_AUTH == 0 && !owner_dir_is_empty(sandbox, &tx.account) {
            return TxResult::Owners;
        }
        if set_flag == Some(16) {
            if flags_in & LSF_NO_FREEZE != 0 {
                return TxResult::NoPermission;
            }
            if !owner_dir_is_empty(sandbox, &tx.account) {
                return TxResult::Owners;
            }
        } else if set_flag == Some(6) && flags_in & LSF_CLAWBACK != 0 {
            return TxResult::NoPermission;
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
        // Finding 314 (fuzz setflag:4 on 107060755 3BF114A758BD): disabling
        // the master key, or setting NoFreeze while the master is enabled,
        // needs the transaction signed WITH the master key — `sigWithMaster`
        // is the SigningPubKey deriving to the account (SetAccount.cpp
        // :397-411, :441-447) — and DisableMaster needs an alternative key.
        {
            let flags_in = acct["Flags"].as_u64().unwrap_or(0);
            const LSF_DISABLE_MASTER: u64 = 0x0010_0000;
            let set_flag = tx.fields.get("SetFlag").and_then(|f| f.as_u64());
            let sig_with_master = tx
                .fields
                .get("SigningPubKey")
                .and_then(|v| v.as_str())
                .and_then(|h| hex::decode(h).ok())
                .filter(|pk| pk.len() == 33)
                .map(|pk| xrpl_core::crypto::signing::public_key_to_account_id(&pk) == tx.account)
                .unwrap_or(false);
            if set_flag == Some(4) && flags_in & LSF_DISABLE_MASTER == 0 {
                if !sig_with_master {
                    return TxResult::NeedMasterKey;
                }
                if acct.get("RegularKey").is_none()
                    && !sandbox.exists(&keylet::signers_key(&tx.account))
                {
                    return TxResult::NoAlternativeKey;
                }
            }
            if set_flag == Some(6) && !sig_with_master && flags_in & LSF_DISABLE_MASTER == 0 {
                return TxResult::NeedMasterKey;
            }
        }

        // asf → lsf per rippled SetAccount: the asf NUMBERS are not bit
        // positions. #106455275 56049FD1 (SetFlag 13, DisallowIncomingCheck):
        // mainnet stamps lsf 0x08000000 where the old `1 << 13` wrote 0x2000
        // — invisible to every per-tx leg (mut compare is (key,kind), flags
        // compared nowhere) and dormant for 240 replay ledgers because
        // flag-setting AccountSets are rare. Constants verbatim from
        // LedgerFormats.h:128-142 / TxFlags asf table :408-425. asf 5 and 10
        // manage FIELD PRESENCE, not bits; unmapped values under 32 are
        // rippled's silent no-op, not an error.
        fn asf_lsf(flag: u64) -> Option<u64> {
            Some(match flag {
                1 => 0x0002_0000,  // asfRequireDest → lsfRequireDestTag
                2 => 0x0004_0000,  // asfRequireAuth
                3 => 0x0008_0000,  // asfDisallowXRP
                4 => 0x0010_0000,  // asfDisableMaster
                6 => 0x0020_0000,  // asfNoFreeze
                7 => 0x0040_0000,  // asfGlobalFreeze
                8 => 0x0080_0000,  // asfDefaultRipple
                9 => 0x0100_0000,  // asfDepositAuth
                12 => 0x0400_0000, // asfDisallowIncomingNFTokenOffer
                13 => 0x0800_0000, // asfDisallowIncomingCheck
                14 => 0x1000_0000, // asfDisallowIncomingPayChan
                15 => 0x2000_0000, // asfDisallowIncomingTrustline
                16 => 0x8000_0000, // asfAllowTrustLineClawback
                17 => 0x4000_0000, // asfAllowTrustLineLocking
                _ => return None,  // 5 AccountTxnID, 10 NFTokenMinter, 11 reserved
            })
        }

        // Apply SetFlag
        // Finding 361 (campaign 15 A-31 / A-32, testnet 243548C0FC8C
        // SetFlag 32, A43E9649A176 ClearFlag 99): rippled has no range check —
        // an asf value it does not know is a silent no-op (fee and sequence
        // only). The `>= 32 → temMALFORMED` rule had no specimen behind it.
        if let Some(flag) = tx.fields.get("SetFlag").and_then(|f| f.as_u64()) {
            if let Some(bit) = asf_lsf(flag) {
                let current = acct["Flags"].as_u64().unwrap_or(0);
                acct["Flags"] = serde_json::Value::Number((current | bit).into());
            } else if flag == 5 && acct.get("AccountTxnID").is_none() {
                // asfAccountTxnID: make the field present (zero hash);
                // apply_common then rewrites it with each tx hash.
                acct["AccountTxnID"] =
                    serde_json::Value::String("0".repeat(64));
            } else if flag == 10 {
                // asfAuthorizedNFTokenMinter: the minter comes with the tx.
                if let Some(m) = tx.fields.get("NFTokenMinter") {
                    acct["NFTokenMinter"] = m.clone();
                }
            }
        }

        // Apply ClearFlag. Finding 320 (testnet 20863982 fuzz clearflag:16):
        // asfAllowTrustLineClawback has no clear branch in SetAccount — the
        // flag is permanent, and clearing it is a no-op.
        if let Some(flag) = tx.fields.get("ClearFlag").and_then(|f| f.as_u64()).filter(|f| *f != 16) {
            // Finding 355 (testnet campaign 12, #20938476 2202F8FD): an issuer
            // that set NoFreeze cannot clear GlobalFreeze — SetAccount.cpp:
            // 367-375 applies the clear only when lsfNoFreeze is off (and the
            // same tx is not also setting it); NoFreeze itself has no clear
            // branch at all (:346-358, permanent like clawback). Both were
            // plain bit clears here.
            let set_flag_now = tx.fields.get("SetFlag").and_then(|f| f.as_u64());
            let current = acct["Flags"].as_u64().unwrap_or(0);
            let ignored = flag == 6 || (flag == 7 && (set_flag_now == Some(7) || current & 0x0020_0000 != 0));
            if ignored {
                // rippled's silent no-op.
            } else if let Some(bit) = asf_lsf(flag) {
                acct["Flags"] = serde_json::Value::Number((current & !bit).into());
            } else if flag == 5 {
                if let Some(o) = acct.as_object_mut() {
                    o.remove("AccountTxnID");
                }
            } else if flag == 10 {
                if let Some(o) = acct.as_object_mut() {
                    o.remove("NFTokenMinter");
                }
            }
        }

        // Apply optional fields
        // The transaction-level tf* flags are the OLD spelling of the same
        // switches and rippled honours both: `bSetRequireDest = (uTxFlags &
        // tfRequireDestTag) || uSetFlag == asfRequireDest` and so on for
        // RequireAuth and DisallowXRP, with tfOptionalDestTag / tfOptionalAuth
        // / tfAllowXRP as the clears (SetAccount.cpp:326-336, applied
        // :45-84). We only read SetFlag/ClearFlag. #106698282 95AFC9A9
        // (finding 65): `SetFlag: 8, Flags: 0x100000` (tfDisallowXRP) on a
        // fresh issuer lands Flags 0x880000 on mainnet — DefaultRipple AND
        // DisallowXRP — and 0x800000 here.
        {
            const TF_REQUIRE_DEST_TAG: u64 = 0x0001_0000;
            const TF_OPTIONAL_DEST_TAG: u64 = 0x0002_0000;
            const TF_REQUIRE_AUTH: u64 = 0x0004_0000;
            const TF_OPTIONAL_AUTH: u64 = 0x0008_0000;
            const TF_DISALLOW_XRP: u64 = 0x0010_0000;
            const TF_ALLOW_XRP: u64 = 0x0020_0000;
            let tf = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
            let mut flags = acct["Flags"].as_u64().unwrap_or(0);
            // RequireAuth can only be switched ON while the account owns
            // nothing (tecOWNERS, SetAccount.cpp preclaim). `flags_in` is
            // the pre-tx word — the SetFlag path above may already have
            // set the bit, so judge on the transaction's intent.
            // The RequireAuth / clawback owner gates (F86) are preclaim's now
            // (Finding 363).
            for (set_bit, clear_bit, lsf) in [
                (TF_REQUIRE_DEST_TAG, TF_OPTIONAL_DEST_TAG, 0x0002_0000u64),
                (TF_REQUIRE_AUTH, TF_OPTIONAL_AUTH, 0x0004_0000u64),
                (TF_DISALLOW_XRP, TF_ALLOW_XRP, 0x0008_0000u64),
            ] {
                if tf & set_bit != 0 {
                    flags |= lsf;
                }
                if tf & clear_bit != 0 {
                    flags &= !lsf;
                }
            }
            acct["Flags"] = serde_json::Value::Number(flags.into());
        }
        // F70 — AN EMPTY OR ZERO VALUE CLEARS THE FIELD (SetAccount.cpp:500-590).
        // rippled never files the sentinel: an empty Domain/MessageKey blob, a
        // zero EmailHash/WalletLocator, a TransferRate of 0 or QUALITY_ONE and
        // a TickSize of 0 or Quality::maxTickSize (16) all `makeFieldAbsent`.
        // We copied the tx value across, so a clear wrote an empty VL field.
        //
        // #106699631 D842A3B1: `Domain: ""` with SetFlag 15 — mainnet's root
        // is 87 bytes, ours carried a `7700` (empty Domain) at 89.
        let mut clear = |acct: &mut serde_json::Value, field: &str| {
            if let Some(o) = acct.as_object_mut() {
                o.remove(field);
            }
        };
        for field in ["Domain", "MessageKey"] {
            if let Some(val) = tx.fields.get(field) {
                if val.as_str().is_none_or(|v| v.is_empty()) {
                    clear(&mut acct, field);
                } else {
                    acct[field] = val.clone();
                }
            }
        }
        for field in ["EmailHash", "WalletLocator"] {
            if let Some(val) = tx.fields.get(field) {
                if val.as_str().is_none_or(|v| v.bytes().all(|b| b == b'0')) {
                    clear(&mut acct, field);
                } else {
                    acct[field] = val.clone();
                }
            }
        }
        if let Some(val) = tx.fields.get("TransferRate") {
            match val.as_u64() {
                Some(r) if r != 0 && r != 1_000_000_000 => acct["TransferRate"] = val.clone(),
                _ => clear(&mut acct, "TransferRate"),
            }
        }
        if let Some(val) = tx.fields.get("TickSize") {
            match val.as_u64() {
                // Finding 317 (fuzz ticksize:15/16 on 107009438): Quality::maxTickSize
                // is 16, not 15 — 15 is STORED, 16 (and 0) clears the field.
                Some(t) if t != 0 && t != 16 => acct["TickSize"] = val.clone(),
                _ => clear(&mut acct, "TickSize"),
            }
        }

        sandbox.write(acct_key, serde_json::to_vec(&acct).unwrap());
        TxResult::Success
    }
}

/// `kMaxDeletableDirEntries` (Protocol.h:74 at 3.4.1, :78 at 3.5.0): the most deletable owner-directory entries an
/// AccountDelete removes; one more is tefTOO_BIG in preclaim.
pub const MAX_DELETABLE_DIR_ENTRIES: usize = 1000;

/// AccountDelete transactor.
pub struct AccountDeleteTransactor;

/// `checkAccountDeletable`: whether an account may go: no token of its own out, `delta` ledgers old, and nothing in its directory that
/// somebody relies on. A contract's account may at once (`deletePreclaim`, AlphaNet).
pub(crate) fn nothing_owed(sandbox: &Sandbox, account: &[u8; 20], acct: &serde_json::Value, delta: u32, to: Option<&[u8; 20]>) -> TxResult {
    // AccountDelete.cpp:256-303, in rippled's order and all BEFORE the
    // directory walk (an NFT-holding or too-young account answers here
    // even when its directory also holds obligations):
    //   (*sle)[~sfMintedNFTokens] != (*sle)[~sfBurnedNFTokens]  → tecHAS_OBLIGATIONS
    //   any NFTokenPage in [nftokenPageMin, nftokenPageMax]      → tecHAS_OBLIGATIONS
    //   Sequence + 255 > view.seq()                              → tecTOO_SOON
    //   FirstNFTokenSequence + MintedNFTokens + 255 > view.seq() → tecTOO_SOON
    // Finding 222 (#106605216 8A58D560B941): rfbtMnEG holds 15 NFTokenPages
    // — not owner-directory entries, so the walk below saw nothing and we
    // deleted an account mainnet keeps (tecHAS_OBLIGATIONS). The optionals
    // compare as rippled's std::optional does: absent == absent, absent !=
    // present.
    let minted = acct.get("MintedNFTokens").and_then(|v| v.as_u64());
    let burned = acct.get("BurnedNFTokens").and_then(|v| v.as_u64());
    if minted != burned {
        return TxResult::HasObligations;
    }
    // NFTokenUtils keeps an owner's LAST page at nftokenPageMax for as
    // long as any page exists, so that one key answers "owns any NFT".
    let mut page_max = keylet::nftoken_page_key(account);
    page_max.0[20..32].fill(0xFF);
    if sandbox.exists(&page_max) {
        return TxResult::HasObligations;
    }
    // An account somebody pays for leaves its XRP to them, and one that pays for others stays (AlphaNet, `Sponsor`).
    let sponsor = crate::tx::sponsor::of_entry(acct, "Sponsor");
    // A leased account's leaves it to who acts for that account of the ledger's own.
    let sponsor = sponsor.map(|by| crate::tx::alphanet::lease::acting(sandbox, &by).unwrap_or(by));
    if to.is_some_and(|to| sponsor.is_some_and(|by| by != *to)) {
        return TxResult::Own("tecNO_SPONSOR_PERMISSION");
    }
    // So does one whose manifest is in the ledger (AlphaNet, `OnChainManifests`).
    if acct.get("SponsoringOwnerCount").is_some() || acct.get("SponsoringAccountCount").is_some() || acct.get("ManifestID").is_some() {
        return TxResult::HasObligations;
    }
    let acct_seq = acct["Sequence"].as_u64().unwrap_or(0) as u32;
    let view_seq = sandbox.base().header.sequence.saturating_add(1);
    if acct_seq.saturating_add(delta) > view_seq {
        return TxResult::TooSoon;
    }
    let first_nft_seq = acct.get("FirstNFTokenSequence").and_then(|v| v.as_u64()).unwrap_or(0);
    if first_nft_seq.saturating_add(minted.unwrap_or(0)).saturating_add(u64::from(delta)) > u64::from(view_seq) {
        return TxResult::TooSoon;
    }

    // OwnerCount ZERO IS NOT THE SAME AS OWNING NOTHING — and owning
    // SOMETHING is not the same as an obligation. rippled has NO
    // OwnerCount rule here at all: the directory walk below decides, and
    // an obligation answers tecHAS_OBLIGATIONS whatever the count says.
    // #106066467 248BF6E3: rhokiAcW holds obligations at a nonzero count;
    // mainnet says HAS_OBLIGATIONS, the old count-first gate said
    // NO_PERMISSION — right refusal, wrong code, from a rule rippled
    // never had. The count-gate survives only BELOW the walk, as the
    // stand-in for the doApply deleter we don't model yet (rippled
    // deletes an all-deletable directory along with the account).
    //
    // rippled
    // walks the owner DIRECTORY and refuses on any entry whose type has no
    // `nonObligationDeleter` (AccountDelete.cpp):
    //     if (dirIsEmpty(ctx.view, ownerDirKeylet)) return tesSUCCESS;
    //     do {
    //         auto sleItem = ctx.view.read(keylet::child(dirEntry));
    //         if (nonObligationDeleter(nodeType) == nullptr)
    //             return tecHAS_OBLIGATIONS;
    //     } while (cdirNext(...));
    // Deletable: Offer, SignerList, Ticket, DepositPreauth, NFTokenOffer,
    // DID, Oracle, Credential, Delegate. Everything else is an obligation.
    //
    // #106322004 77C5E61D: the account holds OwnerCount 0 and one ESCROW.
    // An escrow that names this account as DESTINATION is linked into its
    // directory but does NOT raise its OwnerCount — the reserve sits with
    // the escrow's creator. So the count says "owns nothing" while the
    // directory says otherwise, and mainnet refuses. We deleted the account
    // and paid its balance away: 2 mutations against mainnet's 1, and an
    // account destroyed that mainnet keeps.
    //
    // The walk also counts: each deletable entry, AFTER its type was found
    // deletable, is `if (++deletableDirEntryCount > kMaxDeletableDirEntries)
    // return tefTOO_BIG;` (AccountDelete.cpp:340-346 at 3.4.1, :341-347 at
    // 3.5.0; kMaxDeletableDirEntries = 1000; ungated). So the
    // 1,001st deletable entry is tefTOO_BIG, nothing applied, and an
    // obligation answers tecHAS_OBLIGATIONS only if the walk reaches it
    // first. An unreadable entry (unhydrated, not absent: see below) is
    // counted as a deletable one.
    // The last four are AlphaNet's: no other network has an entry of them.
    const DELETABLE: [&str; 13] = [
        "Offer", "SignerList", "Ticket", "DepositPreauth", "NFTokenOffer",
        "DID", "Oracle", "Credential", "Delegate",
        "Contract", "PQPublicKey", "WithdrawPreauth", "AMMBinHolding",
    ];
    let dir_root = keylet::owner_dir_key(account);
    let mut page_key = dir_root;
    let mut deletable_entries = 0usize;
    for _ in 0..1000 {
        let Some(page) = sandbox
            .read(&page_key)
            .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
        else { break };
        for idx in page.get("Indexes").and_then(|v| v.as_array()).into_iter().flatten() {
            let Some(k) = idx.as_str().and_then(|s| {
                hex::decode(s).ok().and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
            }) else { continue };
            let kind = sandbox
                .read(&xrpl_core::types::Hash256(k))
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                .and_then(|o| o.get("LedgerEntryType").and_then(|t| t.as_str()).map(str::to_string));
            match kind {
                // Unreadable means unhydrated, not absent — refusing on it
                // would invent obligations. Anything we CAN read decides.
                None => {}
                Some(t) if DELETABLE.contains(&t.as_str()) || (t == "Sponsorship" && crate::tx::alphanet::lease::on(sandbox)) => {}
                Some(_) => return TxResult::HasObligations,
            }
            deletable_entries += 1;
            if deletable_entries > MAX_DELETABLE_DIR_ENTRIES {
                return TxResult::TefTooBig;
            }
        }
        let next = page
            .get("IndexNext")
            .and_then(|v| {
                v.as_u64().or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
            })
            .unwrap_or(0);
        if next == 0 {
            break;
        }
        page_key = keylet::dir_page_key(&dir_root, next);
    }

    // Finding 41 (#106669431 535CFFF6): the count-gate that stood in for
    // the unmodeled deleter is gone — the walk above is the whole rule.
    // An all-deletable directory falls through to do_apply's cascade,
    // exactly rippled's shape (obligations already refused per entry).

    // Finding 189: `(*sleAccount)[sfSequence] + kSeqDelta > ctx.view.seq()`
    // → tecTOO_SOON, with kSeqDelta = 255 and `view.seq()` the ledger being
    // BUILT — the parent's sequence plus one (AccountDelete.cpp:287-289).
    // This compared sequence + 256 against the PARENT and answered
    // tecNO_PERMISSION: two ledgers too strict and the wrong code.
    // #106800984 6E3A8F3606D0 (rPt8AyBFLR, Sequence 106800728, deleting
    // into rpiydPTiX7 at ledger 106800984 = 106800728 + 256): mainnet
    // deletes the account, we claimed tecNO_PERMISSION.
    // The Sequence rule (finding 189) now runs above the walk, where
    // rippled has it: tecTOO_SOON is decided before the directory is read.

    TxResult::Success
}

impl Transactor for AccountDeleteTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "AccountDelete" {
            return TxResult::Malformed;
        }
        if tx.fields.get("Destination").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        // "The fee required for AccountDelete is one owner reserve"
        // (AccountDelete::calculateBaseFee -> calculateOwnerReserveFee) — but
        // the fee LEVEL is Transactor::checkFee's business, judged only while
        // the ledger is open (telINSUF_FEE_P, Transactor.cpp:536; finding
        // 313's rule), never when a closed ledger is applied. Finding 391
        // (campaign 23 9-1 / 9-2 / 9-3): a Batch inner carries Fee "0" by rule
        // and its owner-reserve fee only raises the OUTER's required fee
        // (Batch.cpp:73-93); the reserve-inc gate here refused every
        // AccountDelete inner as temBAD_FEE.
        let acct_key = keylet::account_root_key(&tx.account);
        let data = match sandbox.read(&acct_key) {
            Some(d) => d,
            None => return TxResult::NoAccount,
        };
        let acct: serde_json::Value = match serde_json::from_slice(&data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };
        // Finding 378 (campaign 20 D-1 / D-2 / D-3, testnet 26715285ED60,
        // 58AA68E3AAB9, 61CE5312CE89): AccountDelete::preclaim judges the
        // DESTINATION first (AccountDelete.cpp:229-251) — tecNO_DST,
        // tecDST_TAG_NEEDED, credentials::valid — and, for a transaction
        // without CredentialIDs, refuses a destination under lsfDepositAuth
        // that has not preauthorized the account (tecNO_PERMISSION; pseudo-
        // accounts carry the flag by default). With CredentialIDs the test is
        // doApply's verifyDepositPreauth (below, in do_apply). We had no
        // DepositAuth test at all: we destroyed the account and paid its
        // balance into a destination that refuses it.
        {
            let Some(dst_id) = tx.fields.get("Destination").and_then(|v| v.as_str()).and_then(crate::tx::offer::decode20)
            else {
                return TxResult::Malformed;
            };
            let Some(dst) = crate::tx::offer::json_at(sandbox, &keylet::account_root_key(&dst_id)) else {
                return TxResult::NoDst;
            };
            let dflags = dst["Flags"].as_u64().unwrap_or(0);
            if dflags & 0x0002_0000 != 0 && tx.fields.get("DestinationTag").is_none() {
                return TxResult::DstTagNeeded;
            }
            let cv = crate::tx::credential::credentials_valid(sandbox, tx, &tx.account);
            if cv != TxResult::Success {
                return cv;
            }
            if tx.fields.get("CredentialIDs").is_none()
                && dflags & 0x0100_0000 != 0
                && !sandbox.exists(&keylet::deposit_preauth_key(&dst_id, &tx.account))
            {
                return TxResult::NoPermission;
            }
        }
        let to = tx.fields.get("Destination").and_then(|v| v.as_str()).and_then(crate::tx::offer::decode20);
        nothing_owed(sandbox, &tx.account, &acct, 255, to.as_ref())
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if crate::tx::alphanet::lease::on(sandbox) {
            // What it set aside for others is its own again.
            let r = crate::tx::alphanet::sponsorship::all_ended(sandbox, &tx.account);
            if r != TxResult::Success {
                return r;
            }
        }
        let data = match sandbox.read(&acct_key) {
            Some(d) => d,
            None => return TxResult::NoAccount,
        };
        let acct: serde_json::Value = match serde_json::from_slice(&data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };

        let balance = acct["Balance"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        // Transfer remaining balance to destination
        let dest_hex = match tx.fields.get("Destination").and_then(|d| d.as_str()) {
            Some(h) => h,
            None => return TxResult::Malformed,
        };
        let dest_bytes = match hex::decode(dest_hex) {
            Ok(b) if b.len() == 20 => b,
            _ => return TxResult::Malformed,
        };
        let mut dest_id = [0u8; 20];
        dest_id.copy_from_slice(&dest_bytes);
        let dest_key = keylet::account_root_key(&dest_id);

        // Destination must exist
        let dest_data = match sandbox.read(&dest_key) {
            Some(d) => d,
            None => return TxResult::NoDst,
        };
        let mut dest: serde_json::Value = match serde_json::from_slice(&dest_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };
        // `AccountDelete::preclaim` (:229-235): tecNO_DST, then
        // lsfRequireDestTag with no DestinationTag -> tecDST_TAG_NEEDED.
        // Same sweep as pay_channel above; no failing ledger pins this one
        // either, but rippled's condition is unambiguous.
        if dest["Flags"].as_u64().unwrap_or(0) & 0x0002_0000 != 0
            && tx.fields.get("DestinationTag").is_none()
        {
            return TxResult::DstTagNeeded; // lsfRequireDestTag
        }
        // Finding 349: "If credentials are provided - check them anyway"
        // (AccountDelete.cpp:236-238), right after the tag test.
        let cv = crate::tx::credential::credentials_valid(sandbox, tx, &tx.account);
        if cv != TxResult::Success {
            return cv;
        }
        // Finding 378: with CredentialIDs, doApply's verifyDepositPreauth
        // (AccountDelete.cpp:366-371) — expired credentials deleted and
        // tecEXPIRED, else the credential-set authorization — before anything
        // moves.
        if tx.fields.get("CredentialIDs").is_some() {
            let r = crate::tx::misc::verify_deposit_preauth(sandbox, tx, &tx.account, &dest_id, &dest);
            if r != TxResult::Success {
                return r;
            }
        }

        let dest_balance = dest["Balance"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        dest["Balance"] =
            serde_json::Value::String(dest_balance.checked_add(balance).unwrap_or(u64::MAX).to_string());
        crate::tx::deliver(serde_json::Value::String(balance.to_string())); // AccountDelete.cpp:405
        // F80 — "Re-arm the password change fee": a positive credit clears the
        // destination's lsfPasswordSpent (DeleteAccount.cpp:436-437), exactly
        // as an XRP Payment does (Payment.cpp:715-717, mirrored in payment.rs).
        // #106702154 67271C65: rns1WK7… held 0x20010000 and mainnet leaves it
        // at 0x20000000; we kept the bit.
        if balance > 0 {
            const LSF_PASSWORD_SPENT: u64 = 0x0001_0000;
            let dflags = dest["Flags"].as_u64().unwrap_or(0);
            if dflags & LSF_PASSWORD_SPENT != 0 {
                dest["Flags"] = serde_json::json!(dflags & !LSF_PASSWORD_SPENT);
            }
        }
        sandbox.write(dest_key, serde_json::to_vec(&dest).unwrap());

        // Finding 41: the nonObligationDeleter cascade. preclaim proved every
        // owned object deletable; delete each with its own machinery — plain
        // offers leave their book (delete_maker_offer), NFT offers leave the
        // token-side directory and THREAD their Destination (rippled's meta
        // for the specimen shows the Destination's root as a ModifiedNode
        // with EMPTY PreviousFields — a threading-only touch), the simple
        // types just leave the owner directory. Deletable-in-preclaim types
        // we have no modeled deleter for (DID/Oracle/Credential/Delegate)
        // keep the conservative refusal until a specimen arrives.
        {
            let dir_root = keylet::owner_dir_key(&tx.account);
            let mut cascade: Vec<(xrpl_core::types::Hash256, serde_json::Value)> = Vec::new();
            let mut page_key = dir_root;
            for _ in 0..1000 {
                let Some(page) = sandbox
                    .read(&page_key)
                    .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                else { break };
                for idx in page.get("Indexes").and_then(|v| v.as_array()).into_iter().flatten() {
                    let Some(k) = idx.as_str().and_then(|s| {
                        hex::decode(s).ok().and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                    }) else { continue };
                    let kh = xrpl_core::types::Hash256(k);
                    if let Some(obj) = sandbox
                        .read(&kh)
                        .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                    {
                        cascade.push((kh, obj));
                    }
                }
                let next = page
                    .get("IndexNext")
                    .and_then(|v| {
                        v.as_u64().or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
                    })
                    .unwrap_or(0);
                if next == 0 {
                    break;
                }
                page_key = keylet::dir_page_key(&dir_root, next);
            }
            let hint_of = |o: &serde_json::Value, f: &str| -> Option<u64> {
                o.get(f).and_then(|v| {
                    v.as_u64().or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
                })
            };
            for (kh, obj) in &cascade {
                match obj.get("LedgerEntryType").and_then(|t| t.as_str()) {
                    Some("Offer") => {
                        crate::tx::offer::delete_maker_offer(sandbox, kh, obj, &tx.account);
                    }
                    Some("NFTokenOffer") => {
                        crate::ledger::directory::owner_dir_remove(
                            sandbox, &tx.account, kh, hint_of(obj, "OwnerNode"), true,
                        );
                        if let Some(nft_id) = obj.get("NFTokenID").and_then(|v| v.as_str()).and_then(|s| {
                            hex::decode(s).ok().and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                        }) {
                            let nid = xrpl_core::types::Hash256(nft_id);
                            let tok_dir = if obj["Flags"].as_u64().unwrap_or(0) & 1 != 0 {
                                keylet::nft_sell_offers_key(&nid)
                            } else {
                                keylet::nft_buy_offers_key(&nid)
                            };
                            crate::ledger::directory::dir_remove(
                                sandbox, &tok_dir, kh, hint_of(obj, "NFTokenOfferNode"), false,
                            );
                        }
                        sandbox.delete(*kh);
                        // deleteTokenOffer (NFTokenHelpers.cpp:613-637): the owner's count. The offer's Destination is
                        // re-threaded by threadOwners alone, never update()d: a threading-only node, no FinalFields.
                        crate::tx::offer::owner_count_add(sandbox, &tx.account, -1);
                    }
                    // Each nonObligationDeleter lowers the deleted account's OwnerCount by the object's reserve units
                    // (decreaseOwnerCountForObject), and removeTicketFromLedger also its TicketCount, the field
                    // dropped at the last ticket (Transactor.cpp ticketDelete). The root is erased right after, so
                    // its DeletedNode's FinalFields and PreviousFields carry those counts.
                    Some("Ticket") => {
                        crate::ledger::directory::owner_dir_remove(
                            sandbox, &tx.account, kh, hint_of(obj, "OwnerNode"), true,
                        );
                        if let Some(mut a) = sandbox.read(&acct_key).and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) {
                            match a.get("TicketCount").and_then(|v| v.as_u64()) {
                                Some(1) => {
                                    a.as_object_mut().map(|o| o.remove("TicketCount"));
                                }
                                Some(n) => a["TicketCount"] = serde_json::Value::from(n - 1),
                                None => {}
                            }
                            sandbox.write(acct_key, serde_json::to_vec(&a).unwrap_or_default());
                        }
                        crate::tx::offer::owner_count_add(sandbox, &tx.account, -1);
                        sandbox.delete(*kh);
                        let n = obj["TicketSequence"].as_u64().unwrap_or(0) as u32;
                        crate::tx::alphanet::proposals::ticket_used(sandbox, &tx.account, n);
                    }
                    Some("DepositPreauth") => {
                        crate::ledger::directory::owner_dir_remove(
                            sandbox, &tx.account, kh, hint_of(obj, "OwnerNode"), true,
                        );
                        crate::tx::sponsor::gone(sandbox, &tx.account, obj, 1);
                        sandbox.delete(*kh);
                    }
                    // removeSignersFromLedger: one unit with lsfOneOwnerCount, else a legacy list's 2 + entries.
                    Some("SignerList") => {
                        crate::ledger::directory::owner_dir_remove(
                            sandbox, &tx.account, kh, hint_of(obj, "OwnerNode"), true,
                        );
                        let units = if obj["Flags"].as_u64().unwrap_or(0) & 0x0001_0000 != 0 {
                            1
                        } else {
                            2 + obj["SignerEntries"].as_array().map_or(0, |a| a.len()) as i64
                        };
                        crate::tx::sponsor::gone(sandbox, &tx.account, obj, units);
                        sandbox.delete(*kh);
                    }
                    // Finding 354 (testnet campaign 11, #20938045 6B90AAED): rippled's
                    // nonObligationDeleter (AccountDelete.cpp:192-214) also removes
                    // DID, Oracle, Delegate and Credential objects — each by its own
                    // removeFromLedger (the owner-directory entry and the object; a
                    // Credential leaves BOTH parties' directories, credentials::
                    // deleteSLE). We answered tecNO_PERMISSION for any of them.
                    // DIDDelete::deleteSLE −1; removeOracleFromLedger −2 above five price pairs, else −1.
                    Some("DID") | Some("Oracle") => {
                        crate::ledger::directory::owner_dir_remove(
                            sandbox, &tx.account, kh, hint_of(obj, "OwnerNode"), true,
                        );
                        let units = if obj["PriceDataSeries"].as_array().is_some_and(|a| a.len() > 5) { 2 } else { 1 };
                        crate::tx::offer::owner_count_add(sandbox, &tx.account, -units);
                        sandbox.delete(*kh);
                    }
                    // Finding 360: a Delegate sits in BOTH parties' directories
                    // (OwnerNode / DestinationNode) and the account being
                    // deleted may be either party — rippled removes it through
                    // DelegateSet::deleteDelegate (AccountDelete.cpp:177-185):
                    // both directories, keepRoot false, the delegator's count.
                    Some("Delegate") => {
                        crate::tx::delegate::delete_delegate_object(sandbox, kh);
                    }
                    Some("Credential") => {
                        crate::tx::credential::delete_credential_object(sandbox, kh);
                    }
                    // AlphaNet: a bin's holding counts for nobody's reserve and leaves the directory's first page.
                    Some(kind @ ("Contract" | "PQPublicKey" | "WithdrawPreauth" | "AMMBinHolding")) => {
                        let bin = kind == "AMMBinHolding";
                        crate::ledger::directory::owner_dir_remove(sandbox, &tx.account, kh, hint_of(obj, "OwnerNode"), bin);
                        if !bin {
                            crate::tx::offer::owner_count_add(sandbox, &tx.account, -1);
                        }
                        sandbox.delete(*kh);
                    }
                    _ => return TxResult::NoPermission,
                }
            }
        }

        // The owner DIRECTORY goes too. rippled walks it deleting each owned
        // object and then removes the directory ITSELF, before erasing the
        // account (AccountDelete.cpp):
        //     Keylet const ownerDirKeylet{keylet::ownerDir(accountID_)};
        //     …
        //     if (view().exists(ownerDirKeylet) && !view().emptyDirDelete(ownerDirKeylet))
        //     view().update(dst);
        //     view().erase(src);
        //
        // An account at OwnerCount 0 still OWNS an empty root page — the count
        // tracks reserved objects, not the directory that held them — and that
        // page is a ledger object mainnet removes. #106295546 4568277964F6 is
        // exactly that and nothing else: 3 nodes to our 2, the missing one
        // being the directory F2EAB202… whose RootIndex is itself.
        //
        // Guarded on emptiness because that is what `emptyDirDelete` means;
        // preclaim already requires OwnerCount == 0, so a non-empty directory
        // here would be a state we do not understand and must not silently
        // discard. An old account's empty last page goes with it (#107787681).
        crate::ledger::directory::empty_dir_delete(sandbox, &keylet::owner_dir_key(&tx.account));

        // Delete the account. rippled moves the balance out of the SLE it then erases
        // (`(*src)[sfBalance] -= remainingBalance; … view().erase(src)`, AccountDelete.cpp:404/452), so the
        // DeletedNode's FinalFields carry Balance 0, not what the account held before (mainnet #107645271
        // 36B39129A459 and 22 more, soak #47). The state is the same either way; the record is not.
        if let Some(mut src) = sandbox.read(&acct_key).and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) {
            src["Balance"] = serde_json::Value::String("0".into());
            // Who paid for the account pays for one less.
            if let Some(by) = crate::tx::sponsor::of_entry(&src, "Sponsor") {
                crate::tx::sponsor::add(sandbox, keylet::account_root_key(&by), "SponsoringAccountCount", -1);
                src.as_object_mut().map(|o| o.remove("Sponsor"));
            }
            sandbox.write(acct_key, serde_json::to_vec(&src).unwrap_or_default());
        }
        sandbox.delete(acct_key);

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

    fn make_state(id: &[u8; 20], balance: u64) -> LedgerState {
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
        let acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(id),
            "Balance": balance.to_string(),
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        let key = keylet::account_root_key(id);
        state.state_map.insert(key, serde_json::to_vec(&acct).unwrap()).unwrap();
        state
    }

    #[test]
    fn account_set_flag() {
        let acct = [0x01u8; 20];
        let state = make_state(&acct, 50_000_000);

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: acct,
            tx_type: "AccountSet".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({"SetFlag": 8}), // asfDefaultRipple
            inner_batch: false,
        };

        assert_eq!(AccountSetTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        let key = keylet::account_root_key(&acct);
        let data = sandbox.read(&key).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        // asfDefaultRipple → lsfDefaultRipple 0x00800000, not 1 << 8.
        assert_eq!(v["Flags"].as_u64().unwrap() & 0x0080_0000, 0x0080_0000);
    }

    #[test]
    fn account_delete() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let mut state = make_state(&alice, 50_000_000);
        // Add bob
        let bob_acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(bob),
            "Balance": "10000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        state.state_map.insert(keylet::account_root_key(&bob), serde_json::to_vec(&bob_acct).unwrap()).unwrap();

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: alice,
            tx_type: "AccountDelete".to_string(),
            fee: 2_000_000,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({"Destination": hex::encode(bob)}),
            inner_batch: false,
        };

        crate::tx::reset_thread_state();
        assert_eq!(AccountDeleteTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
        // Independence 2.4: the metadata's DeliveredAmount is the balance handed over (AccountDelete.cpp:405).
        assert_eq!(crate::tx::take_delivered(), Some(serde_json::json!("50000000")));

        // Alice should be gone
        assert!(!sandbox.exists(&keylet::account_root_key(&alice)));

        // Bob should have Alice's balance
        let bob_data = sandbox.read(&keylet::account_root_key(&bob)).unwrap();
        let bv: serde_json::Value = serde_json::from_slice(&bob_data).unwrap();
        // Bob had 10M, Alice had 50M (fee already deducted by apply_common before do_apply)
        assert_eq!(bv["Balance"].as_str().unwrap(), "60000000");
    }

    /// The deleted root's FinalFields are its content at the erase: the balance handed over, and the counts each
    /// nonObligationDeleter lowered — two tickets give OwnerCount 2 → 0 and drop TicketCount (Transactor.cpp
    /// ticketDelete). The Destination root is written (update(dst)), never the deleted account's NFT offers' others.
    #[test]
    fn account_delete_final_fields_carry_the_lowered_counts() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let mut state = make_state(&alice, 50_000_000);
        let ak = keylet::account_root_key(&alice);
        let mut a: serde_json::Value = serde_json::from_slice(&state.state_map.lookup(&ak).unwrap().to_vec()).unwrap();
        a["OwnerCount"] = serde_json::json!(2);
        a["TicketCount"] = serde_json::json!(2);
        state.state_map.insert(ak, serde_json::to_vec(&a).unwrap()).unwrap();
        let bob_acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(bob), "Balance": "10000000",
            "Sequence": 1, "OwnerCount": 0, "Flags": 0,
        });
        state.state_map.insert(keylet::account_root_key(&bob), serde_json::to_vec(&bob_acct).unwrap()).unwrap();
        let tickets = [keylet::ticket_key(&alice, 5), keylet::ticket_key(&alice, 6)];
        for (i, tk) in tickets.iter().enumerate() {
            let t = serde_json::json!({
                "LedgerEntryType": "Ticket", "Account": hex::encode(alice), "TicketSequence": 5 + i,
                "OwnerNode": "0", "Flags": 0,
            });
            state.state_map.insert(*tk, serde_json::to_vec(&t).unwrap()).unwrap();
        }
        let dir = keylet::owner_dir_key(&alice);
        let page = serde_json::json!({
            "LedgerEntryType": "DirectoryNode", "Owner": hex::encode(alice), "RootIndex": hex::encode_upper(dir.0),
            "Indexes": tickets.iter().map(|k| hex::encode_upper(k.0)).collect::<Vec<_>>(), "Flags": 0,
        });
        state.state_map.insert(dir, serde_json::to_vec(&page).unwrap()).unwrap();

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: alice,
            tx_type: "AccountDelete".to_string(),
            fee: 2_000_000,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({"Destination": hex::encode(bob)}),
            inner_batch: false,
        };
        crate::tx::reset_thread_state();
        assert_eq!(AccountDeleteTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
        assert!(!sandbox.exists(&ak));
        assert!(tickets.iter().all(|k| !sandbox.exists(k)));
        let fin: serde_json::Value = serde_json::from_slice(sandbox.deleted_content(&ak).expect("deleted content")).unwrap();
        assert_eq!(fin["Balance"], serde_json::json!("0"));
        assert_eq!(fin["OwnerCount"], serde_json::json!(0));
        assert!(fin.get("TicketCount").is_none(), "the last ticket drops the field: {fin}");
    }

    /// Mainnet #108199014 D4EB8BCF3A07: an AccountDelete by a root carrying AccountTxnID. rippled stamps the
    /// field ahead of doApply (Transactor.cpp:906-909), so the erased root's FinalFields show the deleting tx's
    /// own id. We stamped after do_apply, found no root, and kept the prior id (4D1DEBA0…) in the metadata.
    #[test]
    fn account_delete_final_fields_carry_its_own_account_txn_id() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let mut state = make_state(&alice, 50_000_000);
        state.header.sequence = 1_000; // AccountDelete wants Sequence + 255 behind the ledger
        let ak = keylet::account_root_key(&alice);
        let mut a: serde_json::Value = serde_json::from_slice(&state.state_map.lookup(&ak).unwrap().to_vec()).unwrap();
        a["AccountTxnID"] = serde_json::json!("4D".repeat(32));
        state.state_map.insert(ak, serde_json::to_vec(&a).unwrap()).unwrap();
        let bob_acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(bob), "Balance": "10000000",
            "Sequence": 1, "OwnerCount": 0, "Flags": 0,
        });
        state.state_map.insert(keylet::account_root_key(&bob), serde_json::to_vec(&bob_acct).unwrap()).unwrap();

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: alice,
            tx_type: "AccountDelete".to_string(),
            fee: 2_000_000,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({"Destination": hex::encode(bob), "hash": "D4".repeat(32)}),
            inner_batch: false,
        };
        crate::tx::reset_thread_state();
        let (r, applied) = crate::tx::dispatch::apply_on_sandbox(&tx, &mut sandbox);
        assert_eq!((r, applied), (TxResult::Success, true));
        assert!(!sandbox.exists(&ak));
        let fin: serde_json::Value = serde_json::from_slice(sandbox.deleted_content(&ak).expect("deleted content")).unwrap();
        assert_eq!(fin["AccountTxnID"], serde_json::json!("D4".repeat(32)), "the deleting tx's own id: {fin}");
        assert_eq!(fin["Balance"], serde_json::json!("0"));
    }

    /// Mainnet #107787681 DE319724D91B: an account last touched in #60152829 kept an empty page 6 after its
    /// root (links 6/6). rippled's emptyDirDelete drops the root's links, erases page 6, then the root.
    #[test]
    fn account_delete_takes_an_old_accounts_empty_last_page_with_its_directory() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let mut state = make_state(&alice, 50_000_000);
        let bob_acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(bob), "Balance": "10000000",
            "Sequence": 1, "OwnerCount": 0, "Flags": 0,
        });
        state.state_map.insert(keylet::account_root_key(&bob), serde_json::to_vec(&bob_acct).unwrap()).unwrap();
        let dir = keylet::owner_dir_key(&alice);
        let page6 = keylet::dir_page_key(&dir, 6);
        let root = serde_json::json!({
            "LedgerEntryType": "DirectoryNode", "Owner": hex::encode(alice), "RootIndex": hex::encode_upper(dir.0),
            "Indexes": [], "IndexNext": "6", "IndexPrevious": "6", "Flags": 0,
        });
        let last = serde_json::json!({
            "LedgerEntryType": "DirectoryNode", "Owner": hex::encode(alice), "RootIndex": hex::encode_upper(dir.0),
            "Indexes": [], "IndexPrevious": "0", "Flags": 0,
        });
        state.state_map.insert(dir, serde_json::to_vec(&root).unwrap()).unwrap();
        state.state_map.insert(page6, serde_json::to_vec(&last).unwrap()).unwrap();

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: alice,
            tx_type: "AccountDelete".to_string(),
            fee: 2_000_000,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({"Destination": hex::encode(bob)}),
            inner_batch: false,
        };
        crate::tx::reset_thread_state();
        assert_eq!(AccountDeleteTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
        assert!(!sandbox.exists(&page6), "the empty last page goes too");
        assert!(!sandbox.exists(&dir));
        let fin: serde_json::Value = serde_json::from_slice(sandbox.deleted_content(&dir).expect("deleted root")).unwrap();
        assert_eq!((fin["IndexNext"].clone(), fin["IndexPrevious"].clone()), (serde_json::json!(0), serde_json::json!(0)));

        let mut kept = Sandbox::new(&state);
        let mut full = last.clone();
        full["Indexes"] = serde_json::json!([hex::encode_upper([7u8; 32])]);
        kept.write(page6, serde_json::to_vec(&full).unwrap());
        assert!(!crate::ledger::directory::empty_dir_delete(&mut kept, &dir), "an entry on the last page: rippled's false");
        assert!(kept.exists(&dir) && kept.exists(&page6));
    }

    /// fixCleanup3_5_0 through the whole pipeline (`apply_on_sandbox`):
    /// AccountSet's weak MessageKey (B-N3, AccountSet.cpp:143-155), and
    /// preflight1's common checks on an ordinary transaction — a weak
    /// SigningPubKey / Signers key (B-N3, Transactor.cpp:126-171) and a
    /// foreign array wrapper (B-N8, Transactor.cpp:348-355).
    mod cleanup350 {
        use super::*;
        use crate::ledger::amendments as am;
        use crate::ledger::preflight::ED25519_SMALL_ORDER_POINTS;

        const ALICE: [u8; 20] = [0x01; 20];
        const GOOD_ED: &str = "ED9434799226374926EDA3B54B1B461B4ABF7237962EAE18528FEA67595397FA32";

        fn state(fix: bool) -> LedgerState {
            let mut st = make_state(&ALICE, 50_000_000);
            let ids: Vec<&str> = if fix { vec![am::FIX_CLEANUP_3_5_0] } else { vec![] };
            let obj = serde_json::json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": ids});
            st.state_map.insert(keylet::amendments_key(), serde_json::to_vec(&obj).unwrap()).unwrap();
            st
        }

        fn account_set(fields: serde_json::Value) -> TxFields {
            TxFields {
                account: ALICE,
                tx_type: "AccountSet".to_string(),
                fee: 12,
                sequence: 1,
                ticket_seq: None,
                last_ledger_seq: None,
                fields,
                inner_batch: false,
            }
        }

        fn apply(fix: bool, t: &TxFields) -> (TxResult, bool) {
            let st = state(fix);
            let mut sb = Sandbox::new(&st);
            crate::tx::dispatch::apply_on_sandbox(t, &mut sb)
        }

        fn weak(i: usize) -> String {
            hex::encode_upper(ED25519_SMALL_ORDER_POINTS[i])
        }

        #[test]
        fn a_weak_message_key_is_malformed() {
            for i in [0, 1, 4, 8] {
                let t = account_set(serde_json::json!({"MessageKey": weak(i)}));
                assert_eq!(apply(false, &t), (TxResult::Success, true), "point {i}: before");
                assert_eq!(apply(true, &t), (TxResult::Malformed, false), "point {i}");
            }
            // A sound key and the empty (clearing) key are fine.
            for mk in [GOOD_ED, ""] {
                let t = account_set(serde_json::json!({"MessageKey": mk}));
                assert_eq!(apply(true, &t), (TxResult::Success, true), "{mk:?}");
            }
            // TransferRate is checked first (AccountSet.cpp:114-129 before :143).
            let both = account_set(serde_json::json!({"MessageKey": weak(0), "TransferRate": 1}));
            assert_eq!(apply(true, &both), (TxResult::BadTransferRate, false));
        }

        #[test]
        fn a_weak_signing_key_or_signer_key_is_bad_signature() {
            let single = account_set(serde_json::json!({"SigningPubKey": weak(5)}));
            assert_eq!(apply(false, &single), (TxResult::Success, true));
            assert_eq!(apply(true, &single), (TxResult::BadSignature, false));
            let multi = account_set(serde_json::json!({"SigningPubKey": "", "Signers": [
                {"Signer": {"Account": hex::encode([0x09u8; 20]), "SigningPubKey": GOOD_ED, "TxnSignature": "00"}},
                {"Signer": {"Account": hex::encode([0x0Au8; 20]), "SigningPubKey": weak(3), "TxnSignature": "00"}},
            ]}));
            assert_eq!(apply(false, &multi), (TxResult::Success, true));
            assert_eq!(apply(true, &multi), (TxResult::BadSignature, false));
            // preflight1's signing keys come before the type's own checks
            // (Transactor.h:713 before :719): a weak key AND a bad TransferRate.
            let both = account_set(serde_json::json!({"SigningPubKey": weak(5), "TransferRate": 1}));
            assert_eq!(apply(true, &both), (TxResult::BadSignature, false));
            assert_eq!(apply(false, &both), (TxResult::BadTransferRate, false));
            let sound = account_set(serde_json::json!({"SigningPubKey": GOOD_ED}));
            assert_eq!(apply(true, &sound), (TxResult::Success, true));
        }

        #[test]
        fn a_memo_in_a_foreign_wrapper_is_malformed() {
            let t = account_set(serde_json::json!({"Memos": [{"Memo": {"MemoData": "AB"}}, {"Signer": {"MemoData": "CD"}}]}));
            assert_eq!(apply(false, &t), (TxResult::Success, true));
            assert_eq!(apply(true, &t), (TxResult::Malformed, false));
            let ok = account_set(serde_json::json!({"Memos": [{"Memo": {"MemoData": "AB"}}]}));
            assert_eq!(apply(true, &ok), (TxResult::Success, true));
            // Signing keys first (Transactor.cpp:323 before :348).
            let both = account_set(serde_json::json!({"SigningPubKey": weak(0), "Memos": [{"Signer": {}}]}));
            assert_eq!(apply(true, &both), (TxResult::BadSignature, false));
        }
    }
}

/// Inventory Q8 — AccountDelete.cpp:193-216 `nonObligationDeleter` names
/// neither ltVAULT, ltLOAN_BROKER nor ltLOAN, and preclaim :340-341 answers
/// tecHAS_OBLIGATIONS on a null deleter: an account whose owner directory
/// holds one cannot be deleted.
#[cfg(test)]
mod vault_obligation_tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::sandbox::Sandbox;
    use crate::ledger::state::LedgerState;
    use xrpl_core::types::Hash256;

    #[test]
    fn a_vault_loan_broker_or_loan_in_the_owner_directory_is_an_obligation() {
        let alice = [0x01u8; 20];
        let bob = [0x02u8; 20];
        let build = |entry_type: &str| {
            let mut state = LedgerState::new_unverified(LedgerHeader {
                sequence: 1000, total_coins: 100_000_000_000_000_000,
                parent_hash: Hash256([0; 32]), transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
                parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
            });
            for id in [alice, bob] {
                let a = serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": "50000000",
                    "Sequence": 1, "OwnerCount": 1, "Flags": 0,
                });
                state.state_map.insert(keylet::account_root_key(&id), serde_json::to_vec(&a).unwrap()).unwrap();
            }
            let item = Hash256([0x84; 32]);
            let obj = serde_json::json!({"LedgerEntryType": entry_type, "Flags": 0, "Owner": hex::encode(alice), "OwnerNode": "0"});
            state.state_map.insert(item, serde_json::to_vec(&obj).unwrap()).unwrap();
            let dir = keylet::owner_dir_key(&alice);
            let page = serde_json::json!({
                "LedgerEntryType": "DirectoryNode", "Owner": hex::encode(alice), "RootIndex": hex::encode_upper(dir.0),
                "Indexes": [hex::encode_upper(item.0)], "Flags": 0,
            });
            state.state_map.insert(dir, serde_json::to_vec(&page).unwrap()).unwrap();
            state
        };
        let tx = TxFields {
            account: alice, tx_type: "AccountDelete".to_string(), fee: 2_000_000, sequence: 1, ticket_seq: None,
            last_ledger_seq: None, fields: serde_json::json!({"Destination": hex::encode(bob)}), inner_batch: false,
        };
        for kind in ["Vault", "LoanBroker", "Loan"] {
            let state = build(kind);
            assert_eq!(AccountDeleteTransactor.preclaim(&tx, &Sandbox::new(&state)), TxResult::HasObligations, "{kind}");
        }
        // The same directory holding something deletable passes.
        let state = build("Ticket");
        assert_eq!(AccountDeleteTransactor.preclaim(&tx, &Sandbox::new(&state)), TxResult::Success);
    }
}

/// AccountDelete's 1,000-entry cap (AccountDelete.cpp:340-346 at 3.4.1, :341-347 at 3.5.0; ungated): preclaim counts
/// each deletable owner-directory entry after its type passed, and the 1,001st is tefTOO_BIG, nothing applied. An
/// obligation the walk reaches first is tecHAS_OBLIGATIONS. The directories here are laid out by hand, 32 entries a
/// page in the order given, so the walk's order is the test's.
#[cfg(test)]
mod delete_cap_tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::sandbox::Sandbox;
    use crate::ledger::state::LedgerState;
    use serde_json::{json, Value};
    use xrpl_core::types::Hash256;

    const ALICE: [u8; 20] = [0x01; 20];
    const BOB: [u8; 20] = [0x02; 20];
    const GW: [u8; 20] = [0x03; 20];
    const BALANCE: u64 = 10_000_000_000_000;
    const FEE: u64 = 2_000_000;

    fn put(sb: &mut Sandbox, k: Hash256, v: Value) {
        sb.write(k, serde_json::to_vec(&v).unwrap());
    }

    fn get(sb: &Sandbox, k: &Hash256) -> Option<Value> {
        crate::tx::offer::json_at(sb, k)
    }

    /// alice, bob and gw (Sequence 1, nothing owned yet) at ledger 1000: an AccountDelete needs the account's
    /// Sequence + 255 behind the ledger.
    fn base() -> LedgerState {
        let mut st = LedgerState::new_unverified(LedgerHeader {
            sequence: 1000,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 10,
            close_time: 10,
            close_time_resolution: 10,
            close_flags: 0,
        });
        for id in [ALICE, BOB, GW] {
            let a = json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": BALANCE.to_string(),
                "Sequence": 1, "OwnerCount": 0, "Flags": 0,
            });
            st.state_map.insert(keylet::account_root_key(&id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        st
    }

    fn set_root(sb: &mut Sandbox, owners: usize, tickets: usize) {
        let k = keylet::account_root_key(&ALICE);
        let mut a = get(sb, &k).unwrap();
        a["OwnerCount"] = json!(owners);
        if tickets > 0 {
            a["TicketCount"] = json!(tickets);
        }
        put(sb, k, a);
    }

    /// An entry of alice's directory: a ticket, a check (an obligation: no nonObligationDeleter), or a key no
    /// object is at (unhydrated).
    #[derive(Clone, Copy)]
    enum E {
        Ticket,
        Check,
        Missing,
    }

    /// alice's owner directory holding `entries` in this order, 32 to a page (root 0, then 1, 2, ...), each
    /// object written with its page as OwnerNode. Returns the keys in order.
    fn directory(sb: &mut Sandbox, entries: &[E]) -> Vec<Hash256> {
        let root = keylet::owner_dir_key(&ALICE);
        let mut keys = Vec::new();
        let (mut tickets, mut owners) = (0, 0);
        for (i, e) in entries.iter().enumerate() {
            let page = (i / 32) as u64;
            let k = match e {
                E::Ticket => keylet::ticket_key(&ALICE, 100 + i as u32),
                E::Check => keylet::check_key(&ALICE, 100 + i as u32),
                E::Missing => {
                    let mut h = [0xEE; 32];
                    h[..8].copy_from_slice(&(i as u64).to_be_bytes());
                    Hash256(h)
                }
            };
            match e {
                E::Ticket => {
                    put(sb, k, json!({"LedgerEntryType": "Ticket", "Account": hex::encode(ALICE), "TicketSequence": 100 + i,
                                      "OwnerNode": format!("{page:x}"), "Flags": 0}));
                    tickets += 1;
                    owners += 1;
                }
                E::Check => {
                    put(sb, k, json!({"LedgerEntryType": "Check", "Account": hex::encode(ALICE), "Destination": hex::encode(BOB),
                                      "SendMax": "1000000", "Sequence": 100 + i, "OwnerNode": format!("{page:x}"),
                                      "DestinationNode": "0", "Flags": 0}));
                    owners += 1;
                }
                E::Missing => {}
            }
            keys.push(k);
        }
        let pages = entries.len().div_ceil(32).max(1);
        for p in 0..pages {
            let idx: Vec<String> = keys.iter().skip(p * 32).take(32).map(|k| hex::encode_upper(k.0)).collect();
            let mut page = json!({"LedgerEntryType": "DirectoryNode", "Owner": hex::encode(ALICE),
                                  "RootIndex": hex::encode_upper(root.0), "Indexes": idx, "Flags": 0});
            if pages > 1 {
                page["IndexNext"] = json!(format!("{:x}", (p + 1) % pages));
                page["IndexPrevious"] = json!(format!("{:x}", (p + pages - 1) % pages));
            }
            let at = if p == 0 { root } else { keylet::dir_page_key(&root, p as u64) };
            put(sb, at, page);
        }
        set_root(sb, owners, tickets);
        keys
    }

    fn delete_tx() -> TxFields {
        TxFields {
            account: ALICE,
            tx_type: "AccountDelete".to_string(),
            fee: FEE,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: json!({"Destination": hex::encode(BOB)}),
            inner_batch: false,
        }
    }

    fn tickets(n: usize) -> Vec<E> {
        vec![E::Ticket; n]
    }

    /// 1,000 deletable entries are deleted, account and all; the 1,001st is tefTOO_BIG, and the whole pipeline
    /// then applies nothing: no fee, no sequence, no ticket gone.
    #[test]
    fn the_1001st_deletable_entry_is_tef_too_big() {
        let st = base();
        let mut sb = Sandbox::new(&st);
        let keys = directory(&mut sb, &tickets(1000));
        assert_eq!(AccountDeleteTransactor.preclaim(&delete_tx(), &sb), TxResult::Success);
        crate::tx::reset_thread_state();
        assert_eq!(crate::tx::dispatch::apply_on_sandbox(&delete_tx(), &mut sb), (TxResult::Success, true));
        assert!(!sb.exists(&keylet::account_root_key(&ALICE)), "alice is deleted");
        assert!(keys.iter().all(|k| !sb.exists(k)), "every ticket goes with her");
        assert!(!sb.exists(&keylet::owner_dir_key(&ALICE)), "and her directory");
        let bob = get(&sb, &keylet::account_root_key(&BOB)).unwrap();
        assert_eq!(bob["Balance"], json!((2 * BALANCE - FEE).to_string()));

        let mut sb = Sandbox::new(&st);
        let keys = directory(&mut sb, &tickets(1001));
        let before = get(&sb, &keylet::account_root_key(&ALICE)).unwrap();
        assert_eq!(AccountDeleteTransactor.preclaim(&delete_tx(), &sb), TxResult::TefTooBig);
        assert_eq!(TxResult::TefTooBig.code_str(), "tefTOO_BIG");
        assert!(!TxResult::TefTooBig.is_claimed(), "a tef claims no fee");
        crate::tx::reset_thread_state();
        assert_eq!(crate::tx::dispatch::apply_on_sandbox(&delete_tx(), &mut sb), (TxResult::TefTooBig, false));
        assert_eq!(get(&sb, &keylet::account_root_key(&ALICE)), Some(before), "no fee, no sequence");
        assert!(keys.iter().all(|k| sb.exists(k)), "no ticket deleted");
    }

    /// rippled's order: an obligation is tecHAS_OBLIGATIONS where the walk meets it, the count only after an
    /// entry's type passed. After exactly 1,000 deletable entries the count is not over (tecHAS_OBLIGATIONS);
    /// after the 1,001st the walk has stopped (tefTOO_BIG).
    #[test]
    fn an_obligation_before_the_1001st_deletable_entry_is_tec_has_obligations() {
        let st = base();
        let with_check_at = |at: usize, n: usize| {
            let mut v = tickets(n);
            v.insert(at, E::Check);
            v
        };
        for (at, n, want) in [
            (0, 1001, TxResult::HasObligations),
            (500, 1001, TxResult::HasObligations),
            (999, 1001, TxResult::HasObligations),
            (1000, 1001, TxResult::HasObligations),
            (1000, 1000, TxResult::HasObligations),
            (1001, 1001, TxResult::TefTooBig),
            (1001, 1100, TxResult::TefTooBig),
            (1050, 1100, TxResult::TefTooBig),
        ] {
            let mut sb = Sandbox::new(&st);
            directory(&mut sb, &with_check_at(at, n));
            assert_eq!(AccountDeleteTransactor.preclaim(&delete_tx(), &sb), want, "a check after {at} of {n} tickets");
            // Through the pipeline: the tec is claimed (fee and sequence), the tef applies nothing.
            let before = get(&sb, &keylet::account_root_key(&ALICE)).unwrap();
            crate::tx::reset_thread_state();
            let (r, applied) = crate::tx::dispatch::apply_on_sandbox(&delete_tx(), &mut sb);
            assert_eq!((r, applied), (want, want.is_claimed()), "a check after {at} of {n} tickets");
            let after = get(&sb, &keylet::account_root_key(&ALICE)).expect("alice stays");
            if applied {
                assert_eq!(after["Sequence"], json!(2));
                assert_eq!(after["Balance"], json!((BALANCE - FEE).to_string()));
            } else {
                assert_eq!(after, before);
            }
        }
    }

    /// An entry whose object we cannot read (unhydrated, not absent) is counted as a deletable one.
    #[test]
    fn an_unreadable_entry_counts_as_deletable() {
        let st = base();
        let mixed = |n: usize| {
            let mut v = tickets(n);
            for i in (0..n).step_by(100) {
                v[i] = E::Missing;
            }
            v
        };
        let mut sb = Sandbox::new(&st);
        directory(&mut sb, &mixed(1000));
        assert_eq!(AccountDeleteTransactor.preclaim(&delete_tx(), &sb), TxResult::Success);
        let mut sb = Sandbox::new(&st);
        directory(&mut sb, &mixed(1001));
        assert_eq!(AccountDeleteTransactor.preclaim(&delete_tx(), &sb), TxResult::TefTooBig);
        // An obligation after them still answers first while the count is under the cap.
        let mut v = mixed(1000);
        v.push(E::Check);
        let mut sb = Sandbox::new(&st);
        directory(&mut sb, &v);
        assert_eq!(AccountDeleteTransactor.preclaim(&delete_tx(), &sb), TxResult::HasObligations);
    }

    /// AccountDelete_test.cpp testTooManyOffers (tag 3.5.0, :471-571): alice places 1,001 offers, each in its own
    /// book (gw's AAA, BAA, ... for 1 XRP); deleting her is tefTOO_BIG. She cancels the first, and the delete then
    /// succeeds: her root, her directory and every offer are gone.
    #[test]
    fn too_many_offers() {
        let st = base();
        let mut sb = Sandbox::new(&st);
        let offer_seq0 = 2u32;
        let mut code = *b"AAA";
        let mut offers = Vec::new();
        for i in 0..1001u32 {
            let seq = offer_seq0 + i;
            let mut c = [0u8; 20];
            c[12..15].copy_from_slice(&code);
            let create = TxFields {
                account: ALICE,
                tx_type: "OfferCreate".to_string(),
                fee: 10,
                sequence: seq,
                ticket_seq: None,
                last_ledger_seq: None,
                fields: json!({"TakerPays": {"currency": hex::encode_upper(c), "issuer": hex::encode(GW), "value": "1"},
                               "TakerGets": "1000000"}),
                inner_batch: false,
            };
            assert_eq!(crate::tx::offer::OfferCreateTransactor.do_apply(&create, &mut sb), TxResult::Success, "offer {i}");
            offers.push(keylet::offer_key(&ALICE, seq));
            // ++currency[0], carrying into [1] and [2] as the test does.
            code[0] += 1;
            if code[0] > b'Z' {
                code[0] = b'A';
                code[1] += 1;
            }
            if code[1] > b'Z' {
                code[1] = b'A';
                code[2] += 1;
            }
        }
        assert!(offers.iter().all(|k| sb.exists(k)));
        let root = get(&sb, &keylet::account_root_key(&ALICE)).unwrap();
        assert_eq!(root["OwnerCount"], json!(1001));
        // alice's directory: 32 entries a page, so pages 0 through 31.
        let dir = keylet::owner_dir_key(&ALICE);
        assert!(sb.exists(&dir) && sb.exists(&keylet::dir_page_key(&dir, 31)) && !sb.exists(&keylet::dir_page_key(&dir, 32)));

        crate::tx::reset_thread_state();
        assert_eq!(crate::tx::dispatch::apply_on_sandbox(&delete_tx(), &mut sb), (TxResult::TefTooBig, false));
        assert_eq!(get(&sb, &keylet::account_root_key(&ALICE)), Some(root));

        let cancel = TxFields {
            account: ALICE,
            tx_type: "OfferCancel".to_string(),
            fee: 10,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: json!({"OfferSequence": offer_seq0}),
            inner_batch: false,
        };
        assert_eq!(crate::tx::offer::OfferCancelTransactor.do_apply(&cancel, &mut sb), TxResult::Success);
        assert!(!sb.exists(&offers[0]));

        crate::tx::reset_thread_state();
        assert_eq!(crate::tx::dispatch::apply_on_sandbox(&delete_tx(), &mut sb), (TxResult::Success, true));
        assert!(!sb.exists(&keylet::account_root_key(&ALICE)));
        assert!(!sb.exists(&dir));
        assert!((1..=31).all(|p| !sb.exists(&keylet::dir_page_key(&dir, p))), "her former directory pages");
        assert!(offers.iter().all(|k| !sb.exists(k)), "her former offers");
    }
}
