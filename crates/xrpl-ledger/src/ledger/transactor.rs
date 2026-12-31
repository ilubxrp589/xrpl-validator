//! Transactor — common transaction application pattern.
//!
//! Every transaction type implements the Transactor trait:
//! - `preflight`: format validation (no state access)
//! - `preclaim`: read-only state checks
//! - `do_apply`: modify state in sandbox
//!
//! Common logic (fee deduction, sequence increment) runs for ALL types.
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

use super::keylet;
use super::sandbox::Sandbox;

/// Transaction engine result codes matching rippled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxResult {
    // Success
    /// Transaction applied successfully.
    Success,

    // tec — claimed cost, no state change beyond fee
    /// tecINSUFF_FEE: in a closed ledger, the fee payer holds some XRP but less than the Fee
    /// (rippled `Transactor::checkFee`, [`check_fee`]). The claim takes what the payer holds
    /// (`Transactor::reset`, [`apply_common`]).
    InsufficientFee,
    /// Insufficient funds for the payment.
    UnfundedPayment,
    /// Destination account doesn't exist.
    NoDst,
    /// Destination needs more XRP to meet reserve.
    NoDstInsufXrp,
    /// Path payment found no liquidity.
    PathDry,
    /// Offer conditions can't be met.
    Unfunded,
    /// No permission for this operation.
    NoPermission,
    /// tecBAD_CREDENTIALS — a CredentialID that is missing, not the sender's, or not accepted (finding 286).
    BadCredentials,
    NoIssuer,
    /// Object not found.
    NoEntry,
    /// tecINCOMPLETE: more of a pool's lines than one transaction deletes; those it did delete stay deleted.
    Incomplete,
    /// tecNO_SUITABLE_NFTOKEN_PAGE: 32 tokens alike in their last 96 bits fill the only page that could take one more.
    NoSuitableNftPage,
    /// The named target object does not exist (PaymentChannelClaim's missing
    /// channel is tecNO_TARGET where PaymentChannelFund's is tecNO_ENTRY —
    /// rippled keeps the two codes distinct per transactor).
    NoTarget,
    /// IoC/FoK offer crossed nothing (or FoK not fully filled).
    Killed,
    /// tecINVARIANT_FAILED — an AMM offer whose pool product would fall (fixAMMOverflowOffer), or, with the
    /// invariants enforced, a transaction whose result failed a check and was reset to a fee claim
    /// (`ledger::post_apply`).
    InvariantFailed,
    /// tecOVERSIZE — the transaction wrote more than 5,200 ledger entries (`kOversizeMetaDataCap`), or (rippled
    /// 3.5.0) its metadata does not fit a transaction-tree entry: a fee claim (`ledger::post_apply`).
    Oversize,
    /// temBAD_PATH
    BadPath,
    /// terNO_RIPPLE
    NoRipple,
    /// Placement would exceed the owner reserve.
    InsufReserveOffer,
    /// Offer is unfunded at apply time.
    UnfundedOffer,
    /// The transaction carries an `Expiration` that the parent close time has
    /// already reached. rippled: `hasExpired(view, exp)` is
    /// `parentCloseTime() >= exp` (View.cpp:48-54).
    Expired,
    /// tecCRYPTOCONDITION_ERROR — an EscrowFinish whose fulfillment does not satisfy the
    /// condition, or whose Condition disagrees with the escrow's (finding 353).
    CryptoConditionError,
    /// tecFAILED_PROCESSING — LedgerStateFix found nothing to repair
    /// (LedgerStateFix.cpp doApply). Not the tel code below.
    TecFailedProcessing,
    /// tecPSEUDO_ACCOUNT — DelegateSet authorizing a pseudo-account.
    TecPseudoAccount,
    /// tecAMM_ACCOUNT — Clawback from an AMM account.
    TecAmmAccount,
    /// tecWRONG_ASSET — AMMCreate on an MPT whose issuer is a pseudo-account (a vault
    /// share), under SingleAssetVault (AMMCreate.cpp:194-211).
    WrongAsset,
    /// tecINTERNAL — a state rippled marks unreachable (the asset-check recursion past
    /// kMaxAssetCheckDepth). Older sites of this engine answer `Malformed` for it.
    TecInternal,
    /// terNO_DELEGATE_PERMISSION — a delegated transaction the Delegate
    /// object does not authorize (never filed; a refused Batch inner).
    NoDelegatePermission,
    /// AccountDelete: the account's Sequence is too recent —
    /// `sequence + 255 > view.seq()` (AccountDelete.cpp kSeqDelta).
    TooSoon,
    /// Path delivered something but less than required (no partial flag).
    PathPartial,
    /// Destination requires a DestinationTag and the tx has none.
    DstTagNeeded,
    /// Resulting array exceeds its ledger-object maximum (e.g. an oracle's
    /// merged PriceDataSeries over ten entries).
    ArrayTooLarge,
    /// The object this transaction would create already exists.
    Duplicate,
    /// A referenced object does not exist (NFT offers use this rather than
    /// the older tecNO_ENTRY).
    ObjectNotFound,
    /// NFTokenAcceptOffer: the two brokered offers belong to one account (a
    /// loop), or the acceptor placed the offer it is accepting
    /// (NFTokenAcceptOffer.cpp:105-108, :165-167, :224-226).
    CantAcceptOwnNftOffer,
    /// The account that must pay for an NFT offer cannot cover it.
    /// `NFTokenAcceptOffer::preclaim` compares `accountFunds(offer owner)`
    /// against the offer's own Amount.
    InsufficientFunds,
    /// Brokered NFT accept: the buy offer does not cover the sell offer's ask
    /// (or does not once the broker's fee is taken) — tecINSUFFICIENT_PAYMENT.
    InsufficientPayment,
    /// Brokered NFT accept: the two offers name different tokens or assets,
    /// or the broker fee is in another asset — tecNFTOKEN_BUY_SELL_MISMATCH.
    NftokenBuySellMismatch,
    /// tecNFTOKEN_OFFER_TYPE_MISMATCH — an NFTokenAcceptOffer names a buy offer as
    /// its sell offer or the reverse (NFTokenAcceptOffer.cpp:171, :230).
    NftokenOfferTypeMismatch,
    /// An AMM pool cannot cover the requested amount, or the account holds no
    /// LP tokens in it.
    AmmBalance,
    /// The account still owns something it cannot abandon, so it cannot be
    /// deleted. `AccountDelete::preclaim` walks the owner DIRECTORY and refuses
    /// on any entry whose type has no `nonObligationDeleter` — an Escrow, a
    /// PayChannel, a Check, a trust line, an NFT page. NOT an OwnerCount test:
    /// an escrow named to this account as DESTINATION sits in its directory
    /// while leaving OwnerCount at zero.
    HasObligations,
    /// The LP tokens offered exceed what the account actually holds.
    /// `AMMWithdraw::preclaim` splits this from `tecAMM_BALANCE`: holding NONE
    /// is a balance failure, holding SOME BUT TOO FEW is an invalid-tokens one.
    AmmInvalidTokens,
    /// The pool's LPTokenBalance is zero — an emptied AMM awaiting deletion
    /// refuses votes/deposits-without-tfTwoAssetIfEmpty with tecAMM_EMPTY.
    AmmEmpty,
    /// tecAMM_NOT_EMPTY — AMMDelete on a pool whose LPTokenBalance is not zero (finding 347).
    AmmNotEmpty,
    /// terNO_AMM — an AMM transaction naming a pool that does not exist (retry class, never in a ledger).
    NoAmm,
    /// OracleSet's LastUpdateTime is below the ripple epoch, outside the
    /// ±300s window around the last close, or not newer than the stored one.
    InvalidUpdateTime,
    /// The sender has no trust line at all for the IOU it is escrowing
    /// (escrowCreatePreclaimHelper<Issue>) — tecNO_LINE.
    NoLine,
    /// The issuer froze the sender's or destination's line (or everything) —
    /// tecFROZEN.
    Frozen,
    /// Directory is full (e.g. > 250 outstanding tickets).
    DirFull,
    /// Creating the owned object(s) would breach the account's owner reserve.
    InsufficientReserve,
    /// tecARRAY_EMPTY — OracleSet: the merged PriceDataSeries would be empty (finding 358).
    TecArrayEmpty,
    /// tecTOKEN_PAIR_NOT_FOUND — OracleSet: a pair sent without AssetPrice that the oracle does not hold (finding 358).
    TokenPairNotFound,
    /// Modifying a trust line into a reserved state, but the owner can't afford
    /// the incremental reserve.
    InsufReserveLine,
    /// Depositing into an AMM more than the depositor can actually fund.
    UnfundedAmm,
    /// An AMM operation whose amounts cannot satisfy the pool's constraints —
    /// notably a two-asset deposit where NEITHER side's proportional partner
    /// fits inside what the transaction offered.
    AmmFailed,
    /// An AMM withdrawal that would leave sqrt(pool1·pool2) below the LPToken
    /// balance beyond the invariant's tolerance — tecPRECISION_LOSS
    /// (fixCleanup3_3_0 with fixAMMv1_3, finding 259).
    PrecisionLoss,
    /// tecMAX_SEQUENCE_REACHED — a counter that numbers objects ran out: a LoanBroker's sfLoanSequence
    /// wrapping to zero (LoanSet.cpp:706-710).
    MaxSequenceReached,
    /// Creating a trust line, but the owner can't afford the incremental reserve.
    NoLineInsufReserve,
    /// The credit would push the receiver's trust line past its limit.
    LimitExceeded,
    /// Setting a non-existent trust line to defaults — nothing to do.
    NoLineRedundant,
    /// The party lacks authorization for the asset — an MPT holder without an
    /// MPToken (or unauthorized under lsfMPTRequireAuth), or a third-party
    /// transfer of an MPT without lsfMPTCanTransfer.
    NoAuth,
    /// The MPT is locked — globally (issuance lsfMPTLocked) or individually
    /// (either holder's MPToken lsfMPTLocked) — for a holder→holder payment.
    Locked,
    /// A DIDSet whose result would carry none of URI/DIDDocument/Data.
    EmptyDid,
    /// XChain: the tx account is the bridge door itself.
    XChainSelfCommit,
    /// XChain: the committed asset is not the bridge's chain-side issue.
    XChainBadTransferIssue,
    /// XChain: SignatureReward differs from the bridge's.
    XChainRewardMismatch,
    /// XChain: the referenced claim id does not exist.
    XChainNoClaimId,
    /// XChain: no submitted attestation is signed by a door signer.
    XChainProofUnknownKey,
    /// XChain: attestation's sending account differs from the claim's.
    XChainSendingAccountMismatch,
    /// XChain: attestation names the wrong destination chain.
    XChainWrongChain,
    /// XChain: an explicit claim without an attested quorum.
    XChainClaimNoQuorum,
    /// XChain: the door account has no signer list to attest against.
    XChainNoSignersList,
    /// Clearing the RegularKey with the master key disabled and no signer
    /// list to fall back on (tecNO_ALTERNATIVE_KEY, SetRegularKey.cpp:83).
    NoAlternativeKey,
    /// tecNEED_MASTER_KEY — asfDisableMaster / asfNoFreeze not signed with the master key.
    NeedMasterKey,
    /// Turning on RequireAuth while the account already owns objects
    /// (tecOWNERS, SetAccount.cpp preclaim: `!dirIsEmpty(ownerDir)`).
    Owners,

    // tem — malformed, not applied at all
    /// Transaction is malformed.
    Malformed,
    /// Invalid fee.
    BadFee,
    /// Invalid amount.
    BadAmount,
    /// Invalid sequence.
    BadSequence,
    /// temBAD_AMM_TOKENS: an amount of LPTokens that are not this pool's; seen in a Batch alone.
    BadAmmTokens,
    /// temINVALID_FLAG — Batch: not exactly one mode flag, or tfInnerBatchTxn on the outer.
    InvalidFlag,
    /// temREDUNDANT — Batch: duplicate inner, or duplicate (account, sequence) under AllOrNothing/UntilFailure;
    /// Payment: destination is the sender, same asset both ends, no Paths (Payment.cpp:171).
    Redundant,
    /// temBAD_SEND_XRP_MAX — XRP-to-XRP payment carrying SendMax (finding 299).
    BadSendXrpMax,
    /// temBAD_SEND_XRP_PATHS — XRP-to-XRP (or MPT) payment carrying Paths.
    BadSendXrpPaths,
    /// temBAD_SEND_XRP_PARTIAL — XRP-to-XRP payment with tfPartialPayment.
    BadSendXrpPartial,
    /// temBAD_SEND_XRP_LIMIT — XRP-to-XRP (or MPT) payment with tfLimitQuality.
    BadSendXrpLimit,
    /// temBAD_SEND_XRP_NO_DIRECT — XRP-to-XRP (or MPT) payment with tfNoRippleDirect.
    BadSendXrpNoDirect,
    /// temRIPPLE_EMPTY — tfNoRippleDirect with no Paths: no strand can exist (PaySteps.cpp:542, finding 300).
    RippleEmpty,
    /// temBAD_CURRENCY — the reserved "XRP" currency code on an IOU amount.
    BadCurrency,
    /// temDST_NEEDED — Payment without a Destination.
    DstNeeded,
    /// temBAD_SIGNER — Batch: BatchSigners not sorted/unique, missing or
    /// spurious signer, a signer that is the outer account; also an inner
    /// carrying a Signers field.
    BadSigner,
    /// temINVALID_INNER_BATCH — Batch: an inner of a disabled/pseudo type,
    /// or an inner that otherwise fails its own preflight (rippled's
    /// `xrpl::preflight(..., TapBatch, ...)` call on the inner).
    InvalidInnerBatch,
    /// temARRAY_EMPTY — Batch: RawTransactions absent or empty.
    ArrayEmpty,
    /// temARRAY_TOO_LARGE — Batch: more than 8 inners or signers (the tem code; `ArrayTooLarge` is the tec).
    TemArrayTooLarge,
    /// temSEQ_AND_TICKET — an inner with both or neither of Sequence / TicketSequence.
    SeqAndTicket,
    /// temBAD_SIGNATURE — an inner carrying TxnSignature.
    BadSignature,
    /// temBAD_REGKEY — an inner carrying a non-empty SigningPubKey.
    BadRegKey,
    /// temBAD_TRANSFER_RATE — AccountSet TransferRate outside [1e9, 2e9] (0 clears).
    BadTransferRate,
    /// temBAD_EXPIRATION — EscrowCreate without any timeout, or CancelAfter <= FinishAfter.
    BadExpiration,
    /// temBAD_QUORUM — SignerListSet quorum of zero or beyond the weights' sum.
    BadQuorum,
    /// temINVALID_COUNT — TicketCreate TicketCount outside 1..=250.
    InvalidCount,
    /// temINVALID —an inner of a disallowed type (Batch inside Batch, pseudo types).
    InvalidTx,
    /// temBAD_SRC_ACCOUNT — a pseudo-transaction whose Account is not the zero account (Change::preflight).
    BadSrcAccount,
    /// temDISABLED — a field or mode whose amendment is not enabled (`checkExtraFeatures`).
    Disabled,

    // tef — failed, not applied
    /// Sequence already past.
    PastSeq,
    /// LastLedgerSequence exceeded.
    MaxLedger,
    /// tefNO_TICKET — the TicketSequence names a ticket that was already used.
    NoTicket,
    /// tefWRONG_PRIOR — AccountTxnID does not match the account's.
    WrongPrior,
    /// tefNO_AUTH_REQUIRED — tfSetfAuth on an account without lsfRequireAuth.
    NoAuthRequired,
    /// tefNFTOKEN_IS_NOT_TRANSFERABLE — an NFT offer for a token without tfTransferable, by an account that is
    /// neither its issuer nor the issuer's NFTokenMinter (`nft::tokenOfferCreatePreclaim`).
    NftokenIsNotTransferable,
    /// tefALREADY — EnableAmendment: the amendment is already enabled, already has the majority it claims, or
    /// lacks the one it loses (Change::applyAmendment).
    Already,
    /// tefINTERNAL — a ledger object rippled expects is missing (a vault share's issuer
    /// root or its vault, MPTokenHelpers.cpp:420, :426).
    TefInternal,
    /// tefNO_DST_PARTIAL — a partial payment to an account that is not there, in a Batch (alone in a closed ledger it is judged further).
    TefNoDstPartial,
    /// tefBAD_PATH_COUNT — more than six paths, or one longer than eight, in a Batch.
    TefBadPathCount,
    /// tefBAD_LEDGER — the ledger is not in the state a transactor's own bookkeeping left it
    /// (VaultDelete.cpp:117, :155, :169, :203, :212).
    TefBadLedger,
    /// tefEXCEPTION — rippled's transactor threw (applySteps.cpp:485-488); nothing is applied.
    /// A VaultCreate / VaultSet AssetsMaximum beyond the asset's range throws in
    /// `associateAsset` before fixCleanup3_5_0.
    TefException,
    /// tefINVARIANT_FAILED — the fee claim a failed invariant check reset the transaction to failed a check
    /// too; nothing is applied (rippled `failInvariantCheck`, InvariantRunner.cpp).
    TefInvariantFailed,
    /// tefTOO_BIG — rippled 3.5.0: even the tecOVERSIZE fee claim's metadata does not fit a transaction-tree
    /// entry; nothing is applied (Transactor.cpp:1819-1825).
    TefTooBig,
    // ter — retry, not applied
    /// terADDRESS_COLLISION — none of a pseudo-account's 256 candidate addresses is free
    /// (AMMCreate.cpp:190-193 under SingleAssetVault).
    AddressCollision,
    /// terPRE_SEQ — a future Sequence.
    PreSeq,
    /// terPRE_TICKET — a TicketSequence not yet created.
    PreTicket,
    /// terINSUF_FEE_B: the fee payer holds no XRP at all (rippled `Transactor::checkFee`). Not
    /// claimed: the transaction retries, and is left out if it never can pay.
    InsufficientFeeBalance,
    /// terNO_ACCOUNT: the account, or the fee payer, does not exist (rippled `checkSeqProxy`,
    /// `checkFee`; TER.h:213).
    /// - Not claimed, and a retry rather than a failure: a transaction from an account a payment
    ///   creates later in the same ledger applies in a later pass.
    /// - It read "tefNO_ACCOUNT" until 2026-10-12. That isn't a rippled code, and the passes
    ///   dropped such a transaction as a failure.
    NoAccount,
    /// terNO_LINE — a payment-engine step's check (`DirectStepI::check`, `checkFreeze`, `checkNoRipple`): the
    /// flow answers it as tecPATH_DRY (Payment.cpp's `isTerRetry`). Kept apart from [`TxResult::NoLine`]
    /// (tecNO_LINE) because under fixCleanup3_5_0 a step also returns that tec, which the payment keeps
    /// (DirectStep.cpp:906-922).
    TerNoLine,
    /// terNO_AUTH — a payment-engine step's check, as [`TxResult::TerNoLine`]; tecNO_AUTH is [`TxResult::NoAuth`].
    TerNoAuth,
    /// Pseudo-transaction internal failure (tefFAILURE).
    Failure,

    // tel — local failure, never in a validated ledger
    /// The payment driver hit its safety bound of 1000 iterations
    /// (telFAILED_PROCESSING, StrandFlow.h:655).
    FailedProcessing,

    // Unsupported transaction type — deduct fee but skip apply
    Unsupported,
}

