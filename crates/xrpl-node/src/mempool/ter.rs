//! The xrpld result codes the mempool answers with, and how its three verdicts map to them.
//!
//! A reason the mempool gives in xrpld's terms starts with the code's token and xrpld's own words (`TER.cpp`), e.g.
//! `"telINSUF_FEE_P: Fee insufficient."`; the RPC `submit` answers with that code. The numbers are the same in rippled
//! 3.5.0, `xrplf/quantum` @683bd971f0 and `xrplf/alphanet-uov-falcon` @8b755aec22 for every code here (`TER.h`; only
//! `terNO_PQ_KEY` differs, −80 and −1, and is the profile's: [`crate::pq::Numbers::ter_no_pq_key`]).
//!
//! **The mapping** (xrpld's answer → the mempool's verdict):
//!
//! | xrpld | Mempool | Why |
//! |---|---|---|
//! | applied (`tes`, `tec`) or queued (`terQUEUED`): relayed | `Valid` | |
//! | `invalidTransaction` at ingress (`checkValidity`: a bad signature, local checks) | `Invalid` | final: xrpld caches it bad |
//! | `tem…` (preflight) | `Invalid` | final for these bytes under these rules (`temDISABLED` included: the mempool keeps no verdict, so the same blob is judged again once the amendment is on) |
//! | `tef…` | `Invalid` | final |
//! | `ter…` (`terNO_ACCOUNT`, `terNO_PQ_KEY`, `terINSUF_FEE_B`) | `Held` | not final: the account, key or funds may arrive |
//! | `tel…` (`telINSUF_FEE_P`, the `NetworkID` codes) | `Held` | local, not final: xrpld neither applies nor relays it, and caches nothing |
//!
//! Neither `Invalid` nor `Held` is added or relayed; they differ in what they say (final or not).

