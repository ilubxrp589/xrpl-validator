//! NFToken transactors — Mint, Burn, CreateOffer, AcceptOffer, CancelOffer,
//! Modify — on the real NFTokenPage model (`ledger::nftpage`).
//!
//! rippled reference: `NFTokenMint.cpp`, `NFTokenAcceptOffer.cpp`,
//! `NFTokenUtils.cpp`. NFTokenID composition (32 bytes):
//! `flags_be16 ‖ transfer_fee_be16 ‖ issuer_20 ‖ (taxon ^ scramble)_be32 ‖
//! token_seq_be32`, where `scramble = 384160001 * token_seq + 2459`
//! (wrapping) and `token_seq = FirstNFTokenSequence + MintedNFTokens` on the
//! issuer's AccountRoot. Offers are referenced by ledger index (Hash256), and
//! each offer lives in BOTH its owner's directory and the token's buy/sell
//! offer directory.

use crate::ledger::directory::{dir_remove, owner_dir_insert, owner_dir_remove};
use crate::ledger::keylet;
use crate::ledger::nftpage;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};
use xrpl_core::types::Hash256;

/// Whether an account carries `lsfDisallowIncomingNFTokenOffer` (0x04000000),
/// the opt-out from receiving NFT offers. `None` when the account does not
/// exist, which the caller distinguishes from a plain "no".
fn disallows_incoming_nft_offer(sandbox: &Sandbox, id: &[u8; 20]) -> Option<bool> {
    let data = sandbox.read(&keylet::account_root_key(id))?;
    let acct: serde_json::Value = serde_json::from_slice(&data).ok()?;
    Some(acct["Flags"].as_u64().unwrap_or(0) & 0x0400_0000 != 0)
}

/// Helper: read an account, increment OwnerCount, write back.
/// tfSellNFToken — the only flag a mint-created offer may carry.
const TF_SELL_NFTOKEN: u64 = 0x0000_0001;

/// Current OwnerCount on an account root, 0 when absent.
fn owner_count_of(sandbox: &Sandbox, account: &[u8; 20]) -> u64 {
    sandbox
        .read(&keylet::account_root_key(account))
        .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
        .and_then(|a| a["OwnerCount"].as_u64())
        .unwrap_or(0)
}

fn increment_owner_count(account: &[u8; 20], sandbox: &mut Sandbox) {
    let acct_key = keylet::account_root_key(account);
    if let Some(data) = sandbox.read(&acct_key) {
        if let Ok(mut acct) = serde_json::from_slice::<serde_json::Value>(&data) {
            let count = acct["OwnerCount"].as_u64().unwrap_or(0);
            acct["OwnerCount"] = serde_json::Value::Number((count + 1).into());
            sandbox.write(acct_key, serde_json::to_vec(&acct).unwrap());
        }
    }
}

/// Helper: read an account, decrement OwnerCount (clamped to 0), write back.
fn decrement_owner_count(account: &[u8; 20], sandbox: &mut Sandbox) {
    let acct_key = keylet::account_root_key(account);
    if let Some(data) = sandbox.read(&acct_key) {
        if let Ok(mut acct) = serde_json::from_slice::<serde_json::Value>(&data) {
            let count = acct["OwnerCount"].as_u64().unwrap_or(0);
            if count > 0 {
                acct["OwnerCount"] = serde_json::Value::Number((count - 1).into());
            }
            sandbox.write(acct_key, serde_json::to_vec(&acct).unwrap());
        }
    }
}

/// Helper: decode a 20-byte account ID from a JSON string field.
///
/// Accepts both 40-char hex (as the probe emits for hex-normalised fields) and
/// a base58 r-address. The `Issuer` field on an authorised-minter mint is NOT
/// in the probe's hex-normalisation set, so it arrives base58 — decoding it
/// hex-only silently fell back to the minter, crediting MintedNFTokens to the
/// wrong account and embedding the wrong issuer in the NFTokenID.
fn decode_account_id(val: &serde_json::Value) -> Option<[u8; 20]> {
    crate::tx::offer::decode20(val.as_str()?)
}

/// Decode a 64-hex Hash256 field (NFTokenID, offer index).
fn hash256_from(val: &serde_json::Value) -> Option<Hash256> {
    let b = hex::decode(val.as_str()?).ok()?;
    (b.len() == 32).then(|| {
        let mut k = [0u8; 32];
        k.copy_from_slice(&b);
        Hash256(k)
    })
}

/// Directory page hint from an SLE field (UInt64 as number or hex string).
fn node_hint(v: Option<&serde_json::Value>) -> Option<u64> {
    let v = v?;
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
}

/// Whether the buyer has this many drops, all of which `accountSend` takes (tecFAILED_PROCESSING without). Preclaim saw them, but a fee above the
/// reserve may have come out of them since (finding 448).
fn has_drops(sandbox: &Sandbox, id: &[u8; 20], drops: u64) -> bool {
    json_at(sandbox, &keylet::account_root_key(id)).and_then(|a| a["Balance"].as_str()?.parse::<u64>().ok()).is_none_or(|has| has >= drops)
}

/// Adjust an account's XRP Balance by `delta` drops (negative = debit).
fn adjust_xrp(sandbox: &mut Sandbox, account: &[u8; 20], delta: i128) {
    if delta == 0 {
        return;
    }
    let key = keylet::account_root_key(account);
    if let Some(d) = sandbox.read(&key) {
        if let Ok(mut a) = serde_json::from_slice::<serde_json::Value>(&d) {
            let bal = a["Balance"]
                .as_str()
                .and_then(|s| s.parse::<i128>().ok())
                .unwrap_or(0);
            a["Balance"] = serde_json::Value::String((bal + delta).max(0).to_string());
            sandbox.write(key, serde_json::to_vec(&a).unwrap_or_default());
        }
    }
}

/// Create an NFTokenOffer and thread it into both directories.
///
/// rippled factors this out as `nft::tokenOfferCreateApply` and calls it from
/// BOTH NFTokenCreateOffer and NFTokenMint (NFTokenMint.cpp:312-330). A mint
/// that carries `Amount` mints the token AND rests a sell offer in one
/// transaction — the featureNFTokenMintOffer path — and rippled is explicit
/// that the offer is always a SELL: "we pass tfSellNFToken as the transaction
/// flags because a Mint is only allowed to create a sell offer."
///
/// `flags` is the value stored on the offer object; callers pass the
/// transaction's flags for CreateOffer and tfSellNFToken for Mint.
#[allow(clippy::too_many_arguments)]
fn token_offer_create_apply(
    sandbox: &mut Sandbox,
    account: &[u8; 20],
    seq: u32,
    nftoken_id: &serde_json::Value,
    amount: &serde_json::Value,
    destination: Option<&serde_json::Value>,
    expiration: Option<&serde_json::Value>,
    flags: u64,
) -> Hash256 {
    let offer_key = keylet::nft_offer_key(account, seq);
    let is_sell = flags & 0x0000_0001 != 0;

    let mut offer_obj = serde_json::json!({
        "LedgerEntryType": "NFTokenOffer",
        "Owner": hex::encode(account),
        "NFTokenID": nftoken_id.clone(),
        "Amount": amount.clone(),
        "Flags": flags & 0xFFFF,
    });
    if let Some(dest) = destination {
        offer_obj["Destination"] = dest.clone();
    }
    if let Some(exp) = expiration {
        offer_obj["Expiration"] = exp.clone();
    }

    increment_owner_count(account, sandbox);

    let owner_node = owner_dir_insert(sandbox, account, &offer_key);
    offer_obj["OwnerNode"] = serde_json::Value::String(format!("{owner_node:x}"));
    if let Some(nft_id) = hash256_from(nftoken_id) {
        let dir_root = if is_sell {
            keylet::nft_sell_offers_key(&nft_id)
        } else {
            keylet::nft_buy_offers_key(&nft_id)
        };
        // sfNFTokenOfferNode is SoeRequired on the offer — present even at
        // zero (byte census: net carries 3C 0000000000000000 we omitted).
        // Fresh pages of the token's offer directory carry the buy/sell
        // marker + the token id (NFTokenHelpers.cpp:960 describe callback;
        // #106455035 full-ledger replay caught the bare pages).
        let tok_extra = serde_json::json!({
            "Flags": if is_sell { 0x0000_0002u32 } else { 0x0000_0001u32 },
            "NFTokenID": nftoken_id.clone(),
        });
        let tok_node = crate::ledger::directory::dir_insert_with(
            sandbox,
            &dir_root,
            None,
            &offer_key,
            Some(&tok_extra),
            false,
        );
        offer_obj["NFTokenOfferNode"] = serde_json::Value::String(format!("{tok_node:x}"));
    }
    sandbox.write(offer_key, serde_json::to_vec(&offer_obj).unwrap());
    // The Destination-root touch the meta shows is a threadOwners hit (the
    // created offer names sfDestination) — the old fake OwnerCount bump here
    // CORRUPTED the destination's count and is gone.
    offer_key
}

// ---------------------------------------------------------------------------
// NFTokenMint
// ---------------------------------------------------------------------------

pub struct NFTokenMintTransactor;

impl Transactor for NFTokenMintTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "NFTokenMint" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("NFTokenTaxon").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        // MINTING FOR SOMEONE ELSE NEEDS THEIR AUTHORISATION.
        //     if (auto issuer = ctx.tx[~sfIssuer]) {
        //         auto const sle = ctx.view.read(keylet::account(*issuer));
        //         if (!sle) return tecNO_ISSUER;
        //         if (auto const minter = (*sle)[~sfNFTokenMinter]; minter != ctx.tx[sfAccount])
        //             return tecNO_PERMISSION;
        //     }
        //     (NFTokenMint.cpp preclaim)
        // We checked only the SUBMITTER's account here and left the issuer to
        // do_apply, which returned NoAccount — a **tef** — when it could not
        // read the issuer's root. That is the wrong CLASS as well as the wrong
        // code: tef claims no fee, so we produced ZERO mutations against
        // mainnet's one.
        //
        // 26 specimens in the historical sweep share this exact shape, e.g.
        // #106278193: rBFaAJtb mints with Issuer rfaafF5H, and rfaafF5H's
        // `NFTokenMinter` is not rBFaAJtb — mainnet claims the fee with
        // tecNO_PERMISSION.
        //
        // ⚠ Load-bearing hydration, as with NFTokenModify (`39df833`): the
        // issuer's AccountRoot is not the submitter's, so nothing else fetches
        // it. Absent it we must NOT condemn — an unreadable issuer yields
        // tecNO_ISSUER, exactly as rippled does, rather than a silent pass.
        if let Some(issuer) = tx.fields.get("Issuer").and_then(decode_account_id) {
            if issuer != tx.account {
                let Some(sle) = sandbox
                    .read(&keylet::account_root_key(&issuer))
                    .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                else {
                    return TxResult::NoIssuer;
                };
                if sle.get("NFTokenMinter").and_then(decode_account_id) != Some(tx.account) {
                    return TxResult::NoPermission;
                }
            }
        }
        // A MINT CARRYING `Amount` ALSO CREATES A SELL OFFER, and inherits that
        // transaction's validation: `NFTokenMint::preclaim` hands off to
        //     nft::tokenOfferCreatePreclaim(...)
        // which refuses a destination that has switched incoming NFT offers off:
        //     if (sleDst->isFlag(lsfDisallowIncomingNFTokenOffer))
        //         return tecNO_PERMISSION;      (NFTokenHelpers.cpp:885-892)
        //
        // This is the rule behind ALL 26 mint specimens in the sweep, e.g.
        // #106278193: destination r4Wyoz7t carries Flags 0x04000000. The
        // authorised-minter check above passes legitimately there — rfaafF5H's
        // `NFTokenMinter` really is the submitter — so the refusal comes
        // entirely from the offer half of the transaction.
        //
        // ⚠ A transaction that is TWO operations inherits BOTH sets of rules.
        // Reading NFTokenMint's own preclaim in isolation shows nothing.
        if tx.fields.get("Amount").is_some() {
            // Finding 196: the offer half expires like NFTokenCreateOffer's —
            //     if (hasExpired(ctx.view, ctx.tx[~sfExpiration]))
            //         return tecEXPIRED;                (NFTokenMint.cpp:201)
            // is the FIRST test of the Amount block, ahead of
            // tokenOfferCreatePreclaim; hasExpired = parentCloseTime >= exp
            // (View.cpp:48). Same rule F185 gave NFTokenCreateOffer.
            if let Some(exp) = tx.fields.get("Expiration").and_then(|v| v.as_u64()) {
                if sandbox.base().header.close_time as u64 >= exp {
                    return TxResult::Expired;
                }
            }
            // Then the whole of `nft::tokenOfferCreatePreclaim` (NFTokenMint.cpp:207-217), as
            // NFTokenCreateOffer runs it, for the token being minted:
            // - its issuer: `Issuer`, else the minter;
            // - its flags: the transaction's low 16 bits, `extractNFTokenFlagsFromTxFlags`;
            // - its TransferFee;
            // - a SELL offer, with no Owner.
            // A missing Destination is tecNO_DST here; we used to skip it and mint. An IOU price
            // runs the issuer, trust-line and freeze checks too.
            let nft_issuer = tx.fields.get("Issuer").and_then(decode_account_id).unwrap_or(tx.account);
            let nft_flags = (tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0) & 0xFFFF) as u16;
            let xfer_fee = tx.fields.get("TransferFee").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            let offer = token_offer_create_preclaim(
                sandbox,
                &tx.account,
                &nft_issuer,
                &tx.fields["Amount"],
                tx.fields.get("Destination").and_then(decode_account_id),
                nft_flags,
                xfer_fee,
                None,
                true,
            );
            if !offer.is_success() {
                return offer;
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let taxon = match tx.fields.get("NFTokenTaxon").and_then(|v| v.as_u64()) {
            Some(t) => t as u32,
            None => return TxResult::Malformed,
        };
        let issuer = tx
            .fields
            .get("Issuer")
            .and_then(decode_account_id)
            .unwrap_or(tx.account);

        // token_seq comes off the ISSUER's account root.
        let issuer_key = keylet::account_root_key(&issuer);
        let Some(idata) = sandbox.read(&issuer_key) else {
            return TxResult::NoAccount;
        };
        let Ok(mut iacct) = serde_json::from_slice::<serde_json::Value>(&idata) else {
            return TxResult::Malformed;
        };
        let minted = iacct["MintedNFTokens"].as_u64().unwrap_or(0) as u32;
        // First mint on this issuer: `sfFirstNFTokenSequence = acctSeq` when
        // the tx names an Issuer (an authorized minter — the issuer's
        // Sequence was never consumed) or spends a Ticket, else
        // `acctSeq - 1` — the minter's own root has ALREADY been bumped
        // past the tx's Sequence by the time doApply runs (NFTokenMint.cpp:
        // 263-275, fixNFTokenRemint). #106697665 37030A48 (finding 64): a
        // first self-mint at Sequence 106697663 landed FirstNFTokenSequence
        // 106697664 here, and the NFTokenID's token sequence with it.
        let first = iacct["FirstNFTokenSequence"]
            .as_u64()
            .map(|v| v as u32)
            .unwrap_or_else(|| {
                let acct_seq = iacct["Sequence"].as_u64().unwrap_or(0) as u32;
                if tx.fields.get("Issuer").is_some() || tx.uses_ticket() {
                    acct_seq
                } else {
                    acct_seq.wrapping_sub(1)
                }
            });
        let token_seq = first.wrapping_add(minted);

        let scramble = 384_160_001u32.wrapping_mul(token_seq).wrapping_add(2459);
        let flags16 = (tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0) & 0xFFFF) as u16;
        let fee16 = tx
            .fields
            .get("TransferFee")
            .and_then(|f| f.as_u64())
            .unwrap_or(0) as u16;

        let mut id = [0u8; 32];
        id[0..2].copy_from_slice(&flags16.to_be_bytes());
        id[2..4].copy_from_slice(&fee16.to_be_bytes());
        id[4..24].copy_from_slice(&issuer);
        id[24..28].copy_from_slice(&(taxon ^ scramble).to_be_bytes());
        id[28..32].copy_from_slice(&token_seq.to_be_bytes());

        let mut token = serde_json::json!({ "NFTokenID": hex::encode_upper(id) });
        if let Some(uri) = tx.fields.get("URI") {
            token["URI"] = uri.clone();
        }
        // rippled snapshots ownerCountBefore at doApply entry
        // (NFTokenMint.cpp:281-282), BEFORE insertToken — so the tail reserve
        // gate covers the new NFTokenPage as well as the optional sell offer.
        // Snapshotting after the page insert (as this used to) makes a
        // page-creating mint with no Amount invisible to the gate:
        // #106058568 CD70A6A6 and #106100514 6250D5ED, the same
        // reserve-starved bot family as the AcceptOffer cluster.
        let owner_count_before = owner_count_of(sandbox, &tx.account);
        let Some(created) = nftpage::page_insert(
            sandbox,
            &tx.account,
            serde_json::json!({ "NFToken": token }),
        ) else {
            return TxResult::NoSuitableNftPage;
        };
        if created {
            increment_owner_count(&tx.account, sandbox);
        }

        // Re-read: the OwnerCount bump above may have rewritten the same root.
        if let Some(d) = sandbox.read(&issuer_key) {
            if let Ok(a) = serde_json::from_slice::<serde_json::Value>(&d) {
                iacct = a;
            }
        }
        iacct["MintedNFTokens"] = serde_json::json!(minted as u64 + 1);
        if iacct.get("FirstNFTokenSequence").is_none() {
            iacct["FirstNFTokenSequence"] = serde_json::json!(first);
        }
        sandbox.write(issuer_key, serde_json::to_vec(&iacct).unwrap_or_default());

        // featureNFTokenMintOffer: a mint carrying `Amount` also rests a sell
        // offer for the token it just created (NFTokenMint.cpp:312-330), via
        // the same code NFTokenCreateOffer uses. Always a SELL — rippled passes
        // tfSellNFToken because "a Mint is only allowed to create a sell offer"
        // — so the transaction's own flags (which carry mint flags like
        // tfTransferable) must NOT be forwarded onto the offer.
        //
        // We minted the token but never created the offer, losing exactly three
        // mutations every time: the NFTokenOffer, its new sell-offer directory
        // page, and the owner directory it threads into. 11 cases in the fresh
        // batch, all identically our_muts=5 vs net_muts=8 with nothing extra —
        // e.g. #105815415 D44804DCF372, which carries Amount 0, a Destination
        // and an Expiration.
        if let Some(amount) = tx.fields.get("Amount") {
            let seq = if tx.uses_ticket() {
                tx.ticket_seq.unwrap_or(0)
            } else {
                tx.sequence
            };
            token_offer_create_apply(
                sandbox,
                &tx.account,
                seq,
                &serde_json::json!(hex::encode_upper(id)),
                amount,
                tx.fields.get("Destination"),
                tx.fields.get("Expiration"),
                TF_SELL_NFTOKEN,
            );
        }

        // rippled re-checks the reserve only when the owner count actually
        // moved, "so NFTs can be added to the page without requiring the
        // reserve each time", and compares accountReserve(ownerCountAfter) —
        // NOT +1 — against preFeeBalance_. do_apply runs post-fee, so the fee
        // is added back for the same reason as OfferCreate's reserve gate.
        let owner_count_after = owner_count_of(sandbox, &tx.account);
        if owner_count_after > owner_count_before {
            let acct_key = keylet::account_root_key(&tx.account);
            if let Some(d) = sandbox.read(&acct_key) {
                if let Ok(a) = serde_json::from_slice::<serde_json::Value>(&d) {
                    let bal: u64 = a["Balance"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0);
                    if bal + tx.account_fee() < crate::tx::sponsor::reserve(sandbox, &a, 0, 0) {
                        return TxResult::InsufficientReserve;
                    }
                }
            }
        }

        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// NFTokenBurn