impl TxResult {
    /// Whether this result means the transaction was "claimed" (fee deducted).
    pub fn is_claimed(&self) -> bool {
        match self {
            TxResult::Success => true,
            // tec codes: fee is claimed
            TxResult::InsufficientFee
            | TxResult::UnfundedPayment
            | TxResult::NoDst
            | TxResult::NoDstInsufXrp
            | TxResult::PathDry
            | TxResult::Unfunded
            | TxResult::NoPermission
            | TxResult::BadCredentials
            | TxResult::NoIssuer
            | TxResult::NoEntry
            | TxResult::NoSuitableNftPage
            | TxResult::Incomplete
            | TxResult::NoTarget
            | TxResult::Killed
            | TxResult::InsufReserveOffer
            | TxResult::UnfundedOffer
            | TxResult::Expired
            | TxResult::CryptoConditionError
            | TxResult::TecFailedProcessing
            | TxResult::TecPseudoAccount
            | TxResult::TecAmmAccount
            | TxResult::WrongAsset
            | TxResult::TecInternal
            | TxResult::TooSoon
            | TxResult::PathPartial
            | TxResult::DstTagNeeded
            | TxResult::ArrayTooLarge
            | TxResult::TecArrayEmpty
            | TxResult::TokenPairNotFound
            | TxResult::Duplicate
            | TxResult::ObjectNotFound
            | TxResult::CantAcceptOwnNftOffer
            | TxResult::InsufficientFunds
            | TxResult::InsufficientPayment
            | TxResult::NftokenBuySellMismatch
            | TxResult::NftokenOfferTypeMismatch
            | TxResult::AmmBalance
            | TxResult::AmmInvalidTokens
            | TxResult::AmmEmpty
            | TxResult::AmmNotEmpty
            | TxResult::InvalidUpdateTime
            | TxResult::NoLine
            | TxResult::Frozen
            | TxResult::LimitExceeded
            | TxResult::HasObligations
            | TxResult::DirFull
            | TxResult::InsufficientReserve
            | TxResult::InsufReserveLine
            | TxResult::UnfundedAmm
            | TxResult::AmmFailed
                | TxResult::PrecisionLoss
            | TxResult::MaxSequenceReached
            | TxResult::NoLineInsufReserve
            | TxResult::NoLineRedundant
            | TxResult::NoAuth
            | TxResult::Locked
            | TxResult::EmptyDid
            | TxResult::XChainSelfCommit
            | TxResult::XChainBadTransferIssue
            | TxResult::XChainRewardMismatch
            | TxResult::XChainNoClaimId
            | TxResult::XChainProofUnknownKey
            | TxResult::XChainSendingAccountMismatch
            | TxResult::XChainWrongChain
            | TxResult::XChainClaimNoQuorum
            | TxResult::XChainNoSignersList
            | TxResult::NoAlternativeKey
            | TxResult::NeedMasterKey
            | TxResult::Owners
            // Set by an invariant checker (Transactor.cpp:1638-1645) or thrown
            // by the payment engine (BookStep.cpp:920): a tec like any other.
            | TxResult::InvariantFailed
            // The 5,200-entry cap (Transactor.cpp:1604-1605, 3.4.1), a fee claim in every pass.
            | TxResult::Oversize
            | TxResult::Unsupported => true,
            // tem/tef: not claimed
            _ => false,
        }
    }