/// `(token, code, xrpld's message)` for each code the mempool names.
const CODES: &[(&str, i32, &str)] = &[
    ("telBAD_PUBLIC_KEY", -396, "Public key is not valid."),
    ("telINSUF_FEE_P", -394, "Fee insufficient."),
    ("telWRONG_NETWORK", -386, "Transaction specifies a Network ID that differs from that of the local node."),
    ("telREQUIRES_NETWORK_ID", -385, "Transactions submitted to this node/network must include a correct NetworkID field."),
    (
        "telNETWORK_ID_MAKES_TX_NON_CANONICAL",
        -384,
        "Transactions submitted to this node/network must NOT include a NetworkID field.",
    ),
    ("temMALFORMED", -299, "Malformed transaction."),
    ("temBAD_AMOUNT", -298, "Malformed: Bad amount."),
    // AlphaNet `c755b98`: the own rules of its types (`own_rules.rs`), with tefEXCEPTION below.
    ("temBAD_CURRENCY", -297, "Malformed: Bad currency."),
    ("temBAD_FEE", -295, "Invalid fee, negative or not XRP."),
    // AlphaNet `c755b98` (`TER.h`, `TER.cpp`): the Firewall's own types (feature `pq`'s rules), with the two below.
    ("temBAD_EXPIRATION", -296, "Malformed: Bad expiration."),
    ("temBAD_ISSUER", -294, "Malformed: Bad issuer."),
    ("temBAD_LIMIT", -293, "Limits must be non-negative."),
    ("temBAD_REGKEY", -289, "Malformed: Regular key cannot be same as master key."),
    ("temBAD_SIGNATURE", -282, "Malformed: Bad signature."),
    ("temBAD_SEQUENCE", -283, "Malformed: Sequence is not in the past."),
    ("temBAD_SRC_ACCOUNT", -281, "Malformed: Bad source account."),
    ("temDST_IS_SRC", -279, "Destination may not be source."),
    ("temINVALID", -277, "The transaction is ill-formed."),
    ("temINVALID_FLAG", -276, "The transaction has an invalid flag."),
    ("temREDUNDANT", -275, "The transaction is redundant."),
    ("temDISABLED", -273, "The transaction requires logic that is currently disabled."),
    ("temBAD_SIGNER", -272, "Malformed: No signer may duplicate account or other signers."),
    ("temINVALID_ACCOUNT_ID", -268, "Malformed: A field contains an invalid account ID."),
    ("temCANNOT_PREAUTH_SELF", -267, "Malformed: An account may not preauthorize itself."),
    // xrpld 5f17c29 (`TER.h:110`, `TER.cpp:235`): BallotCreate's OptionCount (feature `pq`'s rules).
    ("temINVALID_COUNT", -266, "Malformed: Count field outside valid range."),
    ("temUNKNOWN", -264, "The transaction requires logic that is not implemented yet."),
    ("temSEQ_AND_TICKET", -263, "Transaction contains a TicketSequence and a non-zero Sequence."),
    ("temARRAY_EMPTY", -253, "Malformed: Array is empty."),
    ("temARRAY_TOO_LARGE", -252, "Malformed: Array is too large."),
    ("temBAD_TRANSFER_FEE", -251, "Malformed: Transfer fee is outside valid range."),
    ("temINVALID_INNER_BATCH", -250, "Malformed: Invalid inner batch transaction."),
    // xrpld 5f17c29 (`TER.h:135`, `TER.cpp:248`): the confidential transactions' ciphertexts (feature `pq`'s rules).
    ("temBAD_CIPHERTEXT", -248, "Malformed: Invalid ciphertext."),
    ("tefBAD_AUTH", -196, "Transaction's public key is not authorized."),
    ("tefBAD_LEDGER", -195, "Ledger in unexpected state."),
    ("tefEXCEPTION", -193, "Unexpected program state."),
    ("tefINTERNAL", -192, "Internal error."),
    ("tefPAST_SEQ", -190, "This sequence number has already passed."),
    ("tefMASTER_DISABLED", -188, "Master key is disabled."),
    ("tefBAD_SIGNATURE", -186, "A signature is provided for a non-signer."),
    ("tefBAD_QUORUM", -185, "Signatures provided do not meet the quorum."),
    ("tefNOT_MULTI_SIGNING", -184, "Account has no appropriate list of multi-signers."),
    ("tefTEMP_DISABLED", -173, "The transaction requires logic that is currently temporarily disabled."),
    ("tefEXCEEDS_LIMIT", -172, "The transaction exceeds a limit set by fee voting."),
    // AlphaNet `c755b98` (`xrplf/quantum-sunset`, `TER.h`, `TER.cpp`): QuantumSunset (feature `pq`'s rules).
    ("tefKEY_RETIRED", -106, "A signing key is of a type that QuantumSunset retired."),
    ("tefFIREWALL_LIMIT", -102, "Transaction would exceed a spending limit of the account's firewall."),
    ("tefFIREWALL_BLOCK", -101, "Transaction was blocked by the account's firewall."),
    ("terINSUF_FEE_B", -97, "Account balance can't pay fee."),
    ("terNO_ACCOUNT", -96, "The source account does not exist."),
    ("terNO_RIPPLE", -90, "Path does not permit rippling."),
    ("terNO_AMM", -87, "AMM doesn't exist for the asset pair."),
    ("terNO_DELEGATE_PERMISSION", -85, "Delegated account lacks permission to perform this transaction."),
    ("terNO_PERMISSION", -83, "No permission to perform requested operation."),
    // What the main network's types answer first (`known_types.rs`).
    ("temBAD_PATH", -291, "Malformed: Bad path."),
    ("temBAD_SEND_XRP_LIMIT", -288, "Malformed: Limit quality is not allowed for XRP to XRP."),
    ("temBAD_SEND_XRP_MAX", -287, "Malformed: Send max is not allowed for XRP to XRP."),
    ("temBAD_SEND_XRP_NO_DIRECT", -286, "Malformed: No Ripple direct is not allowed for XRP to XRP."),
    ("temBAD_SEND_XRP_PARTIAL", -285, "Malformed: Partial payment is not allowed for XRP to XRP."),
    ("temBAD_SEND_XRP_PATHS", -284, "Malformed: Paths are not allowed for XRP to XRP."),
    ("temBAD_TRANSFER_RATE", -280, "Malformed: Transfer rate must be >= 1.0 and <= 2.0"),
    ("temDST_NEEDED", -278, "Destination not specified."),
    ("temRIPPLE_EMPTY", -274, "PathSet with no paths."),
    ("temBAD_QUORUM", -271, "Malformed: Quorum is unreachable."),
    ("telBAD_DOMAIN", -398, "Domain too long."),
    ("temBAD_OFFER", -292, "Malformed: Bad offer."),
    ("temBAD_WEIGHT", -270, "Malformed: Weight must be a positive value."),
    ("temBAD_TICK_SIZE", -269, "Malformed: Tick size out of range."),
    ("temBAD_NFTOKEN_TRANSFER_FEE", -262, "Malformed: The NFToken transfer fee must be between 1 and 5000, inclusive."),
    ("temBAD_AMM_TOKENS", -261, "Malformed: Invalid LPTokens."),
    ("temEMPTY_DID", -254, "Malformed: No DID data provided."),
    ("temBAD_MPT", -249, "Malformed: Bad MPT."),
    ("telBAD_PATH_COUNT", -397, "Malformed: Too many paths."),
    ("telNO_DST_PARTIAL", -393, "Partial payment to create account not allowed."),
    ("tefNO_AUTH_REQUIRED", -191, "Auth is not required."),
    ("tefINVALID_LEDGER_FIX_TYPE", -178, "The LedgerFixType field has an invalid value."),
    ("tefNO_BYTECODE", -175, "There is no WASM code to run, but a WASM-specific field was included."),
    ("tefBYTECODE_NOT_INCLUDED", -174, "WASM code requires a field that was not included."),
];

/// `"token: xrpld's message"`.
pub fn reason(token: &str) -> String {
    match CODES.iter().find(|(t, _, _)| *t == token) {
        Some((t, _, m)) => format!("{t}: {m}"),
        None => token.to_string(),
    }
}

/// `"token: detail"`, for a code whose cause the mempool can say more precisely than xrpld's generic message.
pub fn reason_with(token: &str, detail: &str) -> String {
    format!("{token}: {detail}")
}

/// The code a reason starts with, and its number: `("telINSUF_FEE_P", -394)` for `"telINSUF_FEE_P: …"`.
pub fn code_of(reason: &str) -> Option<(&'static str, i32)> {
    let token = reason.split(':').next()?;
    CODES.iter().find(|(t, _, _)| *t == token).map(|(t, c, _)| (*t, *c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_carry_the_code_and_xrplds_words() {
        assert_eq!(reason("telINSUF_FEE_P"), "telINSUF_FEE_P: Fee insufficient.");
        assert_eq!(code_of(&reason("terNO_ACCOUNT")), Some(("terNO_ACCOUNT", -96)));
        assert_eq!(code_of(&reason_with("temBAD_SIGNATURE", "the claim signature does not verify")), Some(("temBAD_SIGNATURE", -282)));
        assert_eq!(code_of("signature verification failed"), None);
        // Each class sits in its range (TER.h: tel -399.., tem -299.., tef -199.., ter -99..).
        for (t, c, _) in CODES {
            let range = match &t[..3] {
                "tel" => -399..=-300,
                "tem" => -299..=-200,
                "tef" => -199..=-100,
                "ter" => -99..=-1,
                other => panic!("{other}"),
            };
            assert!(range.contains(c), "{t} {c}");
        }
    }
}