// ---------------------------------------------------------------------------

pub struct NFTokenBurnTransactor;

impl Transactor for NFTokenBurnTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "NFTokenBurn" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("NFTokenID").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        // Finding 154 — NFTokenBurn::preclaim: the token's OWNER may always
        // burn it; anyone else needs the token flagged burnable (0x0001 in
        // the NFTokenID's flag word) AND to be its issuer or the issuer's
        // current `NFTokenMinter` (an issuer without a minter set fails the
        // comparison; an issuer whose root is gone skips it). We had no
        // check at all. #106747838 EE7C95A6D70C: rDQ9jYQ1 burns rBpHoJQjj's
        // token 000827106DEF… — flags 0x0008, transferable but NOT burnable —
        // mainnet returns tecNO_PERMISSION and charges the fee; we burned it
        // (the page and the issuer's BurnedNFTokens moved).
        if let Some(id) = tx.fields.get("NFTokenID").and_then(hash256_from) {
            let owner = tx.fields.get("Owner").and_then(decode_account_id).unwrap_or(tx.account);
            // NFTokenBurn.cpp:34-35: the token must be the owner's FIRST —
            // tecNO_ENTRY — and only then the burnable/issuer/minter checks.
            if nftpage::locate_token(sandbox, &owner, &id).is_none() {
                return TxResult::NoEntry;
            }
            if owner != tx.account {
                if nftpage::flags_of(&id) & nftpage::NFT_FLAG_BURNABLE == 0 {
                    return TxResult::NoPermission;
                }
                let issuer = nftpage::issuer_of(&id);
                if issuer != tx.account {
                    if let Some(d) = sandbox.read(&keylet::account_root_key(&issuer)) {
                        let sle: serde_json::Value = serde_json::from_slice(&d).unwrap_or_default();
                        if sle.get("NFTokenMinter").and_then(decode_account_id) != Some(tx.account) {
                            return TxResult::NoPermission;
                        }
                    }
                }
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let Some(id) = tx.fields.get("NFTokenID").and_then(hash256_from) else {
            return TxResult::Malformed;
        };
        let owner = tx
            .fields
            .get("Owner")
            .and_then(decode_account_id)
            .unwrap_or(tx.account);

        let Some(removal) = nftpage::page_remove(sandbox, &owner, &id) else {
            return TxResult::NoEntry;
        };
        // Each page that disappears — emptied or consolidated away — releases
        // one reserve (rippled adjustOwnerCount by the merge count).
        for _ in 0..(u32::from(removal.page_deleted) + removal.pages_merged) {
            decrement_owner_count(&owner, sandbox);
        }

        let issuer = nftpage::issuer_of(&id);
        let issuer_key = keylet::account_root_key(&issuer);
        if let Some(d) = sandbox.read(&issuer_key) {
            if let Ok(mut a) = serde_json::from_slice::<serde_json::Value>(&d) {
                let burned = a["BurnedNFTokens"].as_u64().unwrap_or(0);
                a["BurnedNFTokens"] = serde_json::json!(burned + 1);
                sandbox.write(issuer_key, serde_json::to_vec(&a).unwrap_or_default());
            }
        }

        // A burn also takes the token's OUTSTANDING OFFERS with it — otherwise
        // they are left pointing at an NFT that no longer exists. `NFTokenBurn::
        // doApply` deletes up to 500 in total, SELL directory first:
        //
        //     std::size_t const deletedSellOffers = nft::removeTokenOffersWithLimit(
        //         view(), keylet::nftSells(id), kMaxDeletableTokenOfferEntries);
        //     if (kMaxDeletableTokenOfferEntries > deletedSellOffers)
        //         nft::removeTokenOffersWithLimit(view(), keylet::nftBuys(id),
        //             kMaxDeletableTokenOfferEntries - deletedSellOffers);
        //
        // rippled's own comment gives the reason for the ordering: sell offers
        // are the smaller set, so clearing them first is what empties the sell
        // directory within the budget.
        //
        // #106322254 674FD021 and #106323904 AB1D285C, the same shape in two
        // ledgers: each leaves one sell offer alive (50000000 drops, flags=1),
        // its now-empty sell directory undeleted, and the owner directory
        // unmodified — 3 mutations against mainnet's 6.
        burn_token_offers(sandbox, &id);

        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// NFTokenCreateOffer
// ---------------------------------------------------------------------------

pub struct NFTokenCreateOfferTransactor;

/// rippled `nft::tokenOfferCreatePreclaim` (NFTokenHelpers.cpp:819-925 in 3.4.1): the checks an
/// NFT offer must pass, in rippled's order. It has two callers:
/// - **NFTokenCreateOffer's preclaim:** the token's issuer, flags and transfer fee, and the tx's
///   Destination, Owner and sell flag.
/// - **NFTokenMint's preclaim when it carries `Amount`** (NFTokenMint.cpp:207-217): the token
///   being minted, as a sell offer with no Owner.
///
/// Finding 235 (#106850559 CF28C7C9E016): rwM46RCWpQ bids 10 NOIR.rhdbs6zj for an NFT it does not
/// own while its NOIR line holds 0.
/// - Mainnet refuses with tecUNFUNDED_OFFER: `accountFunds(acct, amount, ZeroIfFrozen).signum()
///   <= 0`. We had rested the offer (offer, directory page, OwnerCount).
/// - Any POSITIVE balance passes; the amount itself is not required. The IOU's own issuer always
///   passes, and XRP counts what sits above the reserve.
#[allow(clippy::too_many_arguments)]
fn token_offer_create_preclaim(
    sandbox: &Sandbox,
    acct: &[u8; 20],
    nft_issuer: &[u8; 20],
    amount: &serde_json::Value,
    dest: Option<[u8; 20]>,
    nft_flags: u16,
    xfer_fee: u16,
    owner: Option<[u8; 20]>,
    is_sell: bool,
) -> TxResult {
    use crate::tx::offer as ox;
    const K_FLAG_CREATE_TRUST_LINES: u16 = 0x0004;
    const K_FLAG_TRANSFERABLE: u16 = 0x0008;
    let (acct, nft_issuer) = (*acct, *nft_issuer);
    let Some(leg) = ox::leg_of(amount) else {
        return TxResult::Malformed;
    };
    // A transfer-fee NFT priced in an IOU needs its issuer able to take
    // the royalty: the issuer must exist, hold a line for that IOU unless
    // it issues it (NFTokenMintOffer), and not be frozen on it.
    if nft_flags & K_FLAG_CREATE_TRUST_LINES == 0 && !leg.xrp && xfer_fee != 0 {
        if !sandbox.exists(&keylet::account_root_key(&nft_issuer)) {
            return TxResult::NoIssuer;
        }
        if nft_issuer != leg.issuer
            && !sandbox.exists(&keylet::ripple_state_key(&nft_issuer, &leg.issuer, &leg.cur))
        {
            return TxResult::NoLine;
        }
        // Finding 430: `isFrozen`, which an issuer's own global freeze is too; the exemption below is for the account that offers, not here.
        let frozen_all = ox::json_at(sandbox, &keylet::account_root_key(&leg.issuer))
            .is_some_and(|a| a["Flags"].as_u64().unwrap_or(0) & 0x0040_0000 != 0);
        if frozen_all || ox::frozen_ter(sandbox, &leg, &nft_issuer) == Some(TxResult::Frozen) {
            return TxResult::Frozen;
        }
    }
    // NFTokenHelpers.cpp:853-860: a token without tfTransferable can be offered
    // only by its issuer or the issuer's CURRENT NFTokenMinter; anyone else is
    // tefNFTOKEN_IS_NOT_TRANSFERABLE. A tef never stands in a ledger by itself,
    // but as an inner it fails its Batch: #108425329 E55428066A4D (AllOrNothing)
    // was discarded on mainnet for inner 2E0214E69CD3, and we had skipped this
    // test as unreachable. (rippled asserts the issuer's root exists; a missing
    // root has no minter, so it refuses too.)
    if nft_issuer != acct && nft_flags & K_FLAG_TRANSFERABLE == 0 {
        let minter = ox::json_at(sandbox, &keylet::account_root_key(&nft_issuer))
            .and_then(|root| root.get("NFTokenMinter").and_then(decode_account_id));
        if minter != Some(acct) {
            return TxResult::NftokenIsNotTransferable;
        }
    }
    // NFTokenHelpers.cpp:866: `isFrozen(view, acct, currency, issuer)` reads
    // the ISSUER's lsfGlobalFreeze even when acct is the issuer itself —
    // tecFROZEN on an issuer offering in its own frozen IOU. fixCleanup3_4_0
    // exempts the issuer (acctIsIouIssuer).
    if !leg.xrp
        && acct == leg.issuer
        && !crate::ledger::amendments::fix_cleanup_3_4_0(sandbox)
        && ox::json_at(sandbox, &keylet::account_root_key(&leg.issuer))
            .is_some_and(|a| a["Flags"].as_u64().unwrap_or(0) & 0x0040_0000 != 0)
    {
        return TxResult::Frozen;
    }
    if let Some(TxResult::Frozen) = ox::frozen_ter(sandbox, &leg, &acct) {
        return TxResult::Frozen;
    }
    if !is_sell && ox::me_is_zero(ox::available(sandbox, &acct, &leg)) {
        return TxResult::UnfundedOffer;
    }
    if let Some(dest) = dest {
        match disallows_incoming_nft_offer(sandbox, &dest) {
            None => return TxResult::NoDst,
            Some(true) => return TxResult::NoPermission,
            Some(false) => {}
        }
    }
    if let Some(owner) = owner {
        match disallows_incoming_nft_offer(sandbox, &owner) {
            None => return TxResult::NoTarget,
            Some(true) => return TxResult::NoPermission,
            Some(false) => {}
        }
    }
    // fixEnforceNFTokenTrustlineV2 (live): `checkTrustlineAuthorized` — the
    // IOU's issuer must exist, and under RequireAuth the account's line
    // must exist and be authorized.
    if !leg.xrp {
        if !sandbox.exists(&keylet::account_root_key(&leg.issuer)) {
            return TxResult::NoIssuer;
        }
        if let Some(r) = ox::require_auth_ter(sandbox, &leg, &acct, false) {
            if !matches!(r, TxResult::Success) {
                return r;
            }
        }
        // `checkTrustlineAuthorized` returns early for the issuer itself; past that, its fixCleanup3_5_0 tail.
        if acct != leg.issuer {
            let r = nft_lp_token_authorized(sandbox, &acct, &leg);
            if r != TxResult::Success {
                return r;
            }
        }
    }
    TxResult::Success
}

impl Transactor for NFTokenCreateOfferTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "NFTokenCreateOffer" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("NFTokenID").is_none() || tx.fields.get("Amount").is_none() {
            return TxResult::Malformed;
        }
        // Findings 325/326 (testnet 20864086 fuzz destination:self, 20864090
        // flag:sellnftoken): tokenOfferCreatePreflight — a Destination equal
        // to the account, a sell offer carrying Owner, or a buy offer without
        // Owner (or with Owner == account) is temMALFORMED.
        let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        let is_sell = flags & 0x0000_0001 != 0;
        let acct_hex = hex::encode(tx.account);
        let same = |v: &serde_json::Value| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(&acct_hex));
        if tx.fields.get("Destination").is_some_and(same) {
            return TxResult::Malformed;
        }
        match tx.fields.get("Owner") {
            Some(_) if is_sell => return TxResult::Malformed,
            Some(o) if same(o) => return TxResult::Malformed,
            None if !is_sell => return TxResult::Malformed,
            _ => {}
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        // Finding 185: `hasExpired(ctx.view, ctx.tx[~sfExpiration])` is the
        // FIRST test of NFTokenCreateOffer::preclaim — the offer's Expiration
        // at or before the parent ledger's close time is tecEXPIRED, before
        // the token is even looked up. #106793245 E2BD39A88D8C (r4Tfxnu8qy
        // sells 00081F40…0EF5 for 1 XRP to rDeizxSR, Expiration 841935600,
        // 13.6 h before the parent close 841984472): mainnet claims the fee
        // alone; we created the offer and three directory pages.
        if let Some(exp) = tx.fields.get("Expiration").and_then(|v| v.as_u64()) {
            if sandbox.base().header.close_time as u64 >= exp {
                return TxResult::Expired;
            }
        }
        // rippled NFTokenCreateOffer::preclaim — the token must EXIST in the
        // relevant owner's pages, else tecNO_ENTRY. Owner is the offer's
        // seller: the tx account for a sell offer (tfSellNFToken), the sfOwner
        // field for a buy offer. (#105757083 1B7B0C8A: a stale buy offer for
        // a token no longer on its owner.)
        let Some(id) = tx.fields.get("NFTokenID").and_then(hash256_from) else {
            return TxResult::Malformed;
        };
        let is_sell = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0) & 0x0000_0001 != 0;
        let token_owner = if is_sell {
            tx.account
        } else {
            match tx.fields.get("Owner").and_then(decode_account_id) {
                Some(o) => o,
                None => return TxResult::Malformed,
            }
        };
        if nftpage::locate_token(sandbox, &token_owner, &id).is_none() {
            return TxResult::NoEntry;
        }
        // Finding 235 (#106850559 CF28C7C9E016): the rest of the preclaim is
        // rippled's `nft::tokenOfferCreatePreclaim`, which NFTokenMint's `Amount`
        // runs as well: see [`token_offer_create_preclaim`].
        token_offer_create_preclaim(
            sandbox,
            &tx.account,
            &nftpage::issuer_of(&id),
            &tx.fields.get("Amount").cloned().unwrap_or_default(),
            tx.fields.get("Destination").and_then(decode_account_id),
            nftpage::flags_of(&id),
            u16::from_be_bytes([id.0[2], id.0[3]]),
            tx.fields.get("Owner").and_then(decode_account_id),
            is_sell,
        )
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let seq = if tx.uses_ticket() {
            tx.ticket_seq.unwrap_or(0)
        } else {
            tx.sequence
        };
        let owner_count_before = owner_count_of(sandbox, &tx.account);
        token_offer_create_apply(
            sandbox,
            &tx.account,
            seq,
            &tx.fields["NFTokenID"],
            &tx.fields["Amount"],
            tx.fields.get("Destination"),
            tx.fields.get("Expiration"),
            tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0),
        );

        // An NFTokenOffer is an owned object, so it costs a reserve unit — and
        // this transactor never charged for it. Same gate NFTokenMint uses
        // above: compare accountReserve(ownerCountAfter) against the PRE-fee
        // balance, do_apply running post-fee.
        //
        // #106154459 A55AD53EEFA2: `rN7JYEJHfj3Rm4ktX5CTGTPwPEs2G8aD9y` sits at
        // OwnerCount 1418 with 284637037 drops. One more object needs
        // 1000000 + 1419*200000 = 284800000 — it is 162963 short, so mainnet
        // takes the fee and stops (tecINSUFFICIENT_RESERVE, ONE node: the
        // AccountRoot). We created the offer and both directory pages and
        // returned tesSUCCESS: 5 mutations against 1, all EXTRA.
        //
        // ⚠ Placed here rather than in preclaim to match the calibrated
        // NFTokenMint form. If a specimen ever turns up that fails BOTH this
        // and a preclaim-stage check, the ORDER will decide the code — that is
        // the same trap 5626357/b569fa9 walked into for destination checks.
        let owner_count_after = owner_count_of(sandbox, &tx.account);
        if owner_count_after > owner_count_before {
            let acct_key = keylet::account_root_key(&tx.account);
            if let Some(d) = sandbox.read(&acct_key) {
                if let Ok(a) = serde_json::from_slice::<serde_json::Value>(&d) {
                    let bal: u64 = a["Balance"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0);
                    if bal + tx.account_fee() < crate::tx::sponsor::reserve(sandbox, &a, 0, 0) {
                        return TxResult::InsufficientReserve;
                    }
                }
            }
        }

        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// NFTokenAcceptOffer