    /// Whether this result is success.
    pub fn is_success(&self) -> bool {
        *self == TxResult::Success
    }

    /// rippled result code string.
    pub fn code_str(&self) -> &'static str {
        match self {
            TxResult::Success => "tesSUCCESS",
            TxResult::InsufficientFee => "tecINSUFF_FEE",
            TxResult::UnfundedPayment => "tecUNFUNDED_PAYMENT",
            TxResult::NoDst => "tecNO_DST",
            TxResult::NoDstInsufXrp => "tecNO_DST_INSUF_XRP",
            TxResult::PathDry => "tecPATH_DRY",
            TxResult::Unfunded => "tecUNFUNDED",
            TxResult::NoPermission => "tecNO_PERMISSION",
            TxResult::BadCredentials => "tecBAD_CREDENTIALS",
            TxResult::TooSoon => "tecTOO_SOON",
            TxResult::NoIssuer => "tecNO_ISSUER",
            TxResult::NoEntry => "tecNO_ENTRY",
            TxResult::NoTarget => "tecNO_TARGET",
            TxResult::Killed => "tecKILLED",
            TxResult::InvariantFailed => "tecINVARIANT_FAILED",
            TxResult::Oversize => "tecOVERSIZE",
            TxResult::BadPath => "temBAD_PATH",
            TxResult::NoRipple => "terNO_RIPPLE",
            TxResult::RippleEmpty => "temRIPPLE_EMPTY",
            TxResult::InsufReserveOffer => "tecINSUF_RESERVE_OFFER",
            TxResult::UnfundedOffer => "tecUNFUNDED_OFFER",
            TxResult::Expired => "tecEXPIRED",
            TxResult::CryptoConditionError => "tecCRYPTOCONDITION_ERROR",
            TxResult::TecFailedProcessing => "tecFAILED_PROCESSING",
            TxResult::NoSuitableNftPage => "tecNO_SUITABLE_NFTOKEN_PAGE",
            TxResult::Incomplete => "tecINCOMPLETE",
            TxResult::TecPseudoAccount => "tecPSEUDO_ACCOUNT",
            TxResult::TecAmmAccount => "tecAMM_ACCOUNT",
            TxResult::WrongAsset => "tecWRONG_ASSET",
            TxResult::TecInternal => "tecINTERNAL",
            TxResult::Disabled => "temDISABLED",
            TxResult::TefInternal => "tefINTERNAL",
            TxResult::TefBadLedger => "tefBAD_LEDGER",
            TxResult::TefNoDstPartial => "tefNO_DST_PARTIAL",
            TxResult::TefBadPathCount => "tefBAD_PATH_COUNT",
            TxResult::TefException => "tefEXCEPTION",
            TxResult::TefInvariantFailed => "tefINVARIANT_FAILED",
            TxResult::TefTooBig => "tefTOO_BIG",
            TxResult::AddressCollision => "terADDRESS_COLLISION",
            TxResult::PathPartial => "tecPATH_PARTIAL",
            TxResult::DstTagNeeded => "tecDST_TAG_NEEDED",
            TxResult::ArrayTooLarge => "tecARRAY_TOO_LARGE",
            TxResult::Duplicate => "tecDUPLICATE",
            TxResult::ObjectNotFound => "tecOBJECT_NOT_FOUND",
            TxResult::CantAcceptOwnNftOffer => "tecCANT_ACCEPT_OWN_NFTOKEN_OFFER",
            TxResult::InsufficientFunds => "tecINSUFFICIENT_FUNDS",
            TxResult::InsufficientPayment => "tecINSUFFICIENT_PAYMENT",
            TxResult::NftokenBuySellMismatch => "tecNFTOKEN_BUY_SELL_MISMATCH",
            TxResult::NftokenOfferTypeMismatch => "tecNFTOKEN_OFFER_TYPE_MISMATCH",
            TxResult::AmmBalance => "tecAMM_BALANCE",
            TxResult::AmmInvalidTokens => "tecAMM_INVALID_TOKENS",
            TxResult::AmmEmpty => "tecAMM_EMPTY",
            TxResult::AmmNotEmpty => "tecAMM_NOT_EMPTY",
            TxResult::NoAmm => "terNO_AMM",
            TxResult::InvalidUpdateTime => "tecINVALID_UPDATE_TIME",
            TxResult::NoLine => "tecNO_LINE",
            TxResult::Frozen => "tecFROZEN",
            TxResult::HasObligations => "tecHAS_OBLIGATIONS",
            TxResult::DirFull => "tecDIR_FULL",
            TxResult::InsufficientReserve => "tecINSUFFICIENT_RESERVE",
            TxResult::TecArrayEmpty => "tecARRAY_EMPTY",
            TxResult::TokenPairNotFound => "tecTOKEN_PAIR_NOT_FOUND",
            TxResult::InsufReserveLine => "tecINSUF_RESERVE_LINE",
            TxResult::UnfundedAmm => "tecUNFUNDED_AMM",
            TxResult::AmmFailed => "tecAMM_FAILED",
            TxResult::PrecisionLoss => "tecPRECISION_LOSS",
            TxResult::MaxSequenceReached => "tecMAX_SEQUENCE_REACHED",
            TxResult::NoLineInsufReserve => "tecNO_LINE_INSUF_RESERVE",
            TxResult::LimitExceeded => "tecLIMIT_EXCEEDED",
            TxResult::NoLineRedundant => "tecNO_LINE_REDUNDANT",
            TxResult::NoAuth => "tecNO_AUTH",
            TxResult::Locked => "tecLOCKED",
            TxResult::EmptyDid => "tecEMPTY_DID",
            TxResult::XChainSelfCommit => "tecXCHAIN_SELF_COMMIT",
            TxResult::XChainBadTransferIssue => "tecXCHAIN_BAD_TRANSFER_ISSUE",
            TxResult::XChainRewardMismatch => "tecXCHAIN_REWARD_MISMATCH",
            TxResult::XChainNoClaimId => "tecXCHAIN_NO_CLAIM_ID",
            TxResult::XChainProofUnknownKey => "tecXCHAIN_PROOF_UNKNOWN_KEY",
            TxResult::XChainSendingAccountMismatch => "tecXCHAIN_SENDING_ACCOUNT_MISMATCH",
            TxResult::XChainWrongChain => "tecXCHAIN_WRONG_CHAIN",
            TxResult::XChainClaimNoQuorum => "tecXCHAIN_CLAIM_NO_QUORUM",
            TxResult::XChainNoSignersList => "tecXCHAIN_NO_SIGNERS_LIST",
            TxResult::NoAlternativeKey => "tecNO_ALTERNATIVE_KEY",
            TxResult::NeedMasterKey => "tecNEED_MASTER_KEY",
            TxResult::Owners => "tecOWNERS",
            TxResult::Malformed => "temMALFORMED",
            TxResult::BadFee => "temBAD_FEE",
            TxResult::BadAmount => "temBAD_AMOUNT",
            TxResult::BadSequence => "temBAD_SEQUENCE",
            TxResult::BadAmmTokens => "temBAD_AMM_TOKENS",
            TxResult::BadTransferRate => "temBAD_TRANSFER_RATE",
            TxResult::BadExpiration => "temBAD_EXPIRATION",
            TxResult::BadQuorum => "temBAD_QUORUM",
            TxResult::InvalidCount => "temINVALID_COUNT",
            TxResult::InvalidFlag => "temINVALID_FLAG",
            TxResult::Redundant => "temREDUNDANT",
            TxResult::BadSendXrpMax => "temBAD_SEND_XRP_MAX",
            TxResult::BadSendXrpPaths => "temBAD_SEND_XRP_PATHS",
            TxResult::BadSendXrpPartial => "temBAD_SEND_XRP_PARTIAL",
            TxResult::BadSendXrpLimit => "temBAD_SEND_XRP_LIMIT",
            TxResult::BadSendXrpNoDirect => "temBAD_SEND_XRP_NO_DIRECT",
            TxResult::BadCurrency => "temBAD_CURRENCY",
            TxResult::DstNeeded => "temDST_NEEDED",
            TxResult::BadSigner => "temBAD_SIGNER",
            TxResult::InvalidInnerBatch => "temINVALID_INNER_BATCH",
            TxResult::ArrayEmpty => "temARRAY_EMPTY",
            TxResult::TemArrayTooLarge => "temARRAY_TOO_LARGE",
            TxResult::SeqAndTicket => "temSEQ_AND_TICKET",
            TxResult::BadSignature => "temBAD_SIGNATURE",
            TxResult::BadRegKey => "temBAD_REGKEY",
            TxResult::InvalidTx => "temINVALID",
            TxResult::BadSrcAccount => "temBAD_SRC_ACCOUNT",
            TxResult::PastSeq => "tefPAST_SEQ",
            TxResult::MaxLedger => "tefMAX_LEDGER",
            TxResult::NoTicket => "tefNO_TICKET",
            TxResult::WrongPrior => "tefWRONG_PRIOR",
            TxResult::NoDelegatePermission => "terNO_DELEGATE_PERMISSION",
            TxResult::NoAuthRequired => "tefNO_AUTH_REQUIRED",
            TxResult::NftokenIsNotTransferable => "tefNFTOKEN_IS_NOT_TRANSFERABLE",
            TxResult::Already => "tefALREADY",
            TxResult::PreSeq => "terPRE_SEQ",
            TxResult::PreTicket => "terPRE_TICKET",
            TxResult::InsufficientFeeBalance => "terINSUF_FEE_B",
            TxResult::NoAccount => "terNO_ACCOUNT",
            TxResult::TerNoLine => "terNO_LINE",
            TxResult::TerNoAuth => "terNO_AUTH",
            TxResult::Failure => "tefFAILURE",
            TxResult::FailedProcessing => "telFAILED_PROCESSING",
            TxResult::Unsupported => "tecUNSUPPORTED",
        }
    }
}

