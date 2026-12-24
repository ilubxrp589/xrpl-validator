//! Payment Channel transaction types: PaymentChannelCreate, PaymentChannelClaim,
//! PaymentChannelFund.
//!
//! Payment channels allow fast, off-ledger XRP transfers. The sender locks XRP
//! into a channel object, and the destination can claim from it using signed
//! authorizations. The sender can add more XRP to the channel.
//!
//! PaymentChannelCreate: Lock XRP into a new channel at pay_channel_key(account, sequence).
//! PaymentChannelClaim:  Claim XRP from a channel. If fully claimed, delete channel.
//! PaymentChannelFund:   Add more XRP to an existing channel.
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

use crate::tx::sponsor;
use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};
use crate::tx::alphanet::channels;

/// Extract a 20-byte account ID from a hex string field.
fn parse_account_id(val: &serde_json::Value) -> Option<[u8; 20]> {
    let hex_str = val.as_str()?;
    let bytes = hex::decode(hex_str).ok()?;
    if bytes.len() != 20 {
        return None;
    }
    let mut arr = [0u8; 20];
    arr.copy_from_slice(&bytes);
    Some(arr)
}

/// Extract an XRP amount in drops from a string or number value.
fn parse_drops(val: &serde_json::Value) -> Option<u64> {
    match val {
        serde_json::Value::String(s) => s.parse::<u64>().ok(),
        serde_json::Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

/// Whether `obj[field]` holds a weak Ed25519 key (`isWeakEd25519Key`,
/// PublicKey.cpp:213-241); false when absent or not hex.
fn weak_key(obj: &serde_json::Value, field: &str) -> bool {
    obj.get(field)
        .and_then(|v| v.as_str())
        .and_then(|h| hex::decode(h).ok())
        .is_some_and(|k| crate::ledger::preflight::is_weak_ed25519_key(&k))
}

/// A u64 directory hint stored as a JSON number or (rippled's format) an
/// unpadded hex string.
fn parse_hint(v: Option<&serde_json::Value>) -> Option<u64> {
    v.and_then(|v| {
        v.as_u64().or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
    })
}

/// `isChannelExpired` (PaymentChannelHelpers.cpp:89): a PRESENT time field the
/// parent close time has passed. fixCleanup3_2_0's `after()` compare is STRICT
/// (`close > t`) — unlike offer `hasExpired`'s inclusive `>=`. A present zero
/// is expired (rippled tests field presence, not value).
/// Whether a ledger entry read at a transaction's `Channel` is a PayChannel.
/// rippled reads the channel through `Keylet(ltPAYCHAN, Channel)`, and a
/// typed keylet finds nothing at a key that holds another entry type
/// (`Keylet::check`, Keylet.cpp:10-23).
fn is_pay_channel(entry: &serde_json::Value) -> bool {
    entry.get("LedgerEntryType").and_then(|t| t.as_str()) == Some("PayChannel")
}

pub(crate) fn is_channel_expired(sandbox: &Sandbox, t: Option<u64>) -> bool {
    t.is_some_and(|t| (sandbox.base().header.close_time as u64) > t)
}

/// `closeChannel` (PaymentChannelHelpers.cpp:26): unlink the channel from the
/// SOURCE's owner directory (keep_root=true, rippled passes keepRoot), and
/// from the DESTINATION's when sfDestinationNode is present (channels made
/// after fixPayChanRecipientOwnerDir live in both); refund Amount − Balance to
/// the source; OwnerCount −1 on the source only; erase the channel.
pub(crate) fn close_channel(
    sandbox: &mut Sandbox,
    channel_key: &xrpl_core::types::Hash256,
    channel: &serde_json::Value,
) -> TxResult {
    let Some(src) = channel.get("Account").and_then(parse_account_id) else {
        return TxResult::Malformed;
    };
    let owner_node = parse_hint(channel.get("OwnerNode"));
    crate::ledger::directory::owner_dir_remove(sandbox, &src, channel_key, owner_node, true);
    if channel.get("DestinationNode").is_some() {
        if let Some(dst) = channel.get("Destination").and_then(parse_account_id) {
            let hint = parse_hint(channel.get("DestinationNode"));
            crate::ledger::directory::owner_dir_remove(sandbox, &dst, channel_key, hint, true);
        }
    }
    let amount = channel.get("Amount").and_then(parse_drops).unwrap_or(0);
    let balance = channel.get("Balance").and_then(parse_drops).unwrap_or(0);
    let src_key = keylet::account_root_key(&src);
    if let Some(mut acct) = sandbox
        .read(&src_key)
        .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
    {
        let bal = acct["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        acct["Balance"] =
            serde_json::Value::String((bal + amount.saturating_sub(balance)).to_string());
        sandbox.write(src_key, serde_json::to_vec(&acct).unwrap_or_default());
    }
    sponsor::gone(sandbox, &src, channel, 1);
    sandbox.delete(*channel_key);
    TxResult::Success
}

// ---------------------------------------------------------------------------
// PaymentChannelCreate
// ---------------------------------------------------------------------------

/// PaymentChannelCreate transactor — lock XRP into a new payment channel.
pub struct PaymentChannelCreateTransactor;

impl Transactor for PaymentChannelCreateTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "PaymentChannelCreate" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("Destination").is_none() {
            return TxResult::Malformed;
        }
        let amount = match tx.fields.get("Amount").and_then(|a| parse_drops(a)) {
            Some(a) => a,
            None => return TxResult::Malformed,
        };
        if amount == 0 {
            return TxResult::BadAmount;
        }
        TxResult::Success
    }

    /// fixCleanup3_5_0 (B-N3, ae2c8c62c, PaymentChannelCreate.cpp:69-70 at
    /// tag 3.5.0): a weak Ed25519 `PublicKey` is temMALFORMED. It is the
    /// last check of rippled's preflight (after `publicKeyType`, :66-67), so
    /// it follows ours.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        let basic = if channels::of_token(tx, rules) { self.preflight(&channels::as_xrp(tx)) } else { self.preflight(tx) };
        if !basic.is_success() {
            return basic;
        }
        if crate::ledger::amendments::fix_cleanup_3_5_0(rules) && weak_key(&tx.fields, "PublicKey") {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        if channels::of_token(tx, sandbox) {
            return channels::create_preclaim(tx, sandbox);
        }

        // Check sender has enough balance for Amount + fee
        if let Some(data) = sandbox.read(&acct_key) {
            if let Ok(acct) = serde_json::from_slice::<serde_json::Value>(&data) {
                let balance = acct["Balance"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let amount = tx.fields.get("Amount").and_then(|a| parse_drops(a)).unwrap_or(0);
                // F85 — PayChanCreate::preclaim (PayChan.cpp:205-218): the
                // reserve is for OwnerCount + 1 (the channel to be created);
                // balance < reserve is tecINSUFFICIENT_RESERVE, balance <
                // reserve + amount is tecUNFUNDED. #106703535 F44C919F: 1000
                // drops from an account below its next reserve — mainnet
                // refuses, we created the channel.
                // With Sponsor both are asked in doApply, after the destination's rules.
                if !sponsor::on(sandbox) {
                    let reserve = sponsor::reserve(sandbox, &acct, 1, 0);
                    if balance < reserve {
                        return TxResult::InsufficientReserve;
                    }
                    if balance < reserve.checked_add(amount).unwrap_or(u64::MAX) {
                        return TxResult::Unfunded;
                    }
                }
            }
        }

        // Destination must exist, and may insist on a tag.
        // `PaymentChannelCreate::preclaim` (:96-104): tecNO_DST, then
        // lsfDisallowIncomingPayChan -> tecNO_PERMISSION, then
        // lsfRequireDestTag with no DestinationTag -> tecDST_TAG_NEEDED.
        // Found by grepping every transactor that emits tecDST_TAG_NEEDED
        // after #106143718 showed EscrowCreate missing it: rippled has the
        // check in SEVEN transactors and we had it in two.
        // ⚠ No failing ledger pins THIS one — it is here because rippled's
        // condition is unambiguous and identical to the form already proven
        // in `check.rs`.
        if let Some(dest) = tx.fields.get("Destination").and_then(|d| parse_account_id(d)) {
            let dest_key = keylet::account_root_key(&dest);
            let Some(dst) = sandbox
                .read(&dest_key)
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            else {
                return TxResult::NoDst;
            };
            let dflags = dst["Flags"].as_u64().unwrap_or(0);
            // The flag test the comment above has always CLAIMED and the code
            // never made: a destination may refuse paychans outright, and that
            // ruling comes BEFORE the tag test
            // (PaymentChannelCreate.cpp:99-101).
            if dflags & 0x1000_0000 != 0 {
                return TxResult::NoPermission; // lsfDisallowIncomingPayChan
            }
            if dflags & 0x0002_0000 != 0 && tx.fields.get("DestinationTag").is_none() {
                return TxResult::DstTagNeeded; // lsfRequireDestTag
            }
            // A PSEUDO-ACCOUNT cannot receive a payment channel — same three
            // discriminators as everywhere else (`sfAMMID`, `sfVaultID`,
            // `sfLoanBrokerID`; AccountRootHelpers.cpp:194-208), and likewise
            // NOT amendment-gated because every write to those fields is.
            //
            // ⚠ ORDER DIFFERS FROM CheckCreate. There the pseudo test sits
            // BEFORE the tag test (CheckCreate.cpp:93-98); here it sits AFTER
            // it (PaymentChannelCreate.cpp:103-113). A pseudo-account
            // destination that also carries lsfRequireDestTag therefore yields
            // tecNO_PERMISSION for a Check and tecDST_TAG_NEEDED for a
            // PayChannel. Copying one transactor's order into the other is the
            // easy way to be wrong here.
            //
            // ⚠ No failing ledger pins this — it is the sibling of the escrow
            // rule (`8e48764`), written because rippled applies `isPseudoAccount`
            // in five places and we had implemented two.
            if crate::tx::misc::is_pseudo_root(&dst) {
                return TxResult::NoPermission;
            }
        } else {
            return TxResult::Malformed;
        }

        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        if channels::of_token(tx, sandbox) {
            return channels::create(tx, sandbox);
        }
        let amount = match tx.fields.get("Amount").and_then(|a| parse_drops(a)) {
            Some(a) => a,
            None => return TxResult::Malformed,
        };
        let dest = match tx.fields.get("Destination").and_then(|d| parse_account_id(d)) {
            Some(d) => d,
            None => return TxResult::Malformed,
        };

        // Deduct Amount from sender
        let sender_key = keylet::account_root_key(&tx.account);
        let sender_data = match sandbox.read(&sender_key) {
            Some(d) => d,
            None => return TxResult::NoAccount,
        };
        let mut sender_acct: serde_json::Value = match serde_json::from_slice(&sender_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };

        let sender_balance = sender_acct["Balance"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        // fixPayChanCancelAfter: a CancelAfter already past at create time is
        // refused outright (tecEXPIRED) — checked before any state moves.
        // It used to sit AFTER the debit below, which only the pipeline's
        // tec rollback hid; a tecEXPIRED now keeps its erasures (finding
        // 245), so nothing may be written ahead of this verdict.
        if let Some(ca) = tx.fields.get("CancelAfter").and_then(|v| v.as_u64()) {
            if (sandbox.base().header.close_time as u64) > ca {
                return TxResult::Expired;
            }
        }

        let by = sponsor::payer(tx, &tx.account);
        if sponsor::on(sandbox) {
            // Who pays for the channel must hold the reserve; its XRP is the sender's own, who keeps their own reserve.
            if let Err(short) = sponsor::affords(sandbox, tx, 1, TxResult::InsufficientReserve) {
                return short;
            }
            let own = sponsor::reserve(sandbox, &sender_acct, i64::from(by.is_none()), 0);
            if sender_balance.saturating_add(tx.account_fee()) < own.saturating_add(amount) {
                return TxResult::Unfunded;
            }
        }
        // Preclaim has seen that there was enough before the fee. Finding 447: when a fee above the reserve has taken it, the balance goes below
        // zero and the invariants say so (XRPBalanceChecks): tecINVARIANT_FAILED, the fee and nothing else.
        let Some(left) = sender_balance.checked_sub(amount) else {
            return TxResult::InvariantFailed;
        };
        sender_acct["Balance"] = serde_json::Value::String(left.to_string());

        sandbox.write(sender_key, serde_json::to_vec(&sender_acct).unwrap());
        sponsor::owner_count(sandbox, &tx.account, by, 1);

        // Create PayChannel object. keylet::payChan hashes src || DST || seq.
        let seq = if tx.uses_ticket() {
            tx.ticket_seq.unwrap_or(0)
        } else {
            tx.sequence
        };
        let channel_key = keylet::pay_channel_key(&tx.account, &dest, seq);

        // The channel lives in BOTH owner directories (the destination's via
        // fixPayChanRecipientOwnerDir), and the object stores both hints —
        // closeChannel unlinks through them. Same rule the offer hints fix
        // established: an object WE create must carry everything a later tx
        // reads off a hydrated one.
        let owner_node =
            crate::ledger::directory::owner_dir_insert(sandbox, &tx.account, &channel_key);
        let dest_node = crate::ledger::directory::owner_dir_insert(sandbox, &dest, &channel_key);

        let mut channel_obj = serde_json::json!({
            "LedgerEntryType": "PayChannel",
            "Flags": 0,
            "Account": hex::encode(tx.account),
            "Destination": hex::encode(dest),
            "Amount": amount.to_string(),
            "Balance": "0",
            "Sequence": seq,
            "OwnerNode": format!("{owner_node:x}"),
            "DestinationNode": format!("{dest_node:x}"),
        });
        if let Some(sd) = tx.fields.get("SettleDelay") {
            channel_obj["SettleDelay"] = sd.clone();
        }
        if let Some(pk) = tx.fields.get("PublicKey") {
            channel_obj["PublicKey"] = pk.clone();
        }
        for f in ["CancelAfter", "SourceTag", "DestinationTag"] {
            if let Some(v) = tx.fields.get(f) {
                channel_obj[f] = v.clone();
            }
        }
        sponsor::mark(&mut channel_obj, "Sponsor", by);
        sandbox.write(channel_key, serde_json::to_vec(&channel_obj).unwrap());

        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// PaymentChannelClaim
// ---------------------------------------------------------------------------

/// PaymentChannelClaim transactor — claim XRP from a payment channel.
/// If the channel is fully claimed, it is deleted.
pub struct PaymentChannelClaimTransactor;

impl Transactor for PaymentChannelClaimTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "PaymentChannelClaim" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        // fixCleanup3_2_0: an all-zero Channel is malformed.
        match tx.fields.get("Channel").and_then(|v| v.as_str()) {
            None => return TxResult::Malformed,
            Some(s) if s.chars().all(|c| c == '0') => return TxResult::Malformed,
            _ => {}
        }
        // Balance/Amount must be XRP and positive; Balance may not exceed
        // Amount (PaymentChannelClaim.cpp preflight). A non-string amount
        // JSON is an IOU — not XRP.
        let bal = tx.fields.get("Balance");
        let amt = tx.fields.get("Amount");
        for v in [bal, amt].into_iter().flatten() {
            match parse_drops(v) {
                Some(d) if d > 0 && v.is_string() => {}
                _ => return TxResult::BadAmount,
            }
        }
        if let (Some(b), Some(a)) = (bal.and_then(parse_drops), amt.and_then(parse_drops)) {
            if b > a {
                return TxResult::BadAmount;
            }
        }
        let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        if flags & 0x0001_0000 != 0 && flags & 0x0002_0000 != 0 {
            return TxResult::Malformed; // tfRenew + tfClose together
        }
        // A Signature requires both PublicKey and Balance. The signature
        // itself is NOT re-verified: every replayed tx already passed
        // mainnet validation, and preflight crypto cannot change the meta.
        if tx.fields.get("Signature").is_some()
            && (tx.fields.get("PublicKey").is_none() || bal.is_none())
        {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    /// fixCleanup3_5_0's two preflight arms (PaymentChannelClaim.cpp at tag
    /// 3.5.0), both temMALFORMED:
    /// - B-N2 (1ab0d4220, :64-66): a `PublicKey` without a `Signature` —
    ///   before, the key was ignored;
    /// - B-N3 (ae2c8c62c, :87-88): with a `Signature`, a weak Ed25519
    ///   `PublicKey` (after `publicKeyType`, before the signature check).
    ///
    /// rippled runs them after the tfClose/tfRenew check and inside the
    /// Signature branch; every check of ours comes earlier in rippled's order
    /// or is the Signature branch's own temMALFORMED, which cannot fail
    /// together with B-N2 (one needs a Signature, the other its absence).
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        let basic = if channels::enabled(rules) { self.preflight(&channels::as_xrp(tx)) } else { self.preflight(tx) };
        if !basic.is_success() {
            return basic;
        }
        if crate::ledger::amendments::fix_cleanup_3_5_0(rules) {
            let has_sig = tx.fields.get("Signature").is_some();
            if tx.fields.get("PublicKey").is_some() && !has_sig {
                return TxResult::Malformed;
            }
            if has_sig && weak_key(&tx.fields, "PublicKey") {
                return TxResult::Malformed;
            }
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        // fixCleanup3_5_0 (B-N4, ae2c8c62c, PaymentChannelClaim.cpp:106-120 at
        // tag 3.5.0), ahead of the Credentials checks: with a `Signature`, a
        // channel that is not there is tecNO_TARGET (before: doApply's
        // tecNO_TARGET, or a credentials tec first), and a channel whose stored
        // `PublicKey` is a weak Ed25519 key is tecNO_PERMISSION — a claim on a
        // channel made with a weak key before the amendment is refused.
        // `view.read(Keylet(ltPAYCHAN, …))`: another entry type reads as absent.
        if tx.fields.get("Signature").is_some() && crate::ledger::amendments::fix_cleanup_3_5_0(sandbox) {
            let channel = tx
                .fields
                .get("Channel")
                .and_then(|v| v.as_str())
                .and_then(|h| hex::decode(h).ok())
                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                .and_then(|k| sandbox.read(&xrpl_core::types::Hash256(k)))
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                .filter(|c| c.get("LedgerEntryType").and_then(|t| t.as_str()) == Some("PayChannel"));
            match channel {
                None => return TxResult::NoTarget,
                Some(c) if weak_key(&c, "PublicKey") => return TxResult::NoPermission,
                Some(_) => {}
            }
        }
        // Finding 349: `credentials::valid` (PaymentChannelClaim.cpp:97-104).
        let cv = crate::tx::credential::credentials_valid(sandbox, tx, &tx.account);
        if cv != TxResult::Success {
            return cv;
        }
        if channels::enabled(sandbox) {
            return channels::claim_preclaim(tx, sandbox);
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        if let Some(done) = channels::claim(tx, sandbox) {
            return done;
        }
        // Decode Channel (hex of the 32-byte keylet)
        let channel_hex = match tx.fields.get("Channel").and_then(|v| v.as_str()) {
            Some(s) => s,
            None => return TxResult::Malformed,
        };
        let channel_bytes = match hex::decode(channel_hex) {
            Ok(b) if b.len() == 32 => b,
            _ => return TxResult::Malformed,
        };
        let mut channel_key_arr = [0u8; 32];
        channel_key_arr.copy_from_slice(&channel_bytes);
        let channel_key = xrpl_core::types::Hash256(channel_key_arr);

        // Read the PayChannel object. Claim's missing-channel code is
        // tecNO_TARGET (Fund's is tecNO_ENTRY — rippled keeps them distinct).
        let channel_data = match sandbox.read(&channel_key) {
            Some(d) => d,
            None => return TxResult::NoTarget,
        };
        let mut channel: serde_json::Value = match serde_json::from_slice(&channel_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };
        // `peek(Keylet(ltPAYCHAN, Channel))` (PaymentChannelClaim.cpp:134-138)
        // is typed: another entry at the key is no channel (Keylet.cpp:10-23).
        if !is_pay_channel(&channel) {
            return TxResult::NoTarget;
        }

        let dest = match channel.get("Destination").and_then(parse_account_id) {
            Some(d) => d,
            None => return TxResult::Malformed,
        };
        let creator = match channel.get("Account").and_then(parse_account_id) {
            Some(c) => c,
            None => return TxResult::Malformed,
        };

        // EXPIRY FIRST, before the permission gate: ANY claimant — even a
        // stranger to the channel — closes an expired one
        // (PaymentChannelClaim.cpp:123-127).
        let cancel_after = channel.get("CancelAfter").and_then(|v| v.as_u64());
        let cur_expiration = channel.get("Expiration").and_then(|v| v.as_u64());
        if is_channel_expired(sandbox, cancel_after) || is_channel_expired(sandbox, cur_expiration)
        {
            return close_channel(sandbox, &channel_key, &channel);
        }

        if tx.account != dest && tx.account != creator {
            return TxResult::NoPermission;
        }

        // Balance arm — only when the tx carries one. A pure tfClose/tfRenew
        // claim has no Balance at all (A4E67EFD: Flags=131072, nothing else).
        if tx.fields.get("Balance").is_some() {
            let req_balance = match tx.fields.get("Balance").and_then(parse_drops) {
                Some(b) => b,
                None => return TxResult::Malformed,
            };
            let chan_balance = channel.get("Balance").and_then(parse_drops).unwrap_or(0);
            let chan_funds = channel.get("Amount").and_then(parse_drops).unwrap_or(0);
            let has_sig = tx.fields.get("Signature").is_some();

            // The destination may only claim WITH a channel authorization;
            // a signature must be by the CHANNEL's key (both tecNO_PERMISSION
            // under fixCleanup3_2_0; pre-fix they were tem codes).
            if tx.account == dest && !has_sig {
                return TxResult::NoPermission;
            }
            if has_sig {
                let tx_pk = tx.fields.get("PublicKey").and_then(|v| v.as_str()).unwrap_or("");
                if !channels::key_of(sandbox, &channel, tx_pk) {
                    return TxResult::NoPermission;
                }
            }

            if req_balance > chan_funds {
                return TxResult::UnfundedPayment;
            }
            if req_balance <= chan_balance {
                // nothing newly requested
                return TxResult::UnfundedPayment;
            }

            let dest_key = keylet::account_root_key(&dest);
            let Some(mut dest_acct) = sandbox
                .read(&dest_key)
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            else {
                return TxResult::NoDst;
            };

            // verifyDepositPreauth (PaymentChannelClaim.cpp:167) — finding
            // 356's shared port: by-account preauth, credential-named preauth,
            // expired-credential cleanup.
            {
                let r = crate::tx::misc::verify_deposit_preauth(sandbox, tx, &tx.account, &dest, &dest_acct);
                if !matches!(r, TxResult::Success) {
                    return r;
                }
            }

            channel["Balance"] = serde_json::Value::String(req_balance.to_string());
            let dbal =
                dest_acct["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            dest_acct["Balance"] =
                serde_json::Value::String((dbal + (req_balance - chan_balance)).to_string());
            sandbox.write(dest_key, serde_json::to_vec(&dest_acct).unwrap_or_default());
            sandbox.write(channel_key, serde_json::to_vec(&channel).unwrap_or_default());
        }

        let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);

        if flags & 0x0001_0000 != 0 {
            // tfRenew: source only; clears any scheduled Expiration.
            if creator != tx.account {
                return TxResult::NoPermission;
            }
            if let Some(o) = channel.as_object_mut() {
                o.remove("Expiration");
            }
            sandbox.write(channel_key, serde_json::to_vec(&channel).unwrap_or_default());
        }

        if flags & 0x0002_0000 != 0 {
            // tfClose: immediate when the receiver asks or the channel is dry
            // (Balance == Amount, AFTER any Balance arm above); otherwise
            // schedule Expiration = parentCloseTime + SettleDelay, taking the
            // EARLIER of that and any existing Expiration.
            let chan_balance = channel.get("Balance").and_then(parse_drops).unwrap_or(0);
            let chan_funds = channel.get("Amount").and_then(parse_drops).unwrap_or(0);
            if dest == tx.account || chan_balance == chan_funds {
                return close_channel(sandbox, &channel_key, &channel);
            }
            let settle_delay = channel.get("SettleDelay").and_then(|v| v.as_u64()).unwrap_or(0);
            // saturatingAdd clamps at u32::MAX under fixCleanup3_2_0.
            let settle_exp = ((sandbox.base().header.close_time as u64) + settle_delay)
                .min(u32::MAX as u64);
            let cur = channel.get("Expiration").and_then(|v| v.as_u64());
            if cur.is_none() || cur.is_some_and(|c| c > settle_exp) {
                channel["Expiration"] = serde_json::Value::Number(settle_exp.into());
                sandbox.write(channel_key, serde_json::to_vec(&channel).unwrap_or_default());
            }
        }

        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// PaymentChannelFund
// ---------------------------------------------------------------------------

/// PaymentChannelFund transactor — add more XRP to an existing payment channel.
pub struct PaymentChannelFundTransactor;

impl Transactor for PaymentChannelFundTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "PaymentChannelFund" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("Channel").is_none() {
            return TxResult::Malformed;
        }
        let amount = match tx.fields.get("Amount").and_then(|a| parse_drops(a)) {
            Some(a) => a,
            None => return TxResult::Malformed,
        };
        if amount == 0 {
            return TxResult::BadAmount;
        }
        TxResult::Success
    }

    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if channels::enabled(rules) { self.preflight(&channels::as_xrp(tx)) } else { self.preflight(tx) }
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        if channels::enabled(sandbox) {
            return channels::fund_preclaim(tx, sandbox);
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        if let Some(done) = channels::fund(tx, sandbox) {
            return done;
        }
        let add_amount = match tx.fields.get("Amount").and_then(|a| parse_drops(a)) {
            Some(a) => a,
            None => return TxResult::Malformed,
        };

        // Decode Channel
        let channel_hex = match tx.fields.get("Channel").and_then(|v| v.as_str()) {
            Some(s) => s,
            None => return TxResult::Malformed,
        };
        let channel_bytes = match hex::decode(channel_hex) {
            Ok(b) if b.len() == 32 => b,
            _ => return TxResult::Malformed,
        };
        let mut channel_key_arr = [0u8; 32];
        channel_key_arr.copy_from_slice(&channel_bytes);
        let channel_key = xrpl_core::types::Hash256(channel_key_arr);

        // Read channel
        let channel_data = match sandbox.read(&channel_key) {
            Some(d) => d,
            None => return TxResult::NoEntry,
        };
        let mut channel: serde_json::Value = match serde_json::from_slice(&channel_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };
        // Typed, as in Claim (PaymentChannelFund.cpp:46-49).
        if !is_pay_channel(&channel) {
            return TxResult::NoEntry;
        }

        // EXPIRY FIRST (PaymentChannelFund.cpp): funding an expired channel
        // closes it instead — from ANY sender, before the owner-only gate.
        let cancel_after = channel.get("CancelAfter").and_then(|v| v.as_u64());
        let cur_expiration = channel.get("Expiration").and_then(|v| v.as_u64());
        if is_channel_expired(sandbox, cancel_after) || is_channel_expired(sandbox, cur_expiration)
        {
            return close_channel(sandbox, &channel_key, &channel);
        }

        // Only the channel creator can fund it or extend it
        let creator = match channel.get("Account").and_then(parse_account_id) {
            Some(c) => c,
            None => return TxResult::Malformed,
        };
        if creator != tx.account {
            return TxResult::NoPermission;
        }

        // Optional Expiration extension: may not come below
        // min(parentCloseTime + SettleDelay, current Expiration) — violation
        // is tecNO_PERMISSION under fixCleanup3_2_0 (was temBAD_EXPIRATION).
        if let Some(new_exp) = tx.fields.get("Expiration").and_then(|v| v.as_u64()) {
            let settle_delay = channel.get("SettleDelay").and_then(|v| v.as_u64()).unwrap_or(0);
            let mut min_exp = ((sandbox.base().header.close_time as u64) + settle_delay)
                .min(u32::MAX as u64);
            if let Some(c) = cur_expiration {
                if c < min_exp {
                    min_exp = c;
                }
            }
            if new_exp < min_exp {
                return TxResult::NoPermission;
            }
            channel["Expiration"] = serde_json::Value::Number(new_exp.into());
            sandbox.write(channel_key, serde_json::to_vec(&channel).unwrap_or_default());
        }

        // Reserve then funds (PaymentChannelFund.cpp): balance < reserve is
        // tecINSUFFICIENT_RESERVE; balance < reserve + amount is tecUNFUNDED.
        let sender_key = keylet::account_root_key(&tx.account);
        let sender_data = match sandbox.read(&sender_key) {
            Some(d) => d,
            None => return TxResult::NoAccount,
        };
        let mut sender_acct: serde_json::Value = match serde_json::from_slice(&sender_data) {
            Ok(v) => v,
            Err(_) => return TxResult::Malformed,
        };

        let sender_balance = sender_acct["Balance"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if let Err(short) = sponsor::check(sandbox, tx, &tx.account, sender_balance, sponsor::payer(tx, &tx.account), 0, 0, TxResult::InsufficientReserve) {
            return short;
        }
        let reserve = sponsor::reserve(sandbox, &sender_acct, 0, 0);
        if sender_balance < reserve.saturating_add(add_amount) {
            return TxResult::Unfunded;
        }

        // Funding a channel whose destination is gone is refused.
        if let Some(dst) = channel.get("Destination").and_then(parse_account_id) {
            if !sandbox.exists(&keylet::account_root_key(&dst)) {
                return TxResult::NoDst;
            }
        }

        sender_acct["Balance"] =
            serde_json::Value::String((sender_balance - add_amount).to_string());
        sandbox.write(sender_key, serde_json::to_vec(&sender_acct).unwrap());

        // Increase channel Amount (checked to prevent overflow)
        let channel_amount = channel.get("Amount")
            .and_then(|a| parse_drops(a))
            .unwrap_or(0);
        let new_channel_amount = match channel_amount.checked_add(add_amount) {
            Some(a) => a,
            None => return TxResult::Malformed,
        };
        channel["Amount"] =
            serde_json::Value::String(new_channel_amount.to_string());
        sandbox.write(channel_key, serde_json::to_vec(&channel).unwrap());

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

    fn make_state_with_accounts(
        accounts: &[(&[u8; 20], u64)],
    ) -> LedgerState {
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
            state
                .state_map
                .insert(key, serde_json::to_vec(&acct).unwrap())
                .unwrap();
        }
        state
    }

    fn read_field_u64(sandbox: &Sandbox, account: &[u8; 20], field: &str) -> u64 {
        let key = keylet::account_root_key(account);
        let data = sandbox.read(&key).expect("account not found");
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        v[field]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| v[field].as_u64())
            .unwrap_or(0)
    }

    /// A destination may refuse payment channels outright, and a pseudo-account
    /// can never receive one (PaymentChannelCreate.cpp:99-113).
    ///
    /// ⚠ The ORDER differs from CheckCreate: there the pseudo test precedes the
    /// tag test, here it follows it. The third case pins that — a pseudo-account
    /// that ALSO requires a tag yields tecDST_TAG_NEEDED for a PayChannel, where
    /// a Check would yield tecNO_PERMISSION.
    #[test]
    fn pay_channel_create_refused_by_flag_and_by_pseudo_account() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let tx = TxFields {
            account: sender,
            tx_type: "PaymentChannelCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "Amount": "10000000",
                "PublicKey": "030FBA552C9626B1DECA8CFAD9F2121DCA55C1066928210397EDCF4F625F6E272C",
            }),
            inner_batch: false,
        };
        let build = |mutate: &dyn Fn(&mut serde_json::Value)| {
            let state = make_state_with_accounts(&[(&sender, 50_000_000), (&dest, 10_000_000)]);
            let dkey = keylet::account_root_key(&dest);
            let mut acct: serde_json::Value =
                serde_json::from_slice(state.state_map.lookup(&dkey).unwrap()).unwrap();
            mutate(&mut acct);
            let mut state = state;
            state.state_map.insert(dkey, serde_json::to_vec(&acct).unwrap()).unwrap();
            state
        };

        // Control: an ordinary destination still accepts a channel.
        let plain = build(&|_| {});
        assert_eq!(
            PaymentChannelCreateTransactor.preclaim(&tx, &Sandbox::new(&plain)),
            TxResult::Success,
            "an ordinary destination must still accept a payment channel"
        );

        // lsfDisallowIncomingPayChan (0x10000000).
        let refuses = build(&|a| a["Flags"] = serde_json::json!(0x1000_0000u64));
        assert_eq!(
            PaymentChannelCreateTransactor.preclaim(&tx, &Sandbox::new(&refuses)),
            TxResult::NoPermission,
            "lsfDisallowIncomingPayChan must refuse the channel"
        );

        // Each pseudo-account discriminator alone is enough.
        for f in ["AMMID", "VaultID", "LoanBrokerID", "OptionPairID", "ContractID"] {
            let pseudo = build(&|a| a[f] = serde_json::json!(hex::encode_upper([0xABu8; 32])));
            assert_eq!(
                PaymentChannelCreateTransactor.preclaim(&tx, &Sandbox::new(&pseudo)),
                TxResult::NoPermission,
                "a destination carrying {f} is a pseudo-account and cannot receive a channel"
            );
        }

        // ORDER: the tag test runs FIRST here, unlike CheckCreate.
        let both = build(&|a| {
            a["Flags"] = serde_json::json!(0x0002_0000u64);
            a["AMMID"] = serde_json::json!(hex::encode_upper([0xABu8; 32]));
        });
        assert_eq!(
            PaymentChannelCreateTransactor.preclaim(&tx, &Sandbox::new(&both)),
            TxResult::DstTagNeeded,
            "lsfRequireDestTag outranks the pseudo-account test for a PayChannel"
        );
    }

    #[test]
    fn pay_channel_create_and_partial_claim() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let state = make_state_with_accounts(&[(&sender, 50_000_000), (&dest, 10_000_000)]);

        let mut sandbox = Sandbox::new(&state);

        // Create a payment channel with 10 XRP
        let create_tx = TxFields {
            account: sender,
            tx_type: "PaymentChannelCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "Amount": "10000000",
                "PublicKey": "030FBA552C9626B1DECA8CFAD9F2121DCA55C1066928210397EDCF4F625F6E272C",
            }),
            inner_batch: false,
        };

        assert_eq!(PaymentChannelCreateTransactor.preflight(&create_tx), TxResult::Success);
        assert_eq!(PaymentChannelCreateTransactor.preclaim(&create_tx, &sandbox), TxResult::Success);
        assert_eq!(PaymentChannelCreateTransactor.do_apply(&create_tx, &mut sandbox), TxResult::Success);

        // Sender balance: 50M - 10M = 40M
        assert_eq!(read_field_u64(&sandbox, &sender, "Balance"), 40_000_000);
        // OwnerCount should be 1
        assert_eq!(read_field_u64(&sandbox, &sender, "OwnerCount"), 1);

        // Channel should exist
        let channel_key = keylet::pay_channel_key(&sender, &dest, 1);
        assert!(sandbox.exists(&channel_key));

        // Partial claim — claim 3 XRP from the 10 XRP channel
        let channel_hex = hex::encode(channel_key.0);
        let claim_tx = TxFields {
            account: dest,
            tx_type: "PaymentChannelClaim".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Channel": channel_hex,
                "Balance": "3000000",
                "PublicKey": "030FBA552C9626B1DECA8CFAD9F2121DCA55C1066928210397EDCF4F625F6E272C",
                "Signature": "DEADBEEF",
            }),
            inner_batch: false,
        };

        assert_eq!(PaymentChannelClaimTransactor.preflight(&claim_tx), TxResult::Success);
        assert_eq!(PaymentChannelClaimTransactor.preclaim(&claim_tx, &sandbox), TxResult::Success);
        assert_eq!(PaymentChannelClaimTransactor.do_apply(&claim_tx, &mut sandbox), TxResult::Success);

        // Dest balance: 10M + 3M = 13M
        assert_eq!(read_field_u64(&sandbox, &dest, "Balance"), 13_000_000);
        // Channel should still exist (partially claimed)
        assert!(sandbox.exists(&channel_key));

        // Read channel to verify Balance updated
        let ch_data = sandbox.read(&channel_key).unwrap();
        let ch: serde_json::Value = serde_json::from_slice(&ch_data).unwrap();
        assert_eq!(ch["Balance"].as_str().unwrap(), "3000000");
        assert_eq!(ch["Amount"].as_str().unwrap(), "10000000");
    }

    #[test]
    fn pay_channel_full_claim_deletes_channel() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let state = make_state_with_accounts(&[(&sender, 50_000_000), (&dest, 10_000_000)]);

        let mut sandbox = Sandbox::new(&state);

        // Create channel with 5 XRP
        let create_tx = TxFields {
            account: sender,
            tx_type: "PaymentChannelCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "Amount": "5000000",
                "PublicKey": "030FBA552C9626B1DECA8CFAD9F2121DCA55C1066928210397EDCF4F625F6E272C",
            }),
            inner_batch: false,
        };
        PaymentChannelCreateTransactor.do_apply(&create_tx, &mut sandbox);

        let channel_key = keylet::pay_channel_key(&sender, &dest, 1);
        let channel_hex = hex::encode(channel_key.0);

        // Fully claim the channel
        let claim_tx = TxFields {
            account: dest,
            tx_type: "PaymentChannelClaim".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Channel": channel_hex,
                "Balance": "5000000",
                "PublicKey": "030FBA552C9626B1DECA8CFAD9F2121DCA55C1066928210397EDCF4F625F6E272C",
                "Signature": "DEADBEEF",
                // Full claims do NOT delete the channel by themselves —
                // deletion needs tfClose (receiver ⇒ immediate) or expiry.
                "Flags": 131072u64,
            }),
            inner_batch: false,
        };

        assert_eq!(PaymentChannelClaimTransactor.do_apply(&claim_tx, &mut sandbox), TxResult::Success);

        // Channel should be deleted
        assert!(!sandbox.exists(&channel_key));
        // Dest balance: 10M + 5M = 15M
        assert_eq!(read_field_u64(&sandbox, &dest, "Balance"), 15_000_000);
        // Sender OwnerCount back to 0
        assert_eq!(read_field_u64(&sandbox, &sender, "OwnerCount"), 0);
    }

    #[test]
    fn pay_channel_fund_increases_amount() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let state = make_state_with_accounts(&[(&sender, 50_000_000), (&dest, 10_000_000)]);

        let mut sandbox = Sandbox::new(&state);

        // Create channel with 5 XRP
        let create_tx = TxFields {
            account: sender,
            tx_type: "PaymentChannelCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "Amount": "5000000",
            }),
            inner_batch: false,
        };
        PaymentChannelCreateTransactor.do_apply(&create_tx, &mut sandbox);

        // Sender balance: 50M - 5M = 45M
        assert_eq!(read_field_u64(&sandbox, &sender, "Balance"), 45_000_000);

        let channel_key = keylet::pay_channel_key(&sender, &dest, 1);
        let channel_hex = hex::encode(channel_key.0);

        // Fund the channel with 3 more XRP
        let fund_tx = TxFields {
            account: sender,
            tx_type: "PaymentChannelFund".to_string(),
            fee: 12,
            sequence: 2,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Channel": channel_hex,
                "Amount": "3000000",
            }),
            inner_batch: false,
        };

        assert_eq!(PaymentChannelFundTransactor.preflight(&fund_tx), TxResult::Success);
        assert_eq!(PaymentChannelFundTransactor.preclaim(&fund_tx, &sandbox), TxResult::Success);
        assert_eq!(PaymentChannelFundTransactor.do_apply(&fund_tx, &mut sandbox), TxResult::Success);

        // Sender balance: 45M - 3M = 42M
        assert_eq!(read_field_u64(&sandbox, &sender, "Balance"), 42_000_000);

        // Channel Amount should be 5M + 3M = 8M
        let ch_data = sandbox.read(&channel_key).unwrap();
        let ch: serde_json::Value = serde_json::from_slice(&ch_data).unwrap();
        assert_eq!(ch["Amount"].as_str().unwrap(), "8000000");
    }

    #[test]
    fn pay_channel_fund_wrong_party() {
        let sender = [0x01u8; 20];
        let dest = [0x02u8; 20];
        let state = make_state_with_accounts(&[(&sender, 50_000_000), (&dest, 10_000_000)]);

        let mut sandbox = Sandbox::new(&state);

        // Create channel
        let create_tx = TxFields {
            account: sender,
            tx_type: "PaymentChannelCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Destination": hex::encode(dest),
                "Amount": "5000000",
            }),
            inner_batch: false,
        };
        PaymentChannelCreateTransactor.do_apply(&create_tx, &mut sandbox);

        let channel_key = keylet::pay_channel_key(&sender, &dest, 1);
        let channel_hex = hex::encode(channel_key.0);

        // Destination tries to fund — should fail (only creator can fund)
        let fund_tx = TxFields {
            account: dest,
            tx_type: "PaymentChannelFund".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Channel": channel_hex,
                "Amount": "3000000",
            }),
            inner_batch: false,
        };

        assert_eq!(
            PaymentChannelFundTransactor.do_apply(&fund_tx, &mut sandbox),
            TxResult::NoPermission
        );
    }

    /// fixCleanup3_5_0's payment-channel arms (3.5.0 final): B-N2, B-N3 on
    /// both transactors, B-N4. The whole pipeline (`apply_on_sandbox`):
    /// (result, applied).
    mod cleanup350 {
        use super::*;
        use crate::ledger::amendments as am;
        use crate::ledger::preflight::ED25519_SMALL_ORDER_POINTS;

        const SRC: [u8; 20] = [0x01; 20];
        const DST: [u8; 20] = [0x02; 20];
        const GOOD: &str = "030FBA552C9626B1DECA8CFAD9F2121DCA55C1066928210397EDCF4F625F6E272C";

        fn weak(i: usize) -> String {
            hex::encode_upper(ED25519_SMALL_ORDER_POINTS[i])
        }

        /// y = p (2^255 − 19): not listed, not reduced.
        fn unreduced() -> String {
            let mut k = [0xFFu8; 33];
            k[0] = 0xED;
            k[1] = 0xED;
            k[32] = 0x7F;
            hex::encode_upper(k)
        }

        /// Mainnet's fixCleanup3_2_0 and Credentials, plus fixCleanup3_5_0 when `fix`.
        fn state(fix: bool) -> LedgerState {
            let mut st = make_state_with_accounts(&[(&SRC, 50_000_000), (&DST, 10_000_000)]);
            let mut ids = vec![am::FIX_CLEANUP_3_2_0, am::CREDENTIALS];
            if fix {
                ids.push(am::FIX_CLEANUP_3_5_0);
            }
            let obj = serde_json::json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": ids});
            st.state_map.insert(keylet::amendments_key(), serde_json::to_vec(&obj).unwrap()).unwrap();
            st
        }

        /// SRC's 10 XRP channel to DST, made with `pk` (as a channel created
        /// before the amendment may have been).
        fn with_channel(st: &mut LedgerState, pk: &str) -> Hash256 {
            let key = keylet::pay_channel_key(&SRC, &DST, 1);
            let ch = serde_json::json!({
                "LedgerEntryType": "PayChannel", "Flags": 0, "Account": hex::encode(SRC),
                "Destination": hex::encode(DST), "Amount": "10000000", "Balance": "0", "Sequence": 1,
                "SettleDelay": 100, "PublicKey": pk, "OwnerNode": "0", "DestinationNode": "0",
            });
            st.state_map.insert(key, serde_json::to_vec(&ch).unwrap()).unwrap();
            key
        }

        fn tx(account: [u8; 20], tx_type: &str, fields: serde_json::Value) -> TxFields {
            TxFields {
                account,
                tx_type: tx_type.to_string(),
                fee: 12,
                sequence: 1,
                ticket_seq: None,
                last_ledger_seq: None,
                fields,
                inner_batch: false,
            }
        }

        /// DST claims 3 XRP with a channel authorization signed by `pk`.
        fn signed_claim(channel: &Hash256, pk: &str) -> TxFields {
            tx(DST, "PaymentChannelClaim", serde_json::json!({
                "Channel": hex::encode_upper(channel.0), "Balance": "3000000", "PublicKey": pk, "Signature": "DEADBEEF",
            }))
        }

        fn apply(st: &LedgerState, t: &TxFields) -> (TxResult, bool) {
            let mut sb = Sandbox::new(st);
            crate::tx::dispatch::apply_on_sandbox(t, &mut sb)
        }

        /// B-N3: PaymentChannelCreate with a weak `PublicKey` (PaymentChannelCreate.cpp:69-70).
        #[test]
        fn a_channel_created_with_a_weak_key_is_malformed() {
            let create = |pk: &str| {
                tx(SRC, "PaymentChannelCreate", serde_json::json!({
                    "Destination": hex::encode(DST), "Amount": "10000000", "SettleDelay": 100, "PublicKey": pk,
                }))
            };
            for pk in (0..10).map(weak).chain([unreduced()]) {
                assert_eq!(apply(&state(false), &create(&pk)), (TxResult::Success, true), "{pk}: before");
                assert_eq!(apply(&state(true), &create(&pk)), (TxResult::Malformed, false), "{pk}: fixCleanup3_5_0");
            }
            for fix in [false, true] {
                assert_eq!(apply(&state(fix), &create(GOOD)), (TxResult::Success, true), "fix {fix}");
            }
        }

        /// B-N2: a `PublicKey` without a `Signature` (PaymentChannelClaim.cpp:64-66).
        /// AccountDelete_test.cpp (tag 3.5.0, 1ab0d4220) dropped the key from
        /// its tfClose claim for this reason.
        #[test]
        fn a_claim_with_a_public_key_but_no_signature_is_malformed() {
            let mut st0 = state(false);
            let mut st1 = state(true);
            let ch = with_channel(&mut st0, GOOD);
            with_channel(&mut st1, GOOD);
            let close = |pk: Option<&str>| {
                let mut f = serde_json::json!({"Channel": hex::encode_upper(ch.0), "Flags": 0x0002_0000u32});
                if let Some(pk) = pk {
                    f["PublicKey"] = serde_json::json!(pk);
                }
                tx(SRC, "PaymentChannelClaim", f)
            };
            assert_eq!(apply(&st0, &close(Some(GOOD))), (TxResult::Success, true), "before: the key is ignored");
            assert_eq!(apply(&st1, &close(Some(GOOD))), (TxResult::Malformed, false));
            for st in [&st0, &st1] {
                assert_eq!(apply(st, &close(None)), (TxResult::Success, true));
            }
        }

        /// B-N3: a signed claim naming a weak `PublicKey` (PaymentChannelClaim.cpp:87-88).
        /// Before the amendment it pays when the channel holds that key.
        #[test]
        fn a_signed_claim_with_a_weak_key_is_malformed() {
            for pk in [weak(0), weak(7), unreduced()] {
                let mut st0 = state(false);
                let mut st1 = state(true);
                let ch = with_channel(&mut st0, &pk);
                with_channel(&mut st1, &pk);
                assert_eq!(apply(&st0, &signed_claim(&ch, &pk)), (TxResult::Success, true), "{pk}: before");
                assert_eq!(apply(&st1, &signed_claim(&ch, &pk)), (TxResult::Malformed, false), "{pk}");
            }
        }

        /// B-N4, the missing channel (PaymentChannelClaim.cpp:117-120): judged
        /// in preclaim AHEAD of the Credentials checks — a claim naming a
        /// missing channel and an unknown credential was tecBAD_CREDENTIALS
        /// and is tecNO_TARGET.
        #[test]
        fn a_signed_claim_on_a_missing_channel_is_no_target_before_credentials() {
            let missing = Hash256([0xAB; 32]);
            let mut with_creds = signed_claim(&missing, GOOD);
            with_creds.fields["CredentialIDs"] = serde_json::json!([hex::encode_upper([0xCD; 32])]);
            assert_eq!(apply(&state(false), &with_creds), (TxResult::BadCredentials, true));
            assert_eq!(apply(&state(true), &with_creds), (TxResult::NoTarget, true));
            // Without credentials the code is doApply's tecNO_TARGET either way; the stage moves.
            let plain = signed_claim(&missing, GOOD);
            for fix in [false, true] {
                assert_eq!(apply(&state(fix), &plain), (TxResult::NoTarget, true), "fix {fix}");
            }
            assert_eq!(PaymentChannelClaimTransactor.preclaim(&plain, &Sandbox::new(&state(false))), TxResult::Success);
            assert_eq!(PaymentChannelClaimTransactor.preclaim(&plain, &Sandbox::new(&state(true))), TxResult::NoTarget);
            // `read(Keylet(ltPAYCHAN, k))`: another entry type at the key is no channel.
            let not_a_channel = signed_claim(&keylet::account_root_key(&SRC), GOOD);
            assert_eq!(PaymentChannelClaimTransactor.preclaim(&not_a_channel, &Sandbox::new(&state(true))), TxResult::NoTarget);
            // Unsigned, the arm does not run.
            let unsigned = tx(SRC, "PaymentChannelClaim", serde_json::json!({"Channel": hex::encode_upper(missing.0), "Flags": 0x0002_0000u32}));
            assert_eq!(PaymentChannelClaimTransactor.preclaim(&unsigned, &Sandbox::new(&state(true))), TxResult::Success);
        }

        /// B-N4, the weak stored key (PaymentChannelClaim.cpp:109-116): a signed
        /// claim on a channel whose stored `PublicKey` is weak is refused in
        /// preclaim (tecNO_PERMISSION, fee claimed). An unsigned claim by the
        /// owner still works.
        #[test]
        fn a_signed_claim_on_a_channel_with_a_weak_stored_key_is_refused() {
            for pk in [weak(2), weak(9), unreduced()] {
                let mut st0 = state(false);
                let mut st1 = state(true);
                let ch = with_channel(&mut st0, &pk);
                with_channel(&mut st1, &pk);
                let claim = signed_claim(&ch, GOOD);
                assert_eq!(PaymentChannelClaimTransactor.preclaim(&claim, &Sandbox::new(&st0)), TxResult::Success, "{pk}");
                assert_eq!(PaymentChannelClaimTransactor.preclaim(&claim, &Sandbox::new(&st1)), TxResult::NoPermission, "{pk}");
                assert_eq!(apply(&st1, &claim), (TxResult::NoPermission, true), "{pk}");
                let owner = tx(SRC, "PaymentChannelClaim", serde_json::json!({"Channel": hex::encode_upper(ch.0), "Balance": "1000000"}));
                assert_eq!(apply(&st1, &owner), (TxResult::Success, true), "{pk}: unsigned owner claim");
            }
            // A sound stored key passes preclaim.
            let mut st1 = state(true);
            let ch = with_channel(&mut st1, GOOD);
            assert_eq!(apply(&st1, &signed_claim(&ch, GOOD)), (TxResult::Success, true));
        }

        /// Not gated (found testing B-N4): Claim and Fund read the channel
        /// through a typed `Keylet(ltPAYCHAN, Channel)` (PaymentChannelClaim.cpp
        /// :134-138, PaymentChannelFund.cpp:46-49; `Keylet::check` compares the
        /// entry type, Keylet.cpp:10-23), so a `Channel` naming any other entry
        /// is no channel: tecNO_TARGET / tecNO_ENTRY. Read untyped, an Escrow
        /// (Account, Destination, Amount) passed for a channel: its destination
        /// closed it (deleting the escrow, refunding the owner), its owner
        /// paid out of it or funded it. Mainnet today, ledger-visible.
        #[test]
        fn a_channel_key_naming_another_entry_type_is_no_channel() {
            const STRANGER: [u8; 20] = [0x03; 20];
            for fix in [false, true] {
                for expired in [false, true] {
                    let mut st = state(fix);
                    let esc = keylet::escrow_key(&SRC, 3);
                    let mut e = serde_json::json!({
                        "LedgerEntryType": "Escrow", "Flags": 0, "Account": hex::encode(SRC),
                        "Destination": hex::encode(DST), "Amount": "5000000", "FinishAfter": 1_000_000u32,
                        "OwnerNode": "0", "DestinationNode": "0",
                    });
                    if expired {
                        e["CancelAfter"] = serde_json::json!(1u32);
                    }
                    st.state_map.insert(esc, serde_json::to_vec(&e).unwrap()).unwrap();
                    let stranger = serde_json::json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(STRANGER),
                        "Balance": "50000000", "Sequence": 1, "OwnerCount": 0});
                    st.state_map.insert(keylet::account_root_key(&STRANGER), serde_json::to_vec(&stranger).unwrap()).unwrap();
                    let ch = hex::encode_upper(esc.0);
                    let at = format!("fix {fix} expired {expired}");
                    let claims = [
                        tx(DST, "PaymentChannelClaim", serde_json::json!({"Channel": ch, "Flags": 0x0002_0000u32})),
                        tx(SRC, "PaymentChannelClaim", serde_json::json!({"Channel": ch, "Balance": "1000000"})),
                        tx(STRANGER, "PaymentChannelClaim", serde_json::json!({"Channel": ch})),
                    ];
                    for c in &claims {
                        assert_eq!(apply(&st, c), (TxResult::NoTarget, true), "{at}: {}", c.fields);
                    }
                    let funds = [
                        tx(SRC, "PaymentChannelFund", serde_json::json!({"Channel": ch, "Amount": "1000000"})),
                        tx(STRANGER, "PaymentChannelFund", serde_json::json!({"Channel": ch, "Amount": "1000000"})),
                        tx(SRC, "PaymentChannelFund", serde_json::json!({
                            "Channel": hex::encode_upper(keylet::account_root_key(&SRC).0), "Amount": "1000000"})),
                    ];
                    for f in &funds {
                        assert_eq!(apply(&st, f), (TxResult::NoEntry, true), "{at}: {}", f.fields);
                    }
                }
            }
        }
    }
}