// ---------------------------------------------------------------------------

pub struct NFTokenAcceptOfferTransactor;

struct OfferSle {
    key: Hash256,
    owner: [u8; 20],
    nft_id: Hash256,
    is_sell: bool,
    amount: serde_json::Value,
    owner_node: Option<u64>,
    offer_node: Option<u64>,
    destination: Option<[u8; 20]>,
    expiration: Option<u64>,
}

/// The two NFT-offer amounts price the same asset: both XRP, or the same
/// currency and issuer (`STAmount::asset()` equality, finding 267).
fn nft_same_asset(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use crate::tx::offer as ox;
    match (ox::leg_of(a), ox::leg_of(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// `a > b` between two NFT-offer amounts of the same asset. XRP compares in
/// drops exactly; an IOU compares the 16-digit-normalized mantissa/exponent
/// pair the way `STAmount::operator>` does (finding 267).
fn nft_amount_gt(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use crate::tx::offer as ox;
    match (a.as_str(), b.as_str()) {
        (Some(x), Some(y)) => match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(x), Ok(y)) => x > y,
            _ => false,
        },
        _ => match (
            crate::ledger::keylet::amount_mant_exp(a),
            crate::ledger::keylet::amount_mant_exp(b),
        ) {
            (Some(x), Some(y)) => {
                ox::me_cmp(ox::me_norm(x), ox::me_norm(y)) == std::cmp::Ordering::Greater
            }
            _ => false,
        },
    }
}

/// `a - b` between two NFT-offer amounts of the same asset, with `a > b`
/// already established; None when either amount does not parse.
fn nft_amount_sub(a: &serde_json::Value, b: &serde_json::Value) -> Option<serde_json::Value> {
    use crate::tx::offer as ox;
    match (a.as_str(), b.as_str()) {
        (Some(x), Some(y)) => {
            let (x, y) = (x.parse::<u64>().ok()?, y.parse::<u64>().ok()?);
            Some(serde_json::Value::String(x.checked_sub(y)?.to_string()))
        }
        _ => {
            let (x, y) = (
                crate::ledger::keylet::amount_mant_exp(a)?,
                crate::ledger::keylet::amount_mant_exp(b)?,
            );
            // `STAmount::operator-` (finding 479), whose last digit at a power of ten is not the exact difference's.
            let (_, (m, e)) = ox::stamount_signed_add(false, x, true, y);
            let mut v = a.clone();
            v["value"] = serde_json::Value::String(format!("{m}e{e}"));
            Some(v)
        }
    }
}

/// `accountFunds(view, payer, needed, ...) < needed` for an XRP-priced NFT
/// offer. For XRP that resolves to `accountHolds`, i.e. the balance less the
/// account's reserve at its current OwnerCount.
///
/// IOU prices are judged through `available` (finding 309); XRP prices
/// against the balance past the reserve.
fn nft_funds_short(sandbox: &Sandbox, payer: &[u8; 20], amount: &serde_json::Value) -> bool {
    // Finding 309 (#107063938 EBF238024D19, rnyJvF5 accepting rDnNmaX1's
    // 337.002 xSPECTAR buy offer): rippled's preclaim reads the buyer's
    // funds through `accountFunds(view, owner, needed, fhZERO_IF_FROZEN)`
    // for EVERY currency (NFTokenAcceptOffer.cpp:212-218, fixNonFungible-
    // TokensV1_2) — an issuer buying with its own IOU is unbounded, a
    // frozen holder has nothing, anyone else has the line balance. The
    // buyer held 0.3373 of the 337.002: mainnet tecINSUFFICIENT_FUNDS,
    // we accepted (IOU prices were "not judged here").
    if amount.is_object() {
        use crate::tx::offer as ox;
        let (Some(leg), Some(needed)) = (ox::leg_of(amount), keylet::amount_mant_exp(amount)) else {
            return false;
        };
        if payer == &leg.issuer {
            return false;
        }
        return ox::me_cmp(ox::available(sandbox, payer, &leg), needed).is_lt();
    }
    let Some(needed) = amount.as_str().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    let Some(d) = sandbox.read(&keylet::account_root_key(payer)) else {
        return false;
    };
    let Ok(a) = serde_json::from_slice::<serde_json::Value>(&d) else {
        return false;
    };
    let bal: u64 = a["Balance"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0);
    let reserve = crate::tx::sponsor::reserve(sandbox, &a, 0, 0);
    bal.saturating_sub(reserve) < needed
}

/// Delete the burned token's outstanding offers — SELL directory first, then
/// BUY with what is left of the 500 budget (`NFTokenBurn::doApply`).
///
/// Keys are collected per directory BEFORE deleting any of them: `delete_offer`
/// relinks and can drop the very pages the walk is standing on.
fn nft_is_xrp(amount: &serde_json::Value) -> bool {
    amount.is_string()
}

fn json_at(sandbox: &Sandbox, key: &Hash256) -> Option<serde_json::Value> {
    sandbox.read(key).and_then(|b| serde_json::from_slice(&b).ok())
}

/// `nft::checkTrustlineAuthorized` (NFTokenHelpers.cpp:997-1046; fixEnforceNFTokenTrustlineV2, live on mainnet):
/// an IOU's issuer must exist (tecNO_ISSUER); the issuer may always receive its own issuance; under the issuer's
/// RequireAuth the account's line must exist (tecNO_LINE) and carry the account's side of the auth flag
/// (tecNO_AUTH). XRP always passes.
fn nft_trustline_authorized(sandbox: &Sandbox, id: &[u8; 20], amount: &serde_json::Value) -> TxResult {
    const LSF_REQUIRE_AUTH: u64 = 0x0004_0000;
    const LSF_LOW_AUTH: u64 = 0x0004_0000;
    const LSF_HIGH_AUTH: u64 = 0x0008_0000;
    let Some(leg) = crate::tx::offer::leg_of(amount) else { return TxResult::Success };
    if leg.xrp {
        return TxResult::Success;
    }
    let Some(issuer) = json_at(sandbox, &keylet::account_root_key(&leg.issuer)) else {
        return TxResult::NoIssuer;
    };
    if leg.issuer == *id {
        return TxResult::Success;
    }
    if issuer["Flags"].as_u64().unwrap_or(0) & LSF_REQUIRE_AUTH != 0 {
        let Some(line) = json_at(sandbox, &keylet::ripple_state_key(id, &leg.issuer, &leg.cur)) else {
            return TxResult::NoLine;
        };
        let bit = if *id > leg.issuer { LSF_LOW_AUTH } else { LSF_HIGH_AUTH };
        if line["Flags"].as_u64().unwrap_or(0) & bit == 0 {
            return TxResult::NoAuth;
        }
    }
    nft_lp_token_authorized(sandbox, id, &leg)
}

/// ── fixCleanup3_5_0, P8 (NFTokenHelpers.cpp:1054-1063; 9660c6069) ── the tail of `nft::checkTrustlineAuthorized`:
/// an NFT priced in an AMM's LPToken may be paid or received only by an account authorized for both pool assets
/// (`checkLPTokenAuthorization`). Reached after the issuer's own early success, as in rippled.
fn nft_lp_token_authorized(sandbox: &Sandbox, id: &[u8; 20], leg: &crate::tx::offer::Leg) -> TxResult {
    if !crate::ledger::amendments::fix_cleanup_3_5_0_released(sandbox) {
        return TxResult::Success;
    }
    crate::tx::lptoken_auth::check_lp_token_authorization(sandbox, id, &leg.cur, &leg.issuer)
}

/// `nft::checkTrustlineDeepFrozen` (NFTokenHelpers.cpp:1049-1096; DeepFreeze, live): the IOU's issuer must exist
/// (tecNO_ISSUER); the issuer's own issuance passes; no line passes; a line deep-frozen from either side refuses
/// the IOU (tecFROZEN). XRP always passes.
fn nft_trustline_deep_frozen(sandbox: &Sandbox, id: &[u8; 20], amount: &serde_json::Value) -> TxResult {
    const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;
    const LSF_HIGH_DEEP_FREEZE: u64 = 0x0400_0000;
    let Some(leg) = crate::tx::offer::leg_of(amount) else { return TxResult::Success };
    if leg.xrp {
        return TxResult::Success;
    }
    if !sandbox.exists(&keylet::account_root_key(&leg.issuer)) {
        return TxResult::NoIssuer;
    }
    if leg.issuer == *id {
        return TxResult::Success;
    }
    match json_at(sandbox, &keylet::ripple_state_key(id, &leg.issuer, &leg.cur)) {
        Some(line) if line["Flags"].as_u64().unwrap_or(0) & (LSF_LOW_DEEP_FREEZE | LSF_HIGH_DEEP_FREEZE) != 0 => {
            TxResult::Frozen
        }
        _ => TxResult::Success,
    }
}

fn burn_token_offers(sandbox: &mut Sandbox, id: &Hash256) {
    const MAX_DELETABLE: usize = 500;
    let mut budget = MAX_DELETABLE;
    for root in [keylet::nft_sell_offers_key(id), keylet::nft_buy_offers_key(id)] {
        if budget == 0 {
            return;
        }
        let mut keys: Vec<Hash256> = Vec::new();
        let mut page_key = root;
        for _ in 0..1000 {
            let Some(page) = sandbox
                .read(&page_key)
                .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            else { break };
            // Each page from its end (`removeTokenOffersWithLimit`): where the 500 run out, its first ones stay (finding 450).
            for e in page.get("Indexes").and_then(|v| v.as_array()).into_iter().flatten().rev() {
                if let Some(k) = e
                    .as_str()
                    .and_then(|s| hex::decode(s).ok())
                    .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                {
                    keys.push(Hash256(k));
                }
            }
            let next = page.get("IndexNext").map(crate::tx::offer::dirnum).unwrap_or(0);
            if next == 0 {
                break;
            }
            page_key = keylet::dir_page_key(&root, next);
        }
        for k in keys {
            if budget == 0 {
                return;
            }
            if let Some(off) = read_offer(sandbox, k) {
                delete_offer(sandbox, &off);
                budget -= 1;
            }
        }
    }
}

fn read_offer(sandbox: &Sandbox, key: Hash256) -> Option<OfferSle> {
    let data = sandbox.read(&key)?;
    let o: serde_json::Value = serde_json::from_slice(&data).ok()?;
    Some(OfferSle {
        key,
        owner: decode_account_id(&o["Owner"])?,
        nft_id: hash256_from(&o["NFTokenID"])?,
        is_sell: o["Flags"].as_u64().unwrap_or(0) & 1 != 0,
        amount: o["Amount"].clone(),
        owner_node: node_hint(o.get("OwnerNode")),
        offer_node: node_hint(o.get("NFTokenOfferNode")),
        destination: o.get("Destination").and_then(decode_account_id),
        expiration: o.get("Expiration").and_then(|v| v.as_u64()),
    })
}

/// Delete an NFT offer: object + owner-dir entry + token buy/sell-dir entry +
/// the owner's reserve unit.
fn delete_offer(sandbox: &mut Sandbox, offer: &OfferSle) {
    sandbox.delete(offer.key);
    owner_dir_remove(sandbox, &offer.owner, &offer.key, offer.owner_node, false);
    let dir_root = if offer.is_sell {
        keylet::nft_sell_offers_key(&offer.nft_id)
    } else {
        keylet::nft_buy_offers_key(&offer.nft_id)
    };
    dir_remove(sandbox, &dir_root, &offer.key, offer.offer_node, false);
    decrement_owner_count(&offer.owner, sandbox);
}

/// The NFT transfer-fee cut of an XRP price, rippled's arithmetic exactly:
/// `multiply(amount, nft::transferFeeAsRate(fee))` (NFTokenAcceptOffer.cpp
/// :420/:540) runs the Number pipeline — asAmount(rate) is NON-native, so
/// the native×native fast path never applies. Two roundings, both
/// round-half-even: the full product reduced to Number's 16 significant
/// digits, then the STAmount-native conversion at the integer-drop
/// boundary. The /100000 itself is pure exponent arithmetic, exact.
///
/// #106589567 FB2873680731 calibrates it: brokered sale, seller side
/// 40417398 drops at fee 3000 → 1212521.94 → mainnet pays the issuer
/// 1212522 (nearest), floor paid 1212521 — one drop against two account
/// roots, invisible to the probe's key-set compare, cascading the replay's
/// account_hash from ledger 241 of the window on.
fn nft_royalty_drops(drops: u64, fee_units: u128) -> u128 {
    if fee_units == 0 || drops == 0 {
        return 0;
    }
    // `offer::st_multiply` with an XRP result: the two half-even roundings above at the Small scale; at Large330
    // the product keeps nineteen digits and only the conversion to whole drops rounds.
    crate::tx::offer::st_multiply((drops as u128, 0), (fee_units, -5), true).0
}

/// The NFT transfer-fee cut of an IOU price: `multiply(amount, nft::transferFeeAsRate(fee))`
/// (NFTokenAcceptOffer.cpp:422, :541), i.e. STAmount `multiply` = `Number{v1} * Number{v2}` then
/// `STAmount{asset, r}` (STAmount.cpp:1304-1305) with the rate fee/100000 — `offer::st_multiply`, which carries
/// both scales: one half-even reduction of the product to sixteen digits at Small (the /100000 is exponent
/// arithmetic; #106047462 HADA, 950000 × 2500), the product at nineteen digits and then the amount's sixteen at
/// Large330.
fn nft_royalty_iou(seller_side: crate::tx::offer::Me, fee_units: u128) -> crate::tx::offer::Me {
    // Below the smallest amount it is nothing (finding 483).
    crate::tx::offer::as_stamount(crate::tx::offer::st_multiply(seller_side, (fee_units, -5), false), false).unwrap_or((0, 0))
}

#[cfg(test)]
mod royalty_scale_tests {
    use super::*;
    use crate::tx::number::{MantissaScale, ScaleGuard};

    /// `multiply(amount, nft::transferFeeAsRate(fee))` is `Number{v1} * Number{v2}` then `STAmount{asset, r}`
    /// (STAmount.cpp:1304-1305). At the Small scale the product is rounded once, to sixteen digits. At Large330 it
    /// is rounded to NINETEEN and the amount conversion rounds that to sixteen (an IOU) or to whole drops (XRP).
    /// 4.102798089215371 at a fee of 12.345 %: the product 0.506490424113637549995 is …375 rounded once and
    /// …376 through nineteen digits (…37550 is a tie, to even). 2,000,000,000.069999 XRP at 0.005 %:
    /// 100000000003.49995 drops is …004 through sixteen digits (…3.5, to even) and …003 at nineteen.
    #[test]
    fn the_royalty_follows_the_number_scale() {
        let price: crate::tx::offer::Me = (4_102_798_089_215_371, -15);
        assert_eq!(nft_royalty_iou(price, 12_345), (5_064_904_241_136_375, -16));
        assert_eq!(nft_royalty_iou((9_500_000_000_000_000, -10), 2_500), (2_375_000_000_000_000, -11));
        assert_eq!(nft_royalty_drops(2_000_000_000_069_999, 5), 100_000_000_004);
        assert_eq!(nft_royalty_drops(40_417_398, 3_000), 1_212_522);
        let _scale = ScaleGuard::new(MantissaScale::Large330);
        assert_eq!(nft_royalty_iou(price, 12_345), (5_064_904_241_136_376, -16));
        assert_eq!(nft_royalty_iou((9_500_000_000_000_000, -10), 2_500), (2_375_000_000_000_000, -11));
        assert_eq!(nft_royalty_drops(2_000_000_000_069_999, 5), 100_000_000_003);
        assert_eq!(nft_royalty_drops(40_417_398, 3_000), 1_212_522);
    }
}

/// Move `drops` from buyer to seller, carving the NFTokenID-embedded transfer
/// fee (1/100000 units) out for the issuer when NEITHER party is the issuer.
///
/// rippled's gate is `seller != issuer && buyer != issuer`
/// (NFTokenAcceptOffer.cpp:423 direct, :542 brokered): an issuer buying its
/// own token back pays no royalty to itself and the seller keeps the whole
/// price. #106711435 DC521081D420 is the specimen — a brokered sale whose
/// BUYER is the minter; the seller-only test carved 5 % (500000 drops) off
/// the seller and handed it to the buyer (finding 94).
fn pay_xrp_with_transfer_fee(
    sandbox: &mut Sandbox,
    buyer: &[u8; 20],
    seller: &[u8; 20],
    nft_id: &Hash256,
    drops: u64,
) {
    let fee_units = u16::from_be_bytes([nft_id.0[2], nft_id.0[3]]) as u128;
    let issuer = nftpage::issuer_of(nft_id);
    let mut to_issuer = 0u128;
    if fee_units > 0 && issuer != *seller && issuer != *buyer {
        to_issuer = nft_royalty_drops(drops, fee_units);
    }
    adjust_xrp(sandbox, buyer, -(drops as i128));
    adjust_xrp(sandbox, seller, drops as i128 - to_issuer as i128);
    if to_issuer > 0 {
        adjust_xrp(sandbox, &issuer, to_issuer as i128);
    }
}

/// `nft::findToken`: the token as its owner's pages hold it.
pub(crate) fn held(sandbox: &Sandbox, owner: &[u8; 20], id: &Hash256) -> Option<serde_json::Value> {
    let (_, page) = nftpage::locate_token(sandbox, owner, id)?;
    let want = hex::encode_upper(id.0);
    page["NFTokens"].as_array()?.iter().map(|t| &t["NFToken"]).find(|t| t["NFTokenID"].as_str().is_some_and(|i| i.eq_ignore_ascii_case(&want))).cloned()
}

/// Move the token from seller's pages to buyer's, carrying URI along, and
/// settle the reserve deltas from page churn.
pub(crate) fn transfer_token(
    sandbox: &mut Sandbox,
    seller: &[u8; 20],
    buyer: &[u8; 20],
    nft_id: &Hash256,
) -> TxResult {
    let Some(removal) = nftpage::page_remove(sandbox, seller, nft_id) else {
        return TxResult::NoEntry;
    };
    for _ in 0..(u32::from(removal.page_deleted) + removal.pages_merged) {
        decrement_owner_count(seller, sandbox);
    }
    let Some(created) = nftpage::page_insert(sandbox, buyer, removal.entry) else {
        return TxResult::NoSuitableNftPage;
    };
    if created {
        increment_owner_count(buyer, sandbox);
        // fixNFTokenReserve (NFTokenAcceptOffer.cpp:378-399, transferNFToken):
        // when the insert had to CREATE a page, the buyer must hold the
        // reserve for it, judged on the balance AS IT STANDS — post-fee,
        // post-price — against accountReserve(ownerCountAfter). Deliberately
        // NOT the pre-fee form the Mint/CreateOffer gates use: rippled's own
        // comment rules out `preFeeBalance_` here "because NFT is sold for a
        // price", accepting that "the reserve requirement is a few drops
        // higher".
        //
        // #106055317 9982EA5D calibrates it: buyer rfwYSmo7 holds 1798921
        // drops at OwnerCount 3 and accepts a FREE sell offer (Amount "0",
        // Destination = buyer). The new page lifts the count to 4, reserve
        // 1000000 + 4*200000 = 1800000, balance post-fee 1798911 — 1089
        // drops short — so mainnet takes the fee and the token stays with
        // the seller. We moved it: 6 mutations against 1. Eight specimens,
        // one bot family.
        //
        // An unreadable buyer AccountRoot must NOT condemn (the inverted
        // hydration trap): only a parsed Balance is judged. rippled reads
        // the same SLE it just inserted into, so absence there is
        // tecINTERNAL, unreachable with sound hydration.
        let bal = sandbox
            .read(&keylet::account_root_key(buyer))
            .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            .and_then(|a| Some((a["Balance"].as_str()?.parse::<u64>().ok()?, crate::tx::sponsor::reserve(sandbox, &a, 0, 0))));
        if let Some((bal, needs)) = bal {
            if bal < needs {
                return TxResult::InsufficientReserve;
            }
        }
    }
    TxResult::Success
}

impl Transactor for NFTokenAcceptOfferTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "NFTokenAcceptOffer" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("NFTokenSellOffer").is_none()
            && tx.fields.get("NFTokenBuyOffer").is_none()
        {
            return TxResult::Malformed;
        }
        // Finding 328 (fuzz nftokenbuyoffer:drop / nftokenselloffer:drop on
        // 107075103 F2704F9A1074): a broker fee needs BOTH offers and must be
        // positive (NFTokenAcceptOffer.cpp:47-55).
        if let Some(bf) = tx.fields.get("NFTokenBrokerFee") {
            if tx.fields.get("NFTokenSellOffer").is_none() || tx.fields.get("NFTokenBuyOffer").is_none() {
                return TxResult::Malformed;
            }
            let positive = match bf {
                serde_json::Value::String(d) => d.parse::<u64>().map(|v| v > 0).unwrap_or(false),
                serde_json::Value::Object(_) => {
                    keylet::amount_mant_exp(bf).is_some_and(|m| m.0 != 0)
                        && !bf.get("value").and_then(|v| v.as_str()).is_some_and(|v| v.starts_with('-'))
                }
                _ => false,
            };
            if !positive {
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
        // rippled's `checkOffer` (NFTokenAcceptOffer.cpp): a named offer that is
        // the zero hash, or that is not in the ledger, is tecOBJECT_NOT_FOUND —
        // and that verdict is reached BEFORE any of the checks below.
        //
        // An EXPIRED offer passes preclaim. Before fixCleanup3_1_3 `checkOffer`
        // refused it here with tecEXPIRED and it sat on the ledger for ever;
        // under the amendment (NFTokenAcceptOffer.cpp:69-75, rippled 3.3.0) it
        // is let through so that doApply can DELETE it — see finding 245 in
        // do_apply below. The pre-amendment verdict is gone from mainnet.
        let read = |field: &str| -> Result<Option<OfferSle>, TxResult> {
            let Some(v) = tx.fields.get(field) else { return Ok(None) };
            match hash256_from(v) {
                Some(k) if k.0 != [0u8; 32] => match read_offer(sandbox, k) {
                    Some(o) => Ok(Some(o)),
                    None => Err(TxResult::ObjectNotFound),
                },
                _ => Err(TxResult::ObjectNotFound),
            }
        };
        let bo = match read("NFTokenBuyOffer") {
            Ok(o) => o,
            Err(e) => return e,
        };
        let so = match read("NFTokenSellOffer") {
            Ok(o) => o,
            Err(e) => return e,
        };
        // "The account offering to buy must have funds":
        //   accountFunds(view, (*bo)[sfOwner], needed, ...) < needed
        //     -> tecINSUFFICIENT_FUNDS
        // The payer is the BUY OFFER'S OWNER, not the submitter — in brokered
        // mode the broker never funds the purchase, which is why checking the
        // submitter there "doesn't make sense, causes an unnecessary tec", in
        // rippled's own words. With only a sell offer the payer IS the
        // submitter, and rippled skips that check entirely when a buy offer is
        // also present (`if (!bo)`).
        //
        // #106295345 A197E2D3 is the specimen: a brokered accept where the buy
        // offer's owner rHoGeyNk holds 6087454 drops against an OwnerCount of 8
        // — a 2600000 reserve — so 3487454 spendable against a 5069291 offer.
        // Mainnet claims the fee and stops; we had no funds check at all.
        // IN BROKERED MODE, EITHER OFFER'S `Destination` MUST BE THE BROKER.
        // rippled tests BOTH, in preclaim, before the broker-fee arithmetic:
        //     if (auto const dest = bo->at(~sfDestination); dest && *dest != ctx.tx[sfAccount])
        //         return tecNO_PERMISSION;              // and the same for so
        // (NFTokenAcceptOffer.cpp:115-126). A Destination names who may ACCEPT
        // the offer, and in brokered mode that is the broker submitting the
        // transaction — not the counterparty.
        //
        // We read only ONE offer to check this — `sell_ref.or(buy_ref)` in
        // do_apply — so with both offers named we tested the SELL side and
        // never looked at the BUY side at all.
        //
        // #106368924 53DA72C2: the sell offer's Destination IS the broker
        // rpZqTPC8 (fine), while the buy offer names rDeizxSRo6JH — someone
        // else entirely. Mainnet claims the fee with tecNO_PERMISSION; we
        // brokered the sale, moved the token and paid out 5074492 drops plus a
        // 508-drop broker fee. 7 mutations against 1.
        if let (Some(b), Some(sl)) = (&bo, &so) {
            // Brokered mode's consistency checks, rippled's order
            // (NFTokenAcceptOffer.cpp:95-113, rippled 3.3.0) — finding 267:
            //   same token            -> tecNFTOKEN_BUY_SELL_MISMATCH
            //   same asset            -> tecNFTOKEN_BUY_SELL_MISMATCH
            //   no loop (same owner)  -> tecCANT_ACCEPT_OWN_NFTOKEN_OFFER
            //   so.Amount > bo.Amount -> tecINSUFFICIENT_PAYMENT
            // then the two Destination checks below, then the broker fee.
            if b.nft_id != sl.nft_id {
                return TxResult::NftokenBuySellMismatch;
            }
            if !nft_same_asset(&b.amount, &sl.amount) {
                return TxResult::NftokenBuySellMismatch;
            }
            if b.owner == sl.owner {
                return TxResult::CantAcceptOwnNftOffer;
            }
            if nft_amount_gt(&sl.amount, &b.amount) {
                return TxResult::InsufficientPayment;
            }
            for d in [b.destination, sl.destination].into_iter().flatten() {
                if d != tx.account {
                    if std::env::var("DX_NFT").is_ok() {
                        eprintln!("DX_NFT accept-preclaim REFUSE broker-destination {}", hex::encode(d));
                    }
                    return TxResult::NoPermission;
                }
            }
            // "The broker can specify an amount that represents their cut; if
            // they have, ensure that the seller will get at least as much as
            // they want to get *after* this fee is accounted for" (:129-142):
            //   fee.asset != bo.asset      -> tecNFTOKEN_BUY_SELL_MISMATCH
            //   fee >= bo.Amount           -> tecINSUFFICIENT_PAYMENT
            //   so.Amount > bo.Amount - fee -> tecINSUFFICIENT_PAYMENT
            // #106945777 72D0814A5F3B and #106945810 D921F504F064 (rpx9JThQ,
            // "xrp.cafe - sale"): buy 7822353 / fee 122354 against an ask of
            // 7700000 — the seller would net 7699999, ONE DROP short; and buy
            // 2000000 / fee 31781 against 1968220, short by one drop again.
            // Mainnet claims the 30-drop fee and leaves both offers; we
            // brokered the sale, moved the token and paid everyone out.
            if let Some(fee) = tx.fields.get("NFTokenBrokerFee") {
                if !nft_same_asset(fee, &b.amount) {
                    return TxResult::NftokenBuySellMismatch;
                }
                if !nft_amount_gt(&b.amount, fee) {
                    return TxResult::InsufficientPayment;
                }
                let Some(net) = nft_amount_sub(&b.amount, fee) else {
                    return TxResult::InsufficientPayment;
                };
                if nft_amount_gt(&sl.amount, &net) {
                    if std::env::var("DX_NFT").is_ok() {
                        eprintln!("DX_NFT accept-preclaim REFUSE ask-not-covered-after-broker-fee");
                    }
                    return TxResult::InsufficientPayment;
                }
                // The broker must be able to receive the fee (NFTokenAcceptOffer.cpp:153-165).
                if !nft_is_xrp(fee) {
                    for r in [
                        nft_trustline_authorized(sandbox, &tx.account, fee),
                        nft_trustline_deep_frozen(sandbox, &tx.account, fee),
                    ] {
                        if !r.is_success() {
                            return r;
                        }
                    }
                }
            }
        }
        // Finding 397 (soak #26 receipt, mainnet #107190696 072B81D6348C): rippled's per-offer blocks
        // (NFTokenAcceptOffer.cpp:169-296), in its order and in BOTH modes — the offer's type, "an account can't
        // accept an offer it placed", the token-ownership test, the Destination test (direct mode), then the funds
        // test and the trust-line tests — and then the transfer-fee tail (:298-334). All of it is preclaim, so it
        // answers before do_apply deletes an expired offer. We ran only the funds tests here and the rest in
        // do_apply: a direct accept of a sell offer naming another Destination, by an acceptor short of the price,
        // answered tecINSUFFICIENT_FUNDS where mainnet says tecNO_PERMISSION.
        if let Some(b) = &bo {
            if b.is_sell {
                return TxResult::NftokenOfferTypeMismatch;
            }
            if b.owner == tx.account {
                return TxResult::CantAcceptOwnNftOffer;
            }
            if so.is_none() {
                // Direct mode: the acceptor sells, so it must hold the token and, if the offer names one, be
                // its Destination.
                if nftpage::locate_token(sandbox, &tx.account, &b.nft_id).is_none() {
                    return TxResult::NoPermission;
                }
                if b.destination.is_some_and(|d| d != tx.account) {
                    return TxResult::NoPermission;
                }
            }
            if nft_funds_short(sandbox, &b.owner, &b.amount) {
                return TxResult::InsufficientFunds;
            }
            if !nft_is_xrp(&b.amount) {
                let mut checks = vec![nft_trustline_authorized(sandbox, &b.owner, &b.amount)];
                if so.is_none() {
                    checks.push(nft_trustline_authorized(sandbox, &tx.account, &b.amount));
                    checks.push(nft_trustline_deep_frozen(sandbox, &tx.account, &b.amount));
                }
                if let Some(r) = checks.into_iter().find(|r| !r.is_success()) {
                    return r;
                }
            }
        }
        if let Some(s) = &so {
            if !s.is_sell {
                return TxResult::NftokenOfferTypeMismatch;
            }
            if s.owner == tx.account {
                return TxResult::CantAcceptOwnNftOffer;
            }
            // The seller must own the token.
            if nftpage::locate_token(sandbox, &s.owner, &s.nft_id).is_none() {
                return TxResult::NoPermission;
            }
            if bo.is_none() {
                if s.destination.is_some_and(|d| d != tx.account) {
                    return TxResult::NoPermission;
                }
                if nft_funds_short(sandbox, &tx.account, &s.amount) {
                    return TxResult::InsufficientFunds;
                }
            }
            if !nft_is_xrp(&s.amount) {
                let mut checks = vec![nft_trustline_authorized(sandbox, &s.owner, &s.amount)];
                if bo.is_none() {
                    checks.push(nft_trustline_authorized(sandbox, &tx.account, &s.amount));
                }
                checks.push(nft_trustline_deep_frozen(sandbox, &s.owner, &s.amount));
                if let Some(r) = checks.into_iter().find(|r| !r.is_success()) {
                    return r;
                }
            }
        }
        // The transfer-fee tail: an IOU-priced NFT with a transfer fee pays its minter a cut, so the minter needs
        // a line for that IOU unless the token may create one or the minter issues it (fixEnforceNFTokenTrustline),
        // and must be authorized for it and not deep-frozen on it (fixEnforceNFTokenTrustlineV2).
        if let Some(offer) = bo.as_ref().or(so.as_ref()) {
            const K_FLAG_CREATE_TRUST_LINES: u16 = 0x0004;
            let id = offer.nft_id;
            let xfer_fee = u16::from_be_bytes([id.0[2], id.0[3]]);
            if xfer_fee != 0 && !nft_is_xrp(&offer.amount) {
                if let Some(leg) = crate::tx::offer::leg_of(&offer.amount) {
                    let minter = nftpage::issuer_of(&id);
                    if nftpage::flags_of(&id) & K_FLAG_CREATE_TRUST_LINES == 0
                        && minter != leg.issuer
                        && !sandbox.exists(&keylet::ripple_state_key(&minter, &leg.issuer, &leg.cur))
                    {
                        return TxResult::NoLine;
                    }
                    for r in [
                        nft_trustline_authorized(sandbox, &minter, &offer.amount),
                        nft_trustline_deep_frozen(sandbox, &minter, &offer.amount),
                    ] {
                        if !r.is_success() {
                            return r;
                        }
                    }
                }
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let sell_ref = tx.fields.get("NFTokenSellOffer").and_then(hash256_from);
        let buy_ref = tx.fields.get("NFTokenBuyOffer").and_then(hash256_from);

        // Finding 245 — rippled 3.3.0, fixCleanup3_1_3 (NFTokenAcceptOffer.cpp
        // :446-477): the FIRST act of doApply is to delete every named offer
        // that has expired — `hasExpired(view(), (*offer)[~sfExpiration])`,
        // parentCloseTime >= Expiration, buy then sell — and, if any was,
        // return tecEXPIRED. The tec reset then re-applies exactly those
        // erasures (Transactor.cpp processPersistentChanges: ltNFTOKEN_OFFER
        // and ltCREDENTIAL survive a tecEXPIRED), so the offer, its owner-dir
        // and offer-dir links and the owner's reserve unit all go while the
        // accept itself never happens.
        // #106898039 8C6528F472A7 — and fourteen more tries by rNBpHhJcev
        // through #106898413: sell offer FBA94DA4 (Amount 0, Destination the
        // submitter) expired at 842038938, four days before the parent close
        // 842389472. Mainnet deleted it and claimed the fee; we moved the
        // token and wrote its pages every time.
        let close = sandbox.base().header.close_time as u64;
        let mut found_expired = false;
        for key in [buy_ref, sell_ref].into_iter().flatten() {
            if let Some(o) = read_offer(sandbox, key) {
                if o.expiration.is_some_and(|e| close >= e) {
                    delete_offer(sandbox, &o);
                    found_expired = true;
                }
            }
        }
        if found_expired {
            return TxResult::Expired;
        }

        // Brokered mode: both offers named; tx.account is the broker.
        if let (Some(sk), Some(bk)) = (sell_ref, buy_ref) {
            let (Some(sell), Some(buy)) = (read_offer(sandbox, sk), read_offer(sandbox, bk))
            else {
                // A named NFT offer that isn't there is tecOBJECT_NOT_FOUND,
                // not tecNO_ENTRY (NFTokenAcceptOffer::preclaim's checkOffer).
                return TxResult::ObjectNotFound;
            };
            let seller = sell.owner;
            let buyer = buy.owner;
            // "The two offers may not form a loop. A broker may not sell the
            // token to the current owner of the token"
            // (NFTokenAcceptOffer.cpp:105-108): buyer == seller is
            // tecCANT_ACCEPT_OWN_NFTOKEN_OFFER, checked BEFORE ownership.
            // #106714409 DB792CF854A2 (finding 100): broker rpx9JT brokers
            // r3DuY4i5's buy offer against r3DuY4i5's own sell offer; we ran
            // the sale (seven writes) where mainnet claims the fee. The
            // per-offer rule below — an account can't accept an offer it
            // placed (:165-167, :224-226) — also applies in brokered mode.
            if buyer == seller
                || buyer == tx.account
                || seller == tx.account
            {
                return TxResult::CantAcceptOwnNftOffer;
            }
            // "The seller must own the token" (NFTokenAcceptOffer.cpp:229):
            // a stale offer whose owner no longer holds the NFToken is
            // tecNO_PERMISSION — not the tecNO_ENTRY our transfer_token
            // surfaced later.
            if nftpage::locate_token(sandbox, &seller, &sell.nft_id).is_none() {
                if std::env::var("DX_NFT").is_ok() {
                    eprintln!(
                        "DX_NFT accept-preclaim REFUSE owns-token: seller={} nft={}",
                        hex::encode(seller),
                        hex::encode(sell.nft_id.0)
                    );
                }
                return TxResult::NoPermission;
            }
            // rippled deletes BOTH offers first (doApply, before any payout
            // or the token move): by the time transferNFToken judges the
            // buyer's reserve, the buyer's own buy offer no longer counts
            // against them. Deleting after the check would judge
            // reserve(count + 1) — one unit (200000 drops) too strict. The
            // final state is order-independent; only the check's inputs care.
            delete_offer(sandbox, &sell);
            delete_offer(sandbox, &buy);
            // Broker keeps the buy/sell spread; an explicit BrokerFee is the
            // broker's cut, the rest of the buy amount goes to the seller.
            if let Some(drops) = buy.amount.as_str().and_then(|s| s.parse::<u64>().ok()) {
                let broker_fee = tx
                    .fields
                    .get("NFTokenBrokerFee")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let to_seller = drops.saturating_sub(broker_fee);
                if !has_drops(sandbox, &buyer, drops) {
                    return TxResult::TecFailedProcessing;
                }
                adjust_xrp(sandbox, &buyer, -(drops as i128));
                if broker_fee > 0 {
                    adjust_xrp(sandbox, &tx.account, broker_fee as i128);
                }
                pay_settle_seller(sandbox, &buyer, &seller, &sell.nft_id, to_seller);
            } else {
                // IOU-priced brokered sale: same shape over trust lines.
                let bf = tx.fields.get("NFTokenBrokerFee");
                let paid = pay_iou_with_transfer_fee(
                    sandbox, &buyer, &seller, &sell.nft_id, &buy.amount,
                    Some((&tx.account, bf)),
                );
                if !paid.is_success() {
                    return paid;
                }
            }
            return transfer_token(sandbox, &seller, &buyer, &sell.nft_id);
        }

        // Direct mode.
        let Some(offer) = sell_ref.or(buy_ref).and_then(|k| read_offer(sandbox, k)) else {
            // #105786567 63597143: the offer was already gone, and mainnet
            // reports tecOBJECT_NOT_FOUND for it.
            return TxResult::ObjectNotFound;
        };
        // The offer's type, "an account can't accept an offer it placed" (finding 100), the ownership test
        // (#106333939 2FEB03EC: a stale sell offer is tecNO_PERMISSION) and the Destination test are preclaim's,
        // in rippled's order (finding 397).
        let (seller, buyer) = if offer.is_sell {
            (offer.owner, tx.account)
        } else {
            (tx.account, offer.owner)
        };
        // Offer deleted FIRST — same order as rippled's doApply (see the
        // brokered arm's note): a buy-offer accept must not count the
        // buyer's own offer toward the reserve judged in transfer_token.
        delete_offer(sandbox, &offer);
        if let Some(drops) = offer.amount.as_str().and_then(|s| s.parse::<u64>().ok()) {
            if !has_drops(sandbox, &buyer, drops) {
                return TxResult::TecFailedProcessing;
            }
            if drops > 0 {
                pay_xrp_with_transfer_fee(sandbox, &buyer, &seller, &offer.nft_id, drops);
            }
        } else {
            let paid = pay_iou_with_transfer_fee(sandbox, &buyer, &seller, &offer.nft_id, &offer.amount, None);
            if !paid.is_success() {
                return paid;
            }
        }
        transfer_token(sandbox, &seller, &buyer, &offer.nft_id)
    }
}

/// IOU-priced settlement: buyer's line down by the full amount, the NFT
/// issuer's line up by the transfer-fee cut (fee_units/100000, floor),
/// the seller's line up by the rest — all against the CURRENCY issuer,
/// exactly the three RippleStates rippled's accountSend chain writes.
/// #106047462 990F1EBD: 950000 HADA at fee 2500 → 23750 to the NFT
/// issuer, 926250 to the seller; we had left all three lines untouched
/// ("value movement over trust lines is not modeled yet", 7v10).
/// `line_adjust` no-ops when a party IS the currency issuer, matching
/// redeem/issue semantics.
fn pay_iou_with_transfer_fee(
    sandbox: &mut Sandbox,
    buyer: &[u8; 20],
    seller: &[u8; 20],
    nft_id: &Hash256,
    amount_json: &serde_json::Value,
    broker: Option<(&[u8; 20], Option<&serde_json::Value>)>,
) -> TxResult {
    use crate::tx::offer as ox;
    let (Some(leg), Some(value)) = (
        ox::leg_of(amount_json),
        crate::ledger::keylet::amount_mant_exp(amount_json),
    ) else {
        return TxResult::Success;
    };
    if leg.xrp || value.0 == 0 {
        return TxResult::Success;
    }
    let broker_cut = broker
        .and_then(|(_, fee)| crate::ledger::keylet::amount_mant_exp(fee?))
        .unwrap_or((0, 0));
    // Seller's side is what remains after the broker's cut; the NFT
    // transfer fee is carved from THAT (rippled brokered mode pays the
    // broker first and `pay()`s the remainder, which carves the cut).
    // Both are `amount -= cut` (finding 479).
    let less = |a, b| ox::stamount_signed_add(false, a, true, b).1;
    let seller_side = less(value, broker_cut);
    let fee_units = u16::from_be_bytes([nft_id.0[2], nft_id.0[3]]) as u128;
    let nft_issuer = nftpage::issuer_of(nft_id);
    // Same issuer gate as the XRP flavor: no royalty when the buyer or the
    // seller IS the issuer (NFTokenAcceptOffer.cpp:542, finding 94).
    let has_cut = fee_units > 0 && seller_side.0 > 0 && nft_issuer != *seller && nft_issuer != *buyer;
    let nft_cut = if has_cut { nft_royalty_iou(seller_side, fee_units) } else { (0, 0) };
    if std::env::var("DX_NFT").is_ok() {
        eprintln!(
            "DX_NFT pay_iou value={value:?} seller_side={seller_side:?} nft_cut={nft_cut:?} buyer={} seller={} nft_issuer={}",
            hex::encode(buyer),
            hex::encode(seller),
            hex::encode(nft_issuer)
        );
    }
    // Finding 48 (#106677548): every leg is a rippled `pay()` = accountSend
    // FROM THE BUYER (NFTokenAcceptOffer.cpp:491-503 direct, 570-596
    // brokered) — and accountSend grosses the SENDER's debit by the LEG
    // issuer's TransferRate (receiver stays net, the issuer's fee burns).
    // The single flat buyer debit here left the buyer 475 HADA rich on a
    // 950,000 sale under the issuer's 1.0005 rate. A send whose party IS
    // the leg issuer carries no fee (rippleSend's direct arm), and a
    // buyer-to-self send (buyer == NFT issuer collecting their own
    // royalty) is a no-op, though the seller still parts with the cut.
    let rate = ox::transfer_rate(sandbox, &leg);
    let mut pay = |to: &[u8; 20], net: crate::tx::offer::Me| {
        if to == buyer {
            return true;
        }
        // The credit goes first and the debit makes a line where none is left: one on which the buyer owes (finding 481).
        let has_line = net.0 == 0 || *buyer == leg.issuer || sandbox.exists(&keylet::ripple_state_key(buyer, &leg.issuer, &leg.cur));
        // Finding 400: accountSend grosses with `multiply(saAmount, transferRate)` (TokenHelpers.cpp:869) —
        // STAmount multiply, `Number{v1} * Number{v2}`, NEAREST at 16 digits — not the payment engine's
        // round-up `mulRatio` that `gross_in` models. #107211701 AFDE9336FA6F: 211299.047746283 SOLO at the
        // issuer's 1.0001 is …0576|283; mainnet debits …0576, the round-up debited …0577 (buyer line 1 ulp low).
        let gross = match (*buyer == leg.issuer || *to == leg.issuer, rate) {
            (false, Some(r)) => ox::as_stamount(ox::st_multiply(net, (r as u128, -9), false), false).unwrap_or_else(|()| {
                crate::flow::exception::throw_overflow(); // finding 482
                net
            }),
            _ => net,
        };
        ox::move_leg_gross(sandbox, buyer, to, &leg, net, gross);
        has_line && !owes_issuer(sandbox, buyer, &leg) && !owes_issuer(sandbox, to, &leg)
    };
    if let Some((to, _)) = broker {
        if broker_cut.0 > 0 && !pay(to, broker_cut) {
            return TxResult::InsufficientFunds;
        }
    }
    // Finding 483: a royalty of nothing is not paid, but with a broker both sides are looked at all the same.
    if has_cut && (nft_cut.0 > 0 || broker.is_some()) && !pay(&nft_issuer, nft_cut) {
        return TxResult::InsufficientFunds;
    }
    let rest = less(seller_side, nft_cut);
    if (rest.0 > 0 || broker.is_none()) && !pay(seller, rest) {
        return TxResult::InsufficientFunds;
    }
    TxResult::Success
}

/// Finding 434: `NFTokenAcceptOffer::pay` looks at both sides after each payment (`accountFunds(...).signum() < 0`): one whose line is below zero, a
/// payer who can't cover the transfer fee or a receiver who owes the issuer more than they were paid, ends the sale with tecINSUFFICIENT_FUNDS.
fn owes_issuer(sandbox: &Sandbox, id: &[u8; 20], leg: &crate::tx::offer::Leg) -> bool {
    use crate::tx::offer as ox;
    if *id == leg.issuer || ox::frozen_ter(sandbox, leg, id) == Some(TxResult::Frozen) {
        return false;
    }
    json_at(sandbox, &keylet::ripple_state_key(id, &leg.issuer, &leg.cur)).is_some_and(|line| {
        let balance = line["Balance"]["value"].as_str().unwrap_or("0");
        let zero = keylet::amount_mant_exp(&line["Balance"]).is_none_or(|m| m.0 == 0);
        !zero && balance.starts_with('-') == (*id < leg.issuer)
    })
}

/// Credit the seller with `drops`, carving the transfer fee for the issuer.
/// Brokered-mode seller leg: the buyer was already debited the full buy
/// amount and the broker paid; carve the issuer's cut from what remains —
/// unless the buyer or the seller is the issuer (NFTokenAcceptOffer.cpp:542,
/// finding 94).
fn pay_settle_seller(
    sandbox: &mut Sandbox,
    buyer: &[u8; 20],
    seller: &[u8; 20],
    nft_id: &Hash256,
    drops: u64,
) {
    let fee_units = u16::from_be_bytes([nft_id.0[2], nft_id.0[3]]) as u128;
    let issuer = nftpage::issuer_of(nft_id);
    let mut to_issuer = 0u128;
    if fee_units > 0 && issuer != *seller && issuer != *buyer {
        to_issuer = nft_royalty_drops(drops, fee_units);
    }
    adjust_xrp(sandbox, seller, drops as i128 - to_issuer as i128);
    if to_issuer > 0 {
        adjust_xrp(sandbox, &issuer, to_issuer as i128);
    }
}

// ---------------------------------------------------------------------------
// NFTokenCancelOffer
// ---------------------------------------------------------------------------

pub struct NFTokenCancelOfferTransactor;

impl Transactor for NFTokenCancelOfferTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "NFTokenCancelOffer" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("NFTokenOffers").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        // ONE UNCANCELLABLE OFFER FAILS THE WHOLE TRANSACTION.
        // `NFTokenCancelOffer::preclaim` is a `find_if` over sfNFTokenOffers
        // returning tecNO_PERMISSION on the FIRST id the submitter may not
        // cancel. An id is cancellable when: it is absent (assumed already
        // consumed), or it has EXPIRED (anyone may cancel), or the submitter is
        // the offer's Owner, or the submitter is its Destination. Anything else
        // — including an id that resolves to a non-NFTokenOffer — is refused.
        //
        // The comment in do_apply named the three authorisations ("owner,
        // destination, or expiry all authorize") and nothing ever checked that
        // ONE OF THEM HOLDS; we deleted whatever we could read.
        //
        // #106029108 F48C0E1D: rpZqTPC8 cancels AF7F9FBF, owned by rP4pHjuJ and
        // destined for rpx9JThQ — neither is the submitter — with Expiration
        // 839103987 against a parent close of 839022091, so it is NOT expired.
        // Mainnet claims the fee with tecNO_PERMISSION; we returned tesSUCCESS.
        // Identical mutation sets, 1 v 1 — only the result code was wrong.
        let close = sandbox.base().header.close_time as u64;
        if let Some(offers) = tx.fields.get("NFTokenOffers").and_then(|v| v.as_array()) {
            for oref in offers {
                let Some(key) = hash256_from(oref) else { continue };
                // ⚠ An id we cannot READ is skipped, exactly as rippled skips a
                // missing one — but that makes hydration load-bearing: without
                // the offer object this check passes everything. The probe
                // fetches each NFTokenOffers id for precisely this reason.
                let Some(o) = sandbox
                    .read(&key)
                    .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                else {
                    continue;
                };
                // The read is `keylet::child(id)` (NFTokenCancelOffer.cpp:53), and ltCHILD
                // admits every type but a DirectoryNode (Keylet.cpp:19-20): a directory id
                // reads as absent and is skipped like a consumed offer (devnet 653983
                // 0C401DAA4542, tesSUCCESS). Any other non-offer is refused.
                match o.get("LedgerEntryType").and_then(|v| v.as_str()) {
                    Some("DirectoryNode") => continue,
                    Some("NFTokenOffer") => {}
                    _ => return TxResult::NoPermission,
                }
                let expired = o
                    .get("Expiration")
                    .and_then(|v| v.as_u64())
                    .is_some_and(|e| e != 0 && close >= e);
                if expired
                    || o.get("Owner").and_then(decode_account_id) == Some(tx.account)
                    || o.get("Destination").and_then(decode_account_id) == Some(tx.account)
                {
                    continue;
                }
                return TxResult::NoPermission;
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let offers = match tx.fields.get("NFTokenOffers").and_then(|v| v.as_array()) {
            Some(arr) => arr.clone(),
            None => return TxResult::Malformed,
        };
        // NFTokenOffers entries are ledger indexes (Hash256), and the canceler
        // need not own them (owner, destination, or expiry all authorize) —
        // the reserve refund lands on each OFFER's owner.
        for offer_ref in &offers {
            let Some(key) = hash256_from(offer_ref) else { continue };
            let Some(offer) = read_offer(sandbox, key) else { continue };
            delete_offer(sandbox, &offer);
        }
        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// NFTokenModify (XLS-46, tt 61)
// ---------------------------------------------------------------------------

pub struct NFTokenModifyTransactor;

impl Transactor for NFTokenModifyTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "NFTokenModify" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("NFTokenID").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }
        // WHO MAY MODIFY AN NFT. `NFTokenModify::preclaim`, after the
        // existence test (NFTokenModify.cpp):
        //   if ((getFlags(id) & kFlagMutable) == 0)          -> tecNO_PERMISSION
        //   if (issuer != account) { minter = issuer's sfNFTokenMinter;
        //                            if (minter != account) -> tecNO_PERMISSION }
        // Both the mutability AND the authorisation live in the NFTokenID
        // itself — flags in bytes 0..2, ISSUER in bytes 4..24 — so neither is a
        // transaction field, and neither was checked here at all.
        //
        // #106374615 / #106377813 / #106374147 are one bot retrying the same
        // modify. NFTokenID 00182710CE07D0D9…: flags 0x0018, so lsfMutable IS
        // set and that gate passes — but the issuer is
        // rK8PZ2r6dSYRJUv5686wc2aesXe2zaLRXZ while the submitter is
        // rLGHuf125sJV9d6g2hcK2HzKrDH2j45dPQ, and the issuer's `NFTokenMinter`
        // is rKqqb5QZXVAL3VqXJL6obfRGeHou1DtyBV — a THIRD account. Mainnet
        // claims the fee with tecNO_PERMISSION; we rewrote the URI (2 muts v 1).
        let id_hex = tx.fields.get("NFTokenID").and_then(|v| v.as_str()).unwrap_or("");
        // Finding 368 (campaign 19 1-14 / 1-15 / 1-29): the token must be
        // FOUND in the owner's pages first — `findToken(owner) → tecNO_ENTRY`
        // precedes both permission tests (NFTokenModify.cpp:40-41). A modify
        // of a burned or elsewhere-held NFT is tecNO_ENTRY, not the
        // tecNO_PERMISSION its flags would earn.
        if let Some(id) = tx.fields.get("NFTokenID").and_then(hash256_from) {
            let owner = tx.fields.get("Owner").and_then(decode_account_id).unwrap_or(tx.account);
            if nftpage::locate_token(sandbox, &owner, &id).is_none() {
                return TxResult::NoEntry;
            }
        }
        if id_hex.len() == 64 {
            if let Ok(flags) = u16::from_str_radix(&id_hex[0..4], 16) {
                if flags & 0x0010 == 0 {
                    return TxResult::NoPermission; // not lsfMutable
                }
            }
            if let Some(issuer) = decode_account_id(&serde_json::json!(&id_hex[8..48])) {
                if issuer != tx.account {
                    // ⚠ Only condemn an issuer we can actually READ. An
                    // unhydrated AccountRoot would make this fire on EVERY
                    // cross-issuer modify — the inverse of the usual trap, where
                    // a missing object makes a check vacuous. The probe hydrates
                    // it from the NFTokenID for exactly this reason.
                    if let Some(sle) = sandbox
                        .read(&keylet::account_root_key(&issuer))
                        .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
                    {
                        let minter = sle.get("NFTokenMinter").and_then(decode_account_id);
                        if minter != Some(tx.account) {
                            return TxResult::NoPermission;
                        }
                    }
                }
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let Some(id) = tx.fields.get("NFTokenID").and_then(hash256_from) else {
            return TxResult::Malformed;
        };
        let owner = tx
            .fields
            .get("Owner")
            .and_then(decode_account_id)
            .unwrap_or(tx.account);

        let Some((page_key, mut page)) = nftpage::locate_token(sandbox, &owner, &id) else {
            return TxResult::NoEntry;
        };
        let id_hex = hex::encode_upper(id.0);
        if let Some(arr) = page.get_mut("NFTokens").and_then(|v| v.as_array_mut()) {
            for e in arr.iter_mut() {
                if e["NFToken"]["NFTokenID"].as_str().unwrap_or("").eq_ignore_ascii_case(&id_hex) {
                    match tx.fields.get("URI") {
                        Some(uri) => e["NFToken"]["URI"] = uri.clone(),
                        None => {
                            e["NFToken"].as_object_mut().map(|o| o.remove("URI"));
                        }
                    }
                    break;
                }
            }
        }
        sandbox.write(page_key, serde_json::to_vec(&page).unwrap_or_default());
        TxResult::Success
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::state::LedgerState;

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
                "Sequence": 7,
                "OwnerCount": 0,
                "Flags": 0,
            });
            state
                .state_map
                .insert(keylet::account_root_key(id), serde_json::to_vec(&acct).unwrap())
                .unwrap();
        }
        state
    }

    fn mint_tx(account: [u8; 20], taxon: u32) -> TxFields {
        TxFields {
            account,
            tx_type: "NFTokenMint".into(),
            fee: 10,
            sequence: 7,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({ "NFTokenTaxon": taxon, "Flags": 8 }),
            inner_batch: false,
        }
    }

    fn page_tokens(sb: &Sandbox, owner: &[u8; 20]) -> Vec<String> {
        sb.read(&nftpage::max_page_key(owner))
            .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            .and_then(|p| {
                p["NFTokens"].as_array().map(|a| {
                    a.iter()
                        .filter_map(|e| e["NFToken"]["NFTokenID"].as_str().map(str::to_string))
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    /// An account can opt out of receiving NFT offers with
    /// `lsfDisallowIncomingNFTokenOffer`, and rippled's shared
    /// `tokenOfferCreatePreclaim` (NFTokenHelpers.cpp:824) refuses a buy offer
    /// naming such an owner with tecNO_PERMISSION. #105846674 5C367CC0 and
    /// #105875898 19B473AE/677DB175 are exactly that: mainnet claims the fee
    /// in one mutation, we created the offer in five.
    #[test]
    fn a_buy_offer_is_refused_when_the_owner_disallows_incoming_nft_offers() {
        let owner = [0x01u8; 20];
        let buyer = [0x02u8; 20];
        let state = make_state(&[(owner, 500_000_000), (buyer, 500_000_000)]);
        let mut sb = Sandbox::new(&state);
        assert_eq!(NFTokenMintTransactor.do_apply(&mint_tx(owner, 0), &mut sb), TxResult::Success);
        let id = page_tokens(&sb, &owner).first().expect("token minted").clone();

        let tx = TxFields {
            account: buyer,
            tx_type: "NFTokenCreateOffer".into(),
            fee: 12,
            sequence: 3,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "NFTokenID": id, "Amount": "1000000",
                "Owner": hex::encode(owner), "Flags": 0,
            }),
            inner_batch: false,
        };
        // Nothing else about the offer changes — only the owner's opt-out.
        assert_eq!(
            NFTokenCreateOfferTransactor.preclaim(&tx, &sb),
            TxResult::Success,
            "a buy offer against a willing owner stands",
        );

        let akey = keylet::account_root_key(&owner);
        let mut acct: serde_json::Value =
            serde_json::from_slice(&sb.read(&akey).unwrap()).unwrap();
        acct["Flags"] = serde_json::json!(0x0400_0000u64);
        sb.write(akey, serde_json::to_vec(&acct).unwrap());

        assert_eq!(
            NFTokenCreateOfferTransactor.preclaim(&tx, &sb),
            TxResult::NoPermission,
            "but not once that owner disallows incoming NFT offers",
        );
    }

    /// A token minted WITHOUT `tfTransferable` (NFTokenID flags lack 0x0008) can be offered only by
    /// its issuer or by the issuer's current `NFTokenMinter`. rippled `nft::tokenOfferCreatePreclaim`
    /// (NFTokenHelpers.cpp:853-860 in 3.4.1):
    ///
    /// ```text
    /// if (nftIssuer != acctID && ((nftFlags & nft::kFlagTransferable) == 0)) {
    ///     auto const root = view.read(keylet::account(nftIssuer));
    ///     if (auto minter = (*root)[~sfNFTokenMinter]; minter != acctID)
    ///         return tefNFTOKEN_IS_NOT_TRANSFERABLE;
    /// }
    /// ```
    ///
    /// A tef never reaches a ledger on its own, but it does decide one: an inner of an AllOrNothing
    /// Batch that fails with it discards the whole batch. #108425329 Batch E55428066A4D
    /// (rKRQCkc9, three NFTokenCreateOffer sell inners): inner 2E0214E69CD3 offers
    /// 00000000E450FC6F…05F34804, issued by rMFNnkPv which has no NFTokenMinter. Mainnet applied the
    /// outer alone (1 node); we created all three offers (8 nodes) and the ledger went unsigned.
    #[test]
    fn a_non_transferable_token_offered_by_a_stranger_is_tef_not_transferable() {
        let issuer = [0x01u8; 20];
        let holder = [0x02u8; 20];
        let state = make_state(&[(issuer, 500_000_000), (holder, 500_000_000)]);
        let mut sb = Sandbox::new(&state);
        let ikey = keylet::account_root_key(&issuer);
        let set_minter = |sb: &mut Sandbox, minter: Option<[u8; 20]>| {
            let mut a: serde_json::Value = serde_json::from_slice(&sb.read(&ikey).unwrap()).unwrap();
            match minter {
                Some(m) => a["NFTokenMinter"] = serde_json::json!(hex::encode(m)),
                None => {
                    a.as_object_mut().unwrap().remove("NFTokenMinter");
                }
            }
            sb.write(ikey, serde_json::to_vec(&a).unwrap());
        };

        // The holder mints on the issuer's behalf, without tfTransferable: the token sits in the
        // HOLDER's page and names the ISSUER.
        set_minter(&mut sb, Some(holder));
        let mut mint = mint_tx(holder, 0);
        mint.fields["Flags"] = serde_json::json!(0);
        mint.fields["Issuer"] = serde_json::json!(hex::encode(issuer));
        assert_eq!(NFTokenMintTransactor.do_apply(&mint, &mut sb), TxResult::Success);
        let id = page_tokens(&sb, &holder).first().expect("token minted").clone();
        assert_eq!(&id[..4], "0000", "the token is not transferable");
        assert_eq!(&id[8..48], hex::encode_upper(issuer).as_str(), "and names the issuer");

        let tx = TxFields {
            account: holder,
            tx_type: "NFTokenCreateOffer".into(),
            fee: 0,
            sequence: 8,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({ "NFTokenID": id, "Amount": "0", "Flags": 1 }),
            inner_batch: true,
        };
        assert_eq!(
            NFTokenCreateOfferTransactor.preclaim(&tx, &sb),
            TxResult::Success,
            "the issuer's current minter may offer it",
        );

        // Nothing else changes — only the issuer no longer names the holder as its minter.
        set_minter(&mut sb, None);
        let got = NFTokenCreateOfferTransactor.preclaim(&tx, &sb);
        assert_eq!(got, TxResult::NftokenIsNotTransferable, "a stranger may not");
        assert_eq!(got.code_str(), "tefNFTOKEN_IS_NOT_TRANSFERABLE");
        assert!(!got.is_claimed(), "a tef claims no fee and never stands in a ledger");

        set_minter(&mut sb, Some(issuer));
        assert_eq!(
            NFTokenCreateOfferTransactor.preclaim(&tx, &sb),
            TxResult::NftokenIsNotTransferable,
            "nor when the minter is somebody else",
        );
    }

    #[test]
    fn decode20_resolves_base58_issuer() {
        // The probe does NOT hex-normalise the Issuer field, so the engine sees
        // a raw base58 r-address. decode20 must resolve it (else it silently
        // falls back to the minter).
        let got = crate::tx::offer::decode20("rNR6vtb85KWJyTs86mcHB2UqNVwgnaBGRF");
        assert!(got.is_some(), "base58 Issuer must decode, got None");
    }

    #[test]
    fn mint_with_issuer_field_credits_issuer_not_minter() {
        // Authorised-minter mint (fixtures 105803446 / 105762114): Account is the
        // minter, Issuer is the account on whose behalf the token is minted. The
        // NFTokenID must embed the ISSUER, and MintedNFTokens must bump on the
        // ISSUER — while the token still lands in the MINTER's pages.
        let minter = [0x11u8; 20];
        let issuer = crate::tx::offer::decode20("rNR6vtb85KWJyTs86mcHB2UqNVwgnaBGRF")
            .expect("issuer base58 must decode");
        let state = make_state(&[(minter, 1_000_000_000), (issuer, 1_000_000_000)]);
        let mut sb = Sandbox::new(&state);
        let mut tx = mint_tx(minter, 5);
        tx.fields["Issuer"] = serde_json::json!("rNR6vtb85KWJyTs86mcHB2UqNVwgnaBGRF");
        assert_eq!(
            NFTokenMintTransactor.do_apply(&tx, &mut sb),
            TxResult::Success
        );
        // MintedNFTokens lands on the ISSUER.
        let iacct: serde_json::Value =
            serde_json::from_slice(&sb.read(&keylet::account_root_key(&issuer)).unwrap()).unwrap();
        assert_eq!(iacct["MintedNFTokens"], 1, "issuer must be credited the mint");
        // The minter must NOT be credited a MintedNFTokens count.
        let macct: serde_json::Value =
            serde_json::from_slice(&sb.read(&keylet::account_root_key(&minter)).unwrap()).unwrap();
        assert!(
            macct.get("MintedNFTokens").is_none(),
            "minter must not be credited MintedNFTokens"
        );
        // The token lands in the MINTER's pages, issued-by the ISSUER.
        let toks = page_tokens(&sb, &minter);
        assert_eq!(toks.len(), 1, "token lives in the minter's page");
        assert_eq!(
            &toks[0][8..48],
            hex::encode_upper(issuer).as_str(),
            "NFTokenID issuer bytes must be the Issuer field, not the minter"
        );
    }

    #[test]
    fn mint_places_token_on_max_page() {
        let minter = [0x11u8; 20];
        let state = make_state(&[(minter, 1_000_000_000)]);
        let mut sb = Sandbox::new(&state);
        let tr = NFTokenMintTransactor;
        assert_eq!(tr.do_apply(&mint_tx(minter, 5), &mut sb), TxResult::Success);
        let toks = page_tokens(&sb, &minter);
        assert_eq!(toks.len(), 1);
        // Issuer bytes 4..24 of the id are the minter.
        assert_eq!(&toks[0][8..48], hex::encode_upper(minter).as_str());
        let acct: serde_json::Value =
            serde_json::from_slice(&sb.read(&keylet::account_root_key(&minter)).unwrap()).unwrap();
        assert_eq!(acct["MintedNFTokens"], 1);
        assert_eq!(acct["OwnerCount"], 1); // the new page
    }

    #[test]
    fn accept_sell_offer_moves_token_and_funds() {
        let seller = [0x21u8; 20];
        let buyer = [0x22u8; 20];
        let state = make_state(&[(seller, 1_000_000_000), (buyer, 1_000_000_000)]);
        let mut sb = Sandbox::new(&state);

        // Mint to the seller, then hand-build a sell offer SLE for 500 drops.
        NFTokenMintTransactor.do_apply(&mint_tx(seller, 1), &mut sb);
        let id_hex = page_tokens(&sb, &seller)[0].clone();
        let offer_key = keylet::nft_offer_key(&seller, 99);
        let offer = serde_json::json!({
            "LedgerEntryType": "NFTokenOffer",
            "Owner": hex::encode(seller),
            "NFTokenID": id_hex,
            "Amount": "500",
            "Flags": 1,
        });
        sb.write(offer_key, serde_json::to_vec(&offer).unwrap());

        let accept = TxFields {
            account: buyer,
            tx_type: "NFTokenAcceptOffer".into(),
            fee: 12,
            sequence: 7,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "NFTokenSellOffer": hex::encode_upper(offer_key.0),
            }),
            inner_batch: false,
        };
        assert_eq!(
            NFTokenAcceptOfferTransactor.do_apply(&accept, &mut sb),
            TxResult::Success
        );
        assert!(page_tokens(&sb, &seller).is_empty());
        assert_eq!(page_tokens(&sb, &buyer).len(), 1);
        assert!(sb.read(&offer_key).is_none());
        let sacct: serde_json::Value =
            serde_json::from_slice(&sb.read(&keylet::account_root_key(&seller)).unwrap()).unwrap();
        assert_eq!(sacct["Balance"], "1000000500");
    }

    /// A sell offer on a freshly minted token, hand-built with the given extra fields.
    fn sell_offer_on_new_token(sb: &mut Sandbox, seller: [u8; 20], seq: u32, extra: serde_json::Value) -> Hash256 {
        NFTokenMintTransactor.do_apply(&mint_tx(seller, seq), sb);
        let id_hex = page_tokens(sb, &seller).last().cloned().unwrap();
        let key = keylet::nft_offer_key(&seller, 90 + seq);
        let mut offer = serde_json::json!({
            "LedgerEntryType": "NFTokenOffer", "Owner": hex::encode(seller), "NFTokenID": id_hex,
            "Amount": "500", "Flags": 1,
        });
        for (k, v) in extra.as_object().unwrap() {
            offer[k] = v.clone();
        }
        sb.write(key, serde_json::to_vec(&offer).unwrap());
        key
    }

    fn accept_tx(account: [u8; 20], field: &str, key: &Hash256) -> TxFields {
        TxFields {
            account,
            tx_type: "NFTokenAcceptOffer".into(),
            fee: 12,
            sequence: 7,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({ field: hex::encode_upper(key.0) }),
            inner_batch: false,
        }
    }

    /// Finding 397 (mainnet #107190696 072B81D6348C): the Destination test comes before the funds test
    /// (NFTokenAcceptOffer.cpp:239-263) — an acceptor who is neither the Destination nor able to pay is
    /// tecNO_PERMISSION, not tecINSUFFICIENT_FUNDS.
    #[test]
    fn an_accept_by_a_non_destination_short_of_funds_is_no_permission() {
        let (seller, broke, dest) = ([0x31u8; 20], [0x32u8; 20], [0x33u8; 20]);
        let state = make_state(&[(seller, 1_000_000_000), (broke, 1_000_100), (dest, 1_000_000_000)]);
        let mut sb = Sandbox::new(&state);
        let key = sell_offer_on_new_token(&mut sb, seller, 1, serde_json::json!({"Destination": hex::encode(dest)}));
        let tx = accept_tx(broke, "NFTokenSellOffer", &key);
        assert_eq!(NFTokenAcceptOfferTransactor.preclaim(&tx, &sb), TxResult::NoPermission);
    }

    /// "An account can't accept an offer it placed" is tecCANT_ACCEPT_OWN_NFTOKEN_OFFER (:233-235); the direct
    /// path used to answer tecNO_PERMISSION first.
    #[test]
    fn accepting_your_own_sell_offer_is_cant_accept_own() {
        let seller = [0x34u8; 20];
        let state = make_state(&[(seller, 1_000_000_000)]);
        let mut sb = Sandbox::new(&state);
        let key = sell_offer_on_new_token(&mut sb, seller, 1, serde_json::json!({}));
        let tx = accept_tx(seller, "NFTokenSellOffer", &key);
        assert_eq!(NFTokenAcceptOfferTransactor.preclaim(&tx, &sb), TxResult::CantAcceptOwnNftOffer);
    }

    /// A sell offer named as the buy offer is tecNFTOKEN_OFFER_TYPE_MISMATCH (:171-172).
    #[test]
    fn a_sell_offer_named_as_the_buy_offer_is_an_offer_type_mismatch() {
        let (seller, other) = ([0x35u8; 20], [0x36u8; 20]);
        let state = make_state(&[(seller, 1_000_000_000), (other, 1_000_000_000)]);
        let mut sb = Sandbox::new(&state);
        let key = sell_offer_on_new_token(&mut sb, seller, 1, serde_json::json!({}));
        let tx = accept_tx(other, "NFTokenBuyOffer", &key);
        assert_eq!(NFTokenAcceptOfferTransactor.preclaim(&tx, &sb), TxResult::NftokenOfferTypeMismatch);
    }

    /// Preclaim's verdicts come before do_apply's expired-offer deletion: an expired offer accepted by someone
    /// other than its Destination is tecNO_PERMISSION, and the offer stays.
    #[test]
    fn an_expired_offer_accepted_by_a_non_destination_is_no_permission_and_stays() {
        let (seller, other, dest) = ([0x37u8; 20], [0x38u8; 20], [0x39u8; 20]);
        let state = make_state(&[(seller, 1_000_000_000), (other, 1_000_000_000), (dest, 1_000_000_000)]);
        let mut sb = Sandbox::new(&state);
        let key = sell_offer_on_new_token(
            &mut sb,
            seller,
            1,
            serde_json::json!({"Destination": hex::encode(dest), "Expiration": 5}),
        );
        let tx = accept_tx(other, "NFTokenSellOffer", &key);
        assert_eq!(NFTokenAcceptOfferTransactor.preclaim(&tx, &sb), TxResult::NoPermission);
        assert!(sb.read(&key).is_some(), "preclaim deletes nothing");
    }

    #[test]
    fn cancel_offer_by_index_refunds_owner_reserve() {
        let owner = [0x31u8; 20];
        let canceler = [0x32u8; 20];
        let state = make_state(&[(owner, 1_000_000_000), (canceler, 1_000_000_000)]);
        let mut sb = Sandbox::new(&state);
        let offer_key = keylet::nft_offer_key(&owner, 5);
        let offer = serde_json::json!({
            "LedgerEntryType": "NFTokenOffer",
            "Owner": hex::encode(owner),
            "NFTokenID": hex::encode_upper([0xABu8; 32]),
            "Amount": "1",
            "Flags": 1,
        });
        sb.write(offer_key, serde_json::to_vec(&offer).unwrap());
        increment_owner_count(&owner, &mut sb);

        let cancel = TxFields {
            account: canceler,
            tx_type: "NFTokenCancelOffer".into(),
            fee: 30,
            sequence: 7,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "NFTokenOffers": [hex::encode_upper(offer_key.0)],
            }),
            inner_batch: false,
        };
        assert_eq!(
            NFTokenCancelOfferTransactor.do_apply(&cancel, &mut sb),
            TxResult::Success
        );
        assert!(sb.read(&offer_key).is_none());
        let oacct: serde_json::Value =
            serde_json::from_slice(&sb.read(&keylet::account_root_key(&owner)).unwrap()).unwrap();
        assert_eq!(oacct["OwnerCount"], 0);
    }

    /// F1 class (NFTokenCancelOffer.cpp:53): preclaim reads each id through
    /// `keylet::child`, and ltCHILD admits every type but a DirectoryNode
    /// (Keylet.cpp:19-20) — a DirectoryNode id reads as absent, "consumed", and
    /// is skipped; doApply's typed `keylet::nftokenOffer` read skips it again.
    /// Devnet 653983 0C401DAA4542 (an owner directory alone: tesSUCCESS, fee
    /// only) and 653985 85676EA1F81E (owner directory + the submitter's own sell
    /// offer: tesSUCCESS, the offer deleted). We refused both: tecNO_PERMISSION.
    /// Any other non-offer type is still tecNO_PERMISSION.
    #[test]
    fn a_directory_node_among_nftoken_offers_reads_as_consumed() {
        let owner = [0x51u8; 20];
        let state = make_state(&[(owner, 1_000_000_000)]);
        let mut sb = Sandbox::new(&state);
        let offer_key = keylet::nft_offer_key(&owner, 5);
        let offer = serde_json::json!({
            "LedgerEntryType": "NFTokenOffer", "Owner": hex::encode(owner),
            "NFTokenID": hex::encode_upper([0xABu8; 32]), "Amount": "1", "Flags": 1,
        });
        sb.write(offer_key, serde_json::to_vec(&offer).unwrap());
        increment_owner_count(&owner, &mut sb);
        let dir_key = keylet::owner_dir_key(&owner);
        let dir = serde_json::json!({
            "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": hex::encode(owner),
            "RootIndex": hex::encode_upper(dir_key.0), "Indexes": [hex::encode_upper(offer_key.0)],
        });
        sb.write(dir_key, serde_json::to_vec(&dir).unwrap());
        let cancel = |ids: &[Hash256]| TxFields {
            account: owner, tx_type: "NFTokenCancelOffer".into(), fee: 12, sequence: 7, ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({ "NFTokenOffers": ids.iter().map(|k| hex::encode_upper(k.0)).collect::<Vec<_>>() }),
            inner_batch: false,
        };
        let not_an_offer = keylet::account_root_key(&owner);
        assert_eq!(NFTokenCancelOfferTransactor.preclaim(&cancel(&[not_an_offer]), &sb), TxResult::NoPermission);
        assert_eq!(NFTokenCancelOfferTransactor.preclaim(&cancel(&[dir_key]), &sb), TxResult::Success);
        let both = cancel(&[dir_key, offer_key]);
        assert_eq!(NFTokenCancelOfferTransactor.preclaim(&both, &sb), TxResult::Success);
        assert_eq!(NFTokenCancelOfferTransactor.do_apply(&both, &mut sb), TxResult::Success);
        assert!(sb.read(&offer_key).is_none(), "the real offer is cancelled");
    }

    #[test]
    fn modify_updates_uri_in_place() {
        let owner = [0x41u8; 20];
        let state = make_state(&[(owner, 1_000_000_000)]);
        let mut sb = Sandbox::new(&state);
        NFTokenMintTransactor.do_apply(&mint_tx(owner, 2), &mut sb);
        let id_hex = page_tokens(&sb, &owner)[0].clone();

        let modify = TxFields {
            account: owner,
            tx_type: "NFTokenModify".into(),
            fee: 15,
            sequence: 8,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({ "NFTokenID": id_hex, "URI": "697066733A2F2F78" }),
            inner_batch: false,
        };
        assert_eq!(
            NFTokenModifyTransactor.do_apply(&modify, &mut sb),
            TxResult::Success
        );
        let page: serde_json::Value =
            serde_json::from_slice(&sb.read(&nftpage::max_page_key(&owner)).unwrap()).unwrap();
        assert_eq!(page["NFTokens"][0]["NFToken"]["URI"], "697066733A2F2F78");
    }

    /// A mint carrying `Amount` mints the token AND rests a sell offer, via the
    /// same code NFTokenCreateOffer uses (NFTokenMint.cpp:312-330 —
    /// featureNFTokenMintOffer). The offer is ALWAYS a sell: rippled passes
    /// tfSellNFToken because "a Mint is only allowed to create a sell offer",
    /// so the transaction's own flags must not leak onto it.
    ///
    /// We minted but never created the offer, losing exactly three mutations —
    /// the NFTokenOffer, its sell-offer directory page, and the owner
    /// directory. 11 cases in the fresh batch, every one our_muts=5 vs
    /// net_muts=8 with nothing extra; #105815415 D44804DCF372 is the specimen,
    /// carrying Amount 0, a Destination and an Expiration.
    #[test]
    fn a_mint_carrying_an_amount_also_rests_a_sell_offer() {
        let minter = [0x01u8; 20];
        let dest = [0x03u8; 20];
        let mut state = make_state(&[(minter, 100_000_000), (dest, 100_000_000)]);
        let mut sb = Sandbox::new(&mut state);

        let mut tx = mint_tx(minter, 1);
        tx.fields["Amount"] = serde_json::json!("0");
        tx.fields["Destination"] = serde_json::json!(hex::encode(dest));
        tx.fields["Expiration"] = serde_json::json!(839_410_071u64);

        assert_eq!(NFTokenMintTransactor.do_apply(&tx, &mut sb), TxResult::Success);

        let offer_key = keylet::nft_offer_key(&minter, 7);
        let raw = sb.read(&offer_key).expect("the mint must rest an offer");
        let offer: serde_json::Value = serde_json::from_slice(&raw).unwrap();

        assert_eq!(offer["LedgerEntryType"], "NFTokenOffer");
        assert_eq!(offer["Owner"], hex::encode(minter));
        assert_eq!(offer["Amount"], "0");
        assert_eq!(offer["Destination"], hex::encode(dest));
        assert_eq!(offer["Expiration"], 839_410_071u64);
        assert_eq!(
            offer["Flags"], TF_SELL_NFTOKEN,
            "always a sell offer — the mint's own flags (here tfTransferable=8) must not leak",
        );

        // The token it names must be the one just minted, and the offer must be
        // threaded into the SELL directory for that token, not the buy side.
        let minted = page_tokens(&sb, &minter);
        assert_eq!(minted.len(), 1);
        assert_eq!(offer["NFTokenID"], minted[0]);
        let nft_id = hash256_from(&offer["NFTokenID"]).unwrap();
        assert!(
            sb.exists(&keylet::nft_sell_offers_key(&nft_id)),
            "sell-offer directory page is one of the three missing mutations",
        );
        assert!(!sb.exists(&keylet::nft_buy_offers_key(&nft_id)));
    }

    /// Finding 196 — the offer half of a mint expires like NFTokenCreateOffer's:
    /// `hasExpired(ctx.view, ctx.tx[~sfExpiration])` is the first test of the
    /// Amount block (NFTokenMint.cpp:201), parentCloseTime >= Expiration →
    /// tecEXPIRED. Port of rippled 3.3.0, no specimen yet.
    #[test]
    fn a_mint_whose_offer_has_already_expired_is_refused() {
        let minter = [0x01u8; 20];
        // make_state closes the parent at 10.
        let mut state = make_state(&[(minter, 100_000_000)]);
        let mut sb = Sandbox::new(&mut state);

        let mut tx = mint_tx(minter, 1);
        tx.fields["Amount"] = serde_json::json!("0");
        tx.fields["Expiration"] = serde_json::json!(10u64);
        assert_eq!(
            NFTokenMintTransactor.preclaim(&tx, &sb),
            TxResult::Expired,
            "an Expiration EQUAL to the parent close is already expired (>=)",
        );

        tx.fields["Expiration"] = serde_json::json!(11u64);
        assert_eq!(NFTokenMintTransactor.preclaim(&tx, &sb), TxResult::Success);
        assert_eq!(NFTokenMintTransactor.do_apply(&tx, &mut sb), TxResult::Success);
        let raw = sb.read(&keylet::nft_offer_key(&minter, 7)).expect("the mint rests its offer");
        let offer: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(offer["Expiration"], 11u64);
    }

    /// The control: a plain mint with no `Amount` rests nothing. Without this
    /// the test above would pass on an implementation that created an offer
    /// unconditionally, which would break every ordinary mint.
    #[test]
    fn a_mint_without_an_amount_rests_no_offer() {
        let minter = [0x01u8; 20];
        let mut state = make_state(&[(minter, 100_000_000)]);
        let mut sb = Sandbox::new(&mut state);

        assert_eq!(
            NFTokenMintTransactor.do_apply(&mint_tx(minter, 1), &mut sb),
            TxResult::Success,
        );
        assert!(!sb.exists(&keylet::nft_offer_key(&minter, 7)));
    }

    /// NFTokenHelpers.cpp:866: pre-amendment `isFrozen` applies the issuer's
    /// own lsfGlobalFreeze to an offer the issuer makes in its own IOU
    /// (tecFROZEN); fixCleanup3_4_0 exempts the issuer.
    #[test]
    fn an_issuer_offering_in_its_own_globally_frozen_iou_is_frozen_only_before_fixcleanup340() {
        let issuer = [0x01u8; 20];
        let state = make_state(&[(issuer, 500_000_000)]);
        let mut sb = Sandbox::new(&state);
        assert_eq!(NFTokenMintTransactor.do_apply(&mint_tx(issuer, 0), &mut sb), TxResult::Success);
        let id = page_tokens(&sb, &issuer).first().expect("token minted").clone();
        let tx = TxFields {
            account: issuer,
            tx_type: "NFTokenCreateOffer".into(),
            fee: 12,
            sequence: 8,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "NFTokenID": id,
                "Amount": {"currency": "USD", "issuer": hex::encode(issuer), "value": "5"},
                "Flags": 1,
            }),
            inner_batch: false,
        };
        assert_eq!(NFTokenCreateOfferTransactor.preclaim(&tx, &sb), TxResult::Success, "unfrozen issuer sells in its own IOU");
        let akey = keylet::account_root_key(&issuer);
        let mut acct: serde_json::Value = serde_json::from_slice(&sb.read(&akey).unwrap()).unwrap();
        acct["Flags"] = serde_json::json!(0x0040_0000u64);
        sb.write(akey, serde_json::to_vec(&acct).unwrap());
        assert_eq!(NFTokenCreateOfferTransactor.preclaim(&tx, &sb), TxResult::Frozen, "its own global freeze bites pre-amendment");
        let am = serde_json::json!({
            "LedgerEntryType": "Amendments", "Flags": 0,
            "Amendments": [crate::ledger::amendments::FIX_CLEANUP_3_4_0],
        });
        sb.write(keylet::amendments_key(), serde_json::to_vec(&am).unwrap());
        assert_eq!(NFTokenCreateOfferTransactor.preclaim(&tx, &sb), TxResult::Success, "fixCleanup3_4_0 exempts the issuer");
        // Finding 430: but not as the token's issuer who is to get the transfer fee.
        let mut mint = mint_tx(issuer, 0);
        mint.sequence = 9;
        mint.fields["TransferFee"] = serde_json::json!(500);
        let before = page_tokens(&sb, &issuer);
        assert_eq!(NFTokenMintTransactor.do_apply(&mint, &mut sb), TxResult::Success);
        let paid = page_tokens(&sb, &issuer).into_iter().find(|id| !before.contains(id)).expect("a second token");
        let mut tx = tx;
        tx.fields["NFTokenID"] = serde_json::json!(paid);
        assert_eq!(NFTokenCreateOfferTransactor.preclaim(&tx, &sb), TxResult::Frozen, "its fee is asked first");
    }

}