/// Decoded transaction fields needed for the transaction engine.
#[derive(Debug, Clone)]
pub struct TxFields {
    /// Sender's 20-byte account ID.
    pub account: [u8; 20],
    /// Transaction type string (e.g. "Payment", "OfferCreate").
    pub tx_type: String,
    /// Fee in drops.
    pub fee: u64,
    /// Sequence number (0 if using a Ticket).
    pub sequence: u32,
    /// TicketSequence (if using a ticket instead of sequence).
    pub ticket_seq: Option<u32>,
    /// LastLedgerSequence (optional).
    pub last_ledger_seq: Option<u32>,
    /// Raw JSON for type-specific fields.
    pub fields: serde_json::Value,
    /// Set by `BatchTransactor` for the inner transactions it applies
    /// (rippled's `tapBATCH`): the inner carries `Fee: "0"` by rule, so
    /// the fee-zero gate every transactor enforces is waived, and no
    /// signature is expected.
    pub inner_batch: bool,
}

impl TxFields {
    /// The account that signed on `account`'s behalf (`sfDelegate`,
    /// PermissionDelegationV1_1): the transaction's initiator, and so its
    /// FEE PAYER (`STTx::getInitiator`, `Transactor::getFeePayer`).
    pub fn delegate(&self) -> Option<[u8; 20]> {
        crate::tx::offer::decode20(self.fields.get("Delegate")?.as_str()?)
    }

    /// The part of the fee drawn from `account` itself: all of it, or none
    /// when a delegate pays. Finding 360: rippled's `preFeeBalance_` is the
    /// ACCOUNT's balance before the fee; every site that rebuilds it as
    /// "post-fee balance + fee" must add this, not `fee` — a delegated
    /// transaction leaves the account's balance untouched.
    pub fn account_fee(&self) -> u64 {
        if self.delegate().is_some() {
            0
        } else {
            self.fee
        }
    }

    /// Whether this transaction uses a Ticket instead of a regular Sequence.
    pub fn uses_ticket(&self) -> bool {
        self.sequence == 0 && self.ticket_seq.is_some()
    }

    /// The preflight fee gate: a standalone transaction with `Fee: "0"`
    /// is malformed (`temBAD_FEE`); a batch inner carries `Fee: "0"` by
    /// rule (rippled preflight1 under `tapBATCH`).
    pub fn fee_missing(&self) -> bool {
        // Finding 313 (fuzz fee:zero, 31 mutants on 107060755): rippled's
        // preflight1 rejects only a non-native or NEGATIVE fee (temBAD_FEE);
        // the fee LEVEL is judged in checkFee only while the ledger is open
        // (telINSUF_FEE_P), never for a closed-ledger application. `Fee: "0"`
        // applies — libxrpl returned tesSUCCESS where we said temBAD_FEE.
        let _ = self;
        false
    }

    /// The common-field reader that used to live in
    /// `xrpl_node::native_apply::build_txfields`. Accepts the engine's hex
    /// account dialect (via `tx::offer::decode20`, which tries hex first and
    /// falls back to base58) and the pseudo-transaction zero account.
    pub fn from_json(txjson: &serde_json::Value) -> Option<TxFields> {
        // Pseudo-transactions carry Account: "" and Fee: "0" — the zero account.
        let account = match txjson["Account"].as_str()? {
            "" => [0u8; 20],
            a => crate::tx::offer::decode20(a)?,
        };
        let tx_type = txjson["TransactionType"].as_str()?.to_string();
        let fee = txjson["Fee"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
        let sequence = txjson["Sequence"].as_u64().unwrap_or(0) as u32;
        let ticket_seq = txjson.get("TicketSequence").and_then(|v| v.as_u64()).map(|v| v as u32);
        let last_ledger_seq = txjson.get("LastLedgerSequence").and_then(|v| v.as_u64()).map(|v| v as u32);
        let mut fields = txjson.clone();
        for k in ACCOUNT_FIELDS {
            if let Some(a) = fields.get(*k).and_then(|v| v.as_str()) {
                if a.starts_with('r') {
                    if let Some(id) = crate::tx::offer::decode20(a) {
                        fields[*k] = serde_json::json!(hex::encode(id));
                    }
                }
            }
        }
        Some(TxFields {
            account,
            tx_type,
            fee,
            sequence,
            ticket_seq,
            last_ledger_seq,
            fields,
            inner_batch: false,
        })
    }
}

/// Account-bearing fields (other than `Account` itself) that get rewritten
/// from base58 to hex by `TxFields::from_json` — mirrors
/// `differential_probe`'s list of the same name, which hex-normalises a
/// fixture's transaction JSON before the engine ever sees it.
const ACCOUNT_FIELDS: &[&str] = &["Destination", "Owner", "Authorize", "Unauthorize", "RegularKey"];

/// Trait that every transaction type implements.
pub trait Transactor {
    /// Format validation — no state access.
    fn preflight(&self, tx: &TxFields) -> TxResult;

    /// `preflight` under the rules of the ledger being built (rippled's
    /// `PreflightContext::rules`). The engine reads amendment state from the
    /// ledger itself (`amendments::enabled`), so the rules arrive as a view
    /// of it; a preflight reads nothing else there. Every apply pipeline
    /// calls this one. The default ignores the rules; a transactor whose
    /// format checks an amendment gates overrides it (Batch: fixBatchV1_2).
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        let _ = rules;
        self.preflight(tx)
    }

    /// Read-only state validation.
    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult;

    /// Apply state modifications to the sandbox.
    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult;

    /// What the transaction comes to when its `do_apply` throws (`flow::exception::throw`, outside a flow): nothing of it stands
    /// (applySteps.cpp, `doApply`'s catch). A transactor of rippled's that catches for itself says so here.
    fn thrown_as(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let _ = (tx, sandbox);
        TxResult::TefException
    }

    /// `do_apply` as every apply pipeline runs it: with what it throws (finding 482).
    fn run(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let (result, thrown) = crate::flow::exception::catching(|| self.do_apply(tx, sandbox));
        if thrown.is_some() { self.thrown_as(tx, sandbox) } else { result }
    }
}

/// Deduct fee from sender and increment sequence.
/// This runs for EVERY successfully-claimed transaction.
/// Transactor.cpp:660 — an account carrying sfAccountTxnID (armed via
/// asfAccountTxnID) gets it rewritten to the CURRENT tx's hash — but the
/// stamp sits in `apply()` and a tec result ROLLS THE VIEW BACK to fee +
/// sequence only, discarding it. Call this from the SUCCESS arm only.
/// #106455052 BFF40FB0 (full-ledger replay): rapido's two #52 payments are
/// tecPATH_PARTIAL / tecPATH_DRY, and mainnet's final AccountTxnID is
/// still #51's C428A7A6 while PreviousTxnID threads to the tec fee write.
/// (#106455036 E7C799A8 calibrated the success side: the second payment of
/// the ledger leaves ITS hash.)
///
/// `armed_before` is the field's presence BEFORE do_apply ran
/// (`account_txn_id_armed`, read where the pipeline takes its post-common
/// snapshot). rippled's stamp sits in `Transactor::apply` ahead of doApply
/// (Transactor.cpp:906, `if (sle->isFieldPresent(sfAccountTxnID))`), so the
/// AccountSet that ARMS the field — doApply's `makeFieldPresent`, the zero
/// hash (AccountSet.cpp:380-383) — is never itself recorded; the next tx is.
/// Finding 253, #106906126 85C26301282E: rKRQCkc9's SetFlag 5 lands a root
/// with AccountTxnID 0000…0000 on mainnet; stamping after do_apply saw the
/// freshly created field and wrote the arming tx's own hash.
pub fn stamp_account_txn_id(tx: &TxFields, sandbox: &mut Sandbox, armed_before: bool) {
    if !armed_before {
        return;
    }
    let key = keylet::account_root_key(&tx.account);
    let Some(data) = sandbox.read(&key) else { return };
    let Ok(mut acct) = serde_json::from_slice::<serde_json::Value>(&data) else { return };
    // Still present: a ClearFlag 5 in the same tx removed it (AccountSet.cpp:386).
    if acct.get("AccountTxnID").is_none() {
        return;
    }
    let Some(h) = tx.fields.get("hash").and_then(|v| v.as_str()) else { return };
    acct["AccountTxnID"] = serde_json::Value::String(h.to_uppercase());
    if let Ok(bytes) = serde_json::to_vec(&acct) {
        sandbox.write(key, bytes);
    }
}

/// Finding 390: rippled stamps sfAccountTxnID in `Transactor::apply`, AHEAD of
/// doApply (Transactor.cpp:906-909). For most transactions the position is
/// invisible — doApply never reads the field and a tec discards the stamp with
/// the rest — so the pipelines stamp after a successful do_apply. Two are not:
/// - a Batch outer's doApply runs its inners, each of which stamps its OWN id;
///   the outer's stamp must land first or it overwrites them.
/// - an AccountDelete's doApply erases the sender's root, so a stamp after it
///   finds no root and is lost. rippled's erase carries the stamped root, and
///   the DeletedNode's FinalFields show the deleting tx's own id (mainnet
///   #108199014 D4EB8BCF3A07: ours kept the prior 4D1DEBA0…, the tx tree
///   differed, the ledger went unsigned). A tec still restores the
///   post-common snapshot, which drops the stamp as rippled's reset does.
pub fn stamps_before_apply(tx: &TxFields) -> bool {
    matches!(tx.tx_type.as_str(), "Batch" | "AccountDelete")
}

/// Whether the sender's root carries AccountTxnID right now — read before
/// do_apply, it is what rippled's pre-doApply stamp would have seen (finding
/// 253).
pub fn account_txn_id_armed(tx: &TxFields, sandbox: &Sandbox) -> bool {
    let key = keylet::account_root_key(&tx.account);
    sandbox
        .read(&key)
        .and_then(|data| serde_json::from_slice::<serde_json::Value>(&data).ok())
        .is_some_and(|acct| acct.get("AccountTxnID").is_some())
}

/// The checks every transaction passes between preflight and its own
/// preclaim (rippled Transactor::preclaim → checkSeqProxy,
/// checkPriorTxAndLastLedger), for the ledger `ledger_seq` being built.
/// Finding 312 (fuzz seq:±1 / lls:past, 81 mutants on 107060755): we
/// incremented the account's Sequence without ever comparing it — a future
/// sequence applied (or, in the Payment path, read temBAD_SEQUENCE), a past
/// one applied, a LastLedgerSequence behind the ledger applied.
pub fn preclaim_common(tx: &TxFields, sandbox: &Sandbox, ledger_seq: u32) -> TxResult {
    let acct_key = keylet::account_root_key(&tx.account);
    let Some(data) = sandbox.read(&acct_key) else {
        return TxResult::NoAccount;
    };
    let Ok(acct) = serde_json::from_slice::<serde_json::Value>(&data) else {
        return TxResult::Malformed;
    };
    let acct_seq = acct["Sequence"].as_u64().unwrap_or(0) as u32;
    if !tx.uses_ticket() {
        if tx.sequence != acct_seq {
            return if acct_seq < tx.sequence { TxResult::PreSeq } else { TxResult::PastSeq };
        }
    } else {
        let tseq = tx.ticket_seq.unwrap_or(0);
        if !sandbox.exists(&keylet::ticket_key(&tx.account, tseq)) {
            return if tseq >= acct_seq { TxResult::PreTicket } else { TxResult::NoTicket };
        }
    }
    if let Some(want) = tx.fields.get("AccountTxnID").and_then(|v| v.as_str()) {
        // Finding 362 (campaign 15 A-36, testnet 17BD6EF1A614): rippled reads
        // `sle->getFieldH256(sfAccountTxnID)`, and an absent optional field
        // reads as ZERO (STObject.h:1184) — a tx naming the zero hash as its
        // prior matches an account that never armed the field.
        const ZERO: &str = "0000000000000000000000000000000000000000000000000000000000000000";
        let have = acct.get("AccountTxnID").and_then(|v| v.as_str()).unwrap_or(ZERO);
        if !have.eq_ignore_ascii_case(want) {
            return TxResult::WrongPrior;
        }
    }
    if let Some(lls) = tx.last_ledger_seq {
        if ledger_seq > lls {
            return TxResult::MaxLedger;
        }
    }
    TxResult::Success
}

/// The fee payer's XRP balance: the Delegate's when the transaction names one, the account's
/// otherwise (rippled `getFeePayer` → `getInitiator`, Transactor.cpp:1413). `None` when the payer
/// has no AccountRoot.
fn fee_payer_balance(tx: &TxFields, sandbox: &Sandbox) -> Option<u64> {
    let payer = tx.delegate().unwrap_or(tx.account);
    let root = sandbox.read(&keylet::account_root_key(&payer))?;
    let root: serde_json::Value = serde_json::from_slice(&root).ok()?;
    Some(root["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0))
}

/// rippled `Transactor::checkFee` for a closed ledger (Transactor.cpp:549-619 in 3.4.1).
/// `invokePreclaim` runs it after the sequence, prior-transaction and permission checks and
/// before the transactor's own preclaim (applySteps.cpp:179-208).
/// - A zero Fee passes.
/// - A payer without an AccountRoot is [`TxResult::NoAccount`].
/// - A payer holding less than the Fee is [`TxResult::InsufficientFee`] (tecINSUFF_FEE, claimed)
///   when it holds some XRP, and [`TxResult::InsufficientFeeBalance`] (terINSUF_FEE_B, not
///   claimed) when it holds none.
pub fn check_fee(tx: &TxFields, sandbox: &Sandbox) -> TxResult {
    if tx.fee == 0 {
        return TxResult::Success;
    }
    match fee_payer_balance(tx, sandbox) {
        None => TxResult::NoAccount,
        Some(balance) if balance >= tx.fee => TxResult::Success,
        Some(0) => TxResult::InsufficientFeeBalance,
        Some(_) => TxResult::InsufficientFee,
    }
}

/// What claiming `tx`'s fee takes from its payer now: the Fee, capped at what the payer holds,
/// as `Transactor::reset` caps it (Transactor.cpp:1347). The ledger's total XRP falls by this.
pub fn fee_charged(tx: &TxFields, sandbox: &Sandbox) -> u64 {
    fee_payer_balance(tx, sandbox).map_or(0, |balance| balance.min(tx.fee))
}

/// What `Transactor::reset` leaves of a transaction that only claims its fee (Transactor.cpp:1295-1410): the
/// fee and the sequence or ticket again, as [`apply_common`], and one write more. `reset` has no early return
/// for a fee of zero: it ends with `view().update(txnAcct)` and, when another account pays,
/// `view().update(payerSle)` (:1405-1407), where `payFee` only peeks a payer that pays nothing (:635). So the
/// delegate of a Fee-0 claim (a Batch inner that ends in a tec) is in the table as modified, unchanged: the
/// record names it with FinalFields when something threads it, and leaves it out otherwise
/// (ApplyStateTable.cpp:152).
pub fn claim_common(tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
    let r = apply_common(tx, sandbox);
    if r.is_success() {
        reset_updates_payer(tx, sandbox);
    }
    r
}

/// `reset`'s `view().update(payerSle)` for a payer that paid nothing (see [`claim_common`]): the delegate's root
/// is written back as it stands. With a fee [`apply_common`] has written it already.
pub fn reset_updates_payer(tx: &TxFields, sandbox: &mut Sandbox) {
    if tx.fee != 0 {
        return;
    }
    if let Some(d) = tx.delegate() {
        let dk = keylet::account_root_key(&d);
        if let Some(root) = sandbox.read(&dk) {
            sandbox.write(dk, root);
        }
    }
}

/// Charges the fee and consumes the sequence or ticket: rippled's `Transactor::apply` ahead of `doApply`
/// (`payFee`). A transaction that only claims its fee goes through `reset` instead: [`claim_common`].
/// - The charge is the Fee, capped at what the payer holds ([`fee_charged`]).
/// - The cap only bites on a tecINSUFF_FEE claim: the pipelines run [`check_fee`] first, which
///   stops every other payer short of the Fee.
/// - A payer that pays nothing (the delegate of a Fee-0 Batch inner) is read, not written (Transactor.cpp:635).
pub fn apply_common(tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
    let acct_key = keylet::account_root_key(&tx.account);

    // Read sender's AccountRoot
    let acct_data = match sandbox.read(&acct_key) {
        Some(data) => data,
        None => return TxResult::NoAccount,
    };

    // Decode the AccountRoot JSON
    let mut acct: serde_json::Value = match serde_json::from_slice(&acct_data) {
        Ok(v) => v,
        Err(_) => return TxResult::Malformed,
    };

    // Finding 360 (PermissionDelegationV1_1, majority on mainnet 2026-09-21):
    // `Transactor::apply` consumes the ACCOUNT's sequence or ticket, but
    // `payFee` charges the fee payer — the delegate when `sfDelegate` is
    // present (`getFeePayer` → `getInitiator`, Transactor.cpp:1414).
    let fee_bal = |v: &serde_json::Value| v["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    if let Some(d) = tx.delegate() {
        let dk = keylet::account_root_key(&d);
        let Some(mut payer) = sandbox.read(&dk).and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        else {
            return TxResult::NoAccount;
        };
        // A payer that pays nothing is only peeked: `payFee` returns before `view().update(sle)` when the fee is
        // zero (Transactor.cpp:635), so the delegate's root is not in the transaction's table. Only a Batch
        // inner reaches this (Fee 0). Writing the root back as found gave it FinalFields in the inner's record:
        // Step 2 receipt #109364826 4B729435C2DF.
        if tx.fee != 0 {
            // Capped at the balance: Transactor::reset (Transactor.cpp:1347).
            let balance = fee_bal(&payer);
            payer["Balance"] = serde_json::Value::String(balance.saturating_sub(tx.fee).to_string());
            sandbox.write(dk, serde_json::to_vec(&payer).unwrap_or_default());
        }
    } else {
        let balance = fee_bal(&acct);
        acct["Balance"] = serde_json::Value::String(balance.saturating_sub(tx.fee).to_string());
    }


    // Increment sequence only for non-ticket transactions.
    // Ticket-based txs (Sequence=0, TicketSequence present) don't touch the account sequence.
    if !tx.uses_ticket() {
        let seq = acct["Sequence"].as_u64().unwrap_or(0) as u32;
        let next_seq = match seq.checked_add(1) {
            Some(n) => n,
            None => return TxResult::Malformed,
        };
        acct["Sequence"] = serde_json::Value::Number(next_seq.into());
    } else {
        // Consuming a Ticket (rippled SeqProxy consumption): delete the Ticket
        // object, unlink it from the owner directory via its OwnerNode hint,
        // and decrement OwnerCount + TicketCount. Mainnet-verified shape
        // (#105663160 ticketed cancels): Ticket Deleted + its dir page
        // Modified + AccountRoot {Balance, OwnerCount, TicketCount}.
        let tk = keylet::ticket_key(&tx.account, tx.ticket_seq.unwrap_or(0));
        if let Some(td) = sandbox.read(&tk) {
            let hint = serde_json::from_slice::<serde_json::Value>(&td)
                .ok()
                .and_then(|t| {
                    t.get("OwnerNode").and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
                    })
                });
            sandbox.delete(tk);
            crate::ledger::directory::owner_dir_remove(sandbox, &tx.account, &tk, hint, true);
            let oc = acct["OwnerCount"].as_u64().unwrap_or(0);
            acct["OwnerCount"] = serde_json::Value::Number(oc.saturating_sub(1).into());
            // sfTicketCount is soeOPTIONAL: at zero the field is REMOVED,
            // not stored as 0 (byte census: net omits, we kept 2028 00000000).
            let tc = acct["TicketCount"].as_u64().unwrap_or(0).saturating_sub(1);
            if tc == 0 {
                if let Some(o) = acct.as_object_mut() {
                    o.remove("TicketCount");
                }
            } else {
                acct["TicketCount"] = serde_json::Value::Number(tc.into());
            }
        }
    }

    // Write back
    let serialized = serde_json::to_vec(&acct).unwrap_or_default();
    sandbox.write(acct_key, serialized);

    TxResult::Success
}

#[cfg(test)]
mod vault_port_code_tests {
    use super::*;

    /// The result codes the vault port's gates on existing transactions
    /// return (TER.h), each in its class: only a tec claims the fee.
    #[test]
    fn the_gate_result_codes_are_spelled_and_classed_as_rippled_has_them() {
        for (r, code, claimed) in [
            (TxResult::WrongAsset, "tecWRONG_ASSET", true),
            (TxResult::TecInternal, "tecINTERNAL", true),
            (TxResult::Disabled, "temDISABLED", false),
            (TxResult::TefInternal, "tefINTERNAL", false),
            (TxResult::TefBadLedger, "tefBAD_LEDGER", false),
            (TxResult::TefException, "tefEXCEPTION", false),
            (TxResult::AddressCollision, "terADDRESS_COLLISION", false),
        ] {
            assert_eq!(r.code_str(), code);
            assert_eq!(r.is_claimed(), claimed, "{code}");
        }
    }
}

#[cfg(test)]
mod claim_tests {
    use super::*;

    /// Finding 343 (#107103593 350D8E96B831, a ticketed EscrowFinish into a
    /// line at its limit): every tec claims the fee and consumes the
    /// sequence or ticket; tecLIMIT_EXCEEDED was the one code missing from
    /// the list, so the transaction wrote nothing — no fee, ticket left.
    #[test]
    fn every_tec_code_is_claimed() {
        let all = [
            TxResult::LimitExceeded, TxResult::NoLine, TxResult::Frozen, TxResult::NoPermission,
            TxResult::PathDry, TxResult::PathPartial, TxResult::Killed, TxResult::Expired,
            TxResult::AmmNotEmpty, TxResult::CryptoConditionError, TxResult::TecArrayEmpty, TxResult::TokenPairNotFound,
            TxResult::TecFailedProcessing, TxResult::TecPseudoAccount, TxResult::TecAmmAccount,
        ];
        for r in all {
            assert!(r.code_str().starts_with("tec"), "{:?}", r);
            assert!(r.is_claimed(), "{:?} must claim", r);
        }
    }

    /// Campaign 28: tecINVARIANT_FAILED was the one tec code still missing
    /// from the list (every `=> "tec…"` arm of `code_str` was checked against
    /// it). rippled claims the fee and consumes the sequence for it like for
    /// any tec — `isTecClaim` (TER.h:683) is a range test — whether an
    /// invariant checker set it (Transactor.cpp:1638-1645) or the payment
    /// engine threw it (BookStep.cpp:920, fixAMMOverflowOffer: "AMM pool
    /// product invariant failed"). Unclaimed, the transaction wrote nothing:
    /// no fee, the sequence left in place.
    #[test]
    fn tec_invariant_failed_is_claimed() {
        assert_eq!(TxResult::InvariantFailed.code_str(), "tecINVARIANT_FAILED");
        assert!(TxResult::InvariantFailed.is_claimed(), "a tec claims the fee and consumes the sequence");
        assert!(!TxResult::InvariantFailed.is_success());
    }

    /// The codes `ledger::post_apply` sets: tecOVERSIZE claims (TER.h:314, 145); the two tef never apply.
    #[test]
    fn the_post_apply_codes_are_spelled_and_classed_as_rippled_has_them() {
        assert_eq!(TxResult::Oversize.code_str(), "tecOVERSIZE");
        assert!(TxResult::Oversize.is_claimed());
        assert_eq!(TxResult::TefInvariantFailed.code_str(), "tefINVARIANT_FAILED");
        assert!(!TxResult::TefInvariantFailed.is_claimed());
        assert_eq!(TxResult::TefTooBig.code_str(), "tefTOO_BIG");
        assert!(!TxResult::TefTooBig.is_claimed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::state::LedgerState;
    use xrpl_core::types::Hash256;

    fn test_state_with_account(account_id: &[u8; 20], balance: u64, seq: u32) -> LedgerState {
        let header = LedgerHeader {
            sequence: 1,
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

        // Insert account as JSON
        let acct_json = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(account_id),
            "Balance": balance.to_string(),
            "Sequence": seq,
            "OwnerCount": 0,
        });
        let key = keylet::account_root_key(account_id);
        state
            .state_map
            .insert(key, serde_json::to_vec(&acct_json).unwrap())
            .unwrap();

        state
    }

    fn test_tx(account: [u8; 20], fee: u64, sequence: u32) -> TxFields {
        TxFields {
            account,
            tx_type: "Payment".to_string(),
            fee,
            sequence,
            last_ledger_seq: None,
            ticket_seq: None,
            fields: serde_json::Value::Null,
            inner_batch: false,
        }
    }

    #[test]
    fn apply_common_deducts_fee() {
        let acct = [0x01u8; 20];
        let state = test_state_with_account(&acct, 1_000_000, 1);

        let mut sandbox = Sandbox::new(&state);
        let tx = test_tx(acct, 12, 1);
        let result = apply_common(&tx, &mut sandbox);
        assert_eq!(result, TxResult::Success);

        // Read back and verify
        let key = keylet::account_root_key(&acct);
        let data = sandbox.read(&key).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["Balance"].as_str().unwrap(), "999988"); // 1_000_000 - 12
        assert_eq!(v["Sequence"].as_u64().unwrap(), 2);
    }

    /// rippled `Transactor::reset` (Transactor.cpp:1347-1365): a claim takes what the payer holds
    /// when that's less than the Fee, and still consumes the sequence. The pipelines only get here
    /// short of the Fee on a tecINSUFF_FEE claim, after `check_fee`. (This test used to expect
    /// InsufficientFee and no change, which is not what rippled does.)
    #[test]
    fn apply_common_caps_the_fee_at_what_the_payer_holds() {
        let acct = [0x02u8; 20];
        let state = test_state_with_account(&acct, 5, 1); // only 5 drops

        let mut sandbox = Sandbox::new(&state);
        let tx = test_tx(acct, 12, 1); // fee=12 > balance=5
        assert_eq!(fee_charged(&tx, &sandbox), 5);
        assert_eq!(apply_common(&tx, &mut sandbox), TxResult::Success);
        let data = sandbox.read(&keylet::account_root_key(&acct)).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["Balance"], "0");
        assert_eq!(v["Sequence"], 2);
    }

    /// rippled `Transactor::checkFee` in a closed ledger (Transactor.cpp:549-619).
    #[test]
    fn check_fee_follows_rippled_in_a_closed_ledger() {
        let acct = [0x04u8; 20];
        let check = |balance: u64, fee: u64| {
            let state = test_state_with_account(&acct, balance, 1);
            check_fee(&test_tx(acct, fee, 1), &Sandbox::new(&state))
        };
        assert_eq!(check(12, 12), TxResult::Success, "exactly the fee");
        assert_eq!(check(11, 12), TxResult::InsufficientFee, "some XRP, but short of the fee");
        assert_eq!(check(0, 12), TxResult::InsufficientFeeBalance, "no XRP at all");
        assert_eq!(check(0, 0), TxResult::Success, "a zero fee needs nothing");
        let elsewhere = test_state_with_account(&[0xFF; 20], 1_000, 1);
        assert_eq!(check_fee(&test_tx(acct, 12, 1), &Sandbox::new(&elsewhere)), TxResult::NoAccount);

        assert_eq!(TxResult::InsufficientFee.code_str(), "tecINSUFF_FEE");
        assert!(TxResult::InsufficientFee.is_claimed());
        assert_eq!(TxResult::InsufficientFeeBalance.code_str(), "terINSUF_FEE_B");
        assert!(!TxResult::InsufficientFeeBalance.is_claimed());
    }

    /// The Delegate pays when the transaction names one (`getFeePayer` → `getInitiator`).
    #[test]
    fn check_fee_and_the_charge_read_the_delegates_balance() {
        let (acct, delegate) = ([0x05u8; 20], [0x06u8; 20]);
        let mut state = test_state_with_account(&acct, 1_000_000, 1);
        let root = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(delegate),
            "Balance": "5",
            "Sequence": 1,
            "OwnerCount": 0,
        });
        state
            .state_map
            .insert(keylet::account_root_key(&delegate), serde_json::to_vec(&root).unwrap())
            .unwrap();
        let mut tx = test_tx(acct, 12, 1);
        tx.fields = serde_json::json!({ "Delegate": hex::encode(delegate) });
        let sandbox = Sandbox::new(&state);
        assert_eq!(check_fee(&tx, &sandbox), TxResult::InsufficientFee);
        assert_eq!(fee_charged(&tx, &sandbox), 5);
    }

    /// Step 2 receipt #109364826 4B729435C2DF (Batch EFFF83258325): a delegated inner of a Batch carries Fee 0.
    /// rippled's `payFee` peeks the fee payer and returns before `view().update(sle)` when nothing is paid
    /// (Transactor.cpp:635), so the delegate's root is not in the inner's table. We wrote it back as found, and
    /// since the sandbox logs every write (`Sandbox::written`) the inner's record gave the root FinalFields the
    /// network's does not have. With a fee the delegate's root is written as before.
    #[test]
    fn a_delegate_that_pays_no_fee_is_not_written() {
        let (acct, delegate) = ([0x05u8; 20], [0x06u8; 20]);
        let mut state = test_state_with_account(&acct, 1_000_000, 1);
        let root = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(delegate),
            "Balance": "500",
            "Sequence": 1,
            "OwnerCount": 0,
        });
        let delegate_key = keylet::account_root_key(&delegate);
        state.state_map.insert(delegate_key, serde_json::to_vec(&root).unwrap()).unwrap();
        for (fee, written) in [(0u64, false), (12, true)] {
            let mut tx = test_tx(acct, fee, 1);
            tx.fields = serde_json::json!({ "Delegate": hex::encode(delegate) });
            let mut sandbox = Sandbox::new(&state);
            sandbox.erased_begin();
            assert_eq!(apply_common(&tx, &mut sandbox), TxResult::Success);
            assert_eq!(sandbox.written().contains(&delegate_key), written, "fee {fee}");
            assert_eq!(sandbox.modifications().contains_key(&delegate_key), written, "fee {fee}");
            assert!(sandbox.written().contains(&keylet::account_root_key(&acct)), "the account's own root is always written");
            let v: serde_json::Value = serde_json::from_slice(&sandbox.read(&delegate_key).unwrap()).unwrap();
            assert_eq!(v["Balance"], (500 - fee).to_string());
        }
        // A fee claim goes through `reset`, which updates the payer whatever the fee (Transactor.cpp:1405-1407).
        for fee in [0u64, 12] {
            let mut tx = test_tx(acct, fee, 1);
            tx.fields = serde_json::json!({ "Delegate": hex::encode(delegate) });
            let mut sandbox = Sandbox::new(&state);
            sandbox.erased_begin();
            assert_eq!(claim_common(&tx, &mut sandbox), TxResult::Success);
            assert!(sandbox.written().contains(&delegate_key), "claim, fee {fee}");
            let v: serde_json::Value = serde_json::from_slice(&sandbox.read(&delegate_key).unwrap()).unwrap();
            assert_eq!((v["Balance"].clone(), v), (serde_json::json!((500 - fee).to_string()), {
                let mut r = root.clone();
                r["Balance"] = serde_json::json!((500 - fee).to_string());
                r
            }));
        }
        // The fee payer must still exist (rippled: tefINTERNAL from the peek, before the zero-fee return).
        let alone = test_state_with_account(&acct, 1_000_000, 1);
        let mut tx = test_tx(acct, 0, 1);
        tx.fields = serde_json::json!({ "Delegate": hex::encode(delegate) });
        assert_eq!(apply_common(&tx, &mut Sandbox::new(&alone)), TxResult::NoAccount);
    }

    #[test]
    fn apply_common_no_account() {
        let acct = [0x03u8; 20];
        let state = test_state_with_account(&[0xFF; 20], 1_000_000, 1); // different account

        let mut sandbox = Sandbox::new(&state);
        let tx = test_tx(acct, 12, 1);
        let result = apply_common(&tx, &mut sandbox);
        assert_eq!(result, TxResult::NoAccount);
    }

    #[test]
    fn tx_result_codes() {
        assert_eq!(TxResult::Success.code_str(), "tesSUCCESS");
        assert!(TxResult::Success.is_success());
        assert!(TxResult::Success.is_claimed());
        assert!(!TxResult::Malformed.is_claimed());
        assert!(!TxResult::PastSeq.is_claimed());
        assert!(TxResult::NoDst.is_claimed()); // tec codes are claimed
        // terNO_ACCOUNT, as rippled spells it: a retry the passes keep, not a tef they drop.
        assert_eq!(TxResult::NoAccount.code_str(), "terNO_ACCOUNT");
        assert!(!TxResult::NoAccount.is_claimed());
    }

    #[test]
    fn txfields_from_json_reads_the_common_fields_and_defaults_inner_batch_off() {
        let tx = serde_json::json!({
            "TransactionType": "Payment",
            "Account": "0000000000000000000000000000000000000001",
            "Fee": "12",
            "Sequence": 7,
            "LastLedgerSequence": 99,
            "Amount": "1000000",
        });
        let f = TxFields::from_json(&tx).expect("fields");
        assert_eq!(f.tx_type, "Payment");
        assert_eq!(f.fee, 12);
        assert_eq!(f.sequence, 7);
        assert_eq!(f.ticket_seq, None);
        assert_eq!(f.last_ledger_seq, Some(99));
        assert!(!f.inner_batch);
        assert!(!f.fee_missing());
    }

    #[test]
    fn fee_missing_is_waived_for_a_batch_inner() {
        let tx = serde_json::json!({
            "TransactionType": "Payment",
            "Account": "0000000000000000000000000000000000000001",
            "Fee": "0",
            "Sequence": 7,
        });
        let mut f = TxFields::from_json(&tx).expect("fields");
        assert!(!f.fee_missing(), "finding 313: a standalone zero-fee tx is valid");
        f.inner_batch = true;
        assert!(!f.fee_missing(), "a batch inner carries Fee 0 by rule");
    }

    #[test]
    fn batch_result_codes_have_their_rippled_names() {
        assert_eq!(TxResult::InvalidFlag.code_str(), "temINVALID_FLAG");
        assert_eq!(TxResult::Redundant.code_str(), "temREDUNDANT");
        assert_eq!(TxResult::BadSigner.code_str(), "temBAD_SIGNER");
        assert_eq!(TxResult::InvalidInnerBatch.code_str(), "temINVALID_INNER_BATCH");
        assert_eq!(TxResult::ArrayEmpty.code_str(), "temARRAY_EMPTY");
        assert_eq!(TxResult::TemArrayTooLarge.code_str(), "temARRAY_TOO_LARGE");
        assert_eq!(TxResult::SeqAndTicket.code_str(), "temSEQ_AND_TICKET");
        assert_eq!(TxResult::BadSignature.code_str(), "temBAD_SIGNATURE");
        assert_eq!(TxResult::BadRegKey.code_str(), "temBAD_REGKEY");
        assert_eq!(TxResult::InvalidTx.code_str(), "temINVALID");
        assert_eq!(TxResult::BadSrcAccount.code_str(), "temBAD_SRC_ACCOUNT");
        assert_eq!(TxResult::Already.code_str(), "tefALREADY");
        for r in [TxResult::InvalidFlag, TxResult::Redundant, TxResult::BadSigner,
                  TxResult::InvalidInnerBatch, TxResult::ArrayEmpty, TxResult::TemArrayTooLarge,
                  TxResult::SeqAndTicket, TxResult::BadSignature, TxResult::BadRegKey, TxResult::InvalidTx,
                  TxResult::BadSrcAccount, TxResult::Already] {
            assert!(!r.is_claimed(), "{:?} is a tem or tef code, never claimed", r);
            assert!(!r.is_success());
        }
    }
}
