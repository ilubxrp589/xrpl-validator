# The own rules of AlphaNet's types, in the mempool check (2026-12-23)

Feature `pq`, AlphaNet's profile. Branch `pq/alphanet-own-rules`, on `pq/escrow-key-condition`. Not on main, not in the live validator.

AlphaNet's build `c755b98` has 141 transaction types. Until today the engine knew 49 of them only by what every transaction shares:
the amendment, the signatures, the sequence, the fee, who may sign. It called such a transaction Valid where AlphaNet refuses it for a
rule of the type's own. This adds those rules, a family at a time.

## What a type's rules are

In the order xrpld runs them, read in XRPLF's code as AlphaNet's build has it:

1. **The template**: which fields it must have and may have, and where a token (an MPT) may stand. For all 49, from the network's own
   `server_definitions` (`templates.rs`). The templates of the objects inside an array are not checked.
2. **The flags** it has of its own. For all 49.
3. **`preflight`**: what the transaction alone gets wrong. Final.
4. **`preclaim`**: what the ledger says against it. A `tem` or `tef` is final, a `ter` holds the transaction.
5. **`doApply`**, as far as the entries it reads can be named beforehand.

A `tec` takes the fee and is no refusal: the transaction stays Valid and the engine says beforehand which code it will get. Where the
result turns on something the mempool's reader cannot walk (an order book), or on arithmetic that is not ported, it says so instead.

The transactors' own helpers for balances, freezes and authorization (`xrpl_ledger::tx::holding`) are used, not written again: they run
on a ledger view that is filled with what they ask for (`own_rules/ledger.rs`). For that the sandbox logs the keys it does not hold,
while asked to (`miss_log_begin`, off otherwise). On AlphaNet an issuer may lock a whole currency (`TokenIssuance`); that counts as a freeze.

## The families

| Types | Where | Not predicted |
|---|---|---|
| OptionPairCreate, OptionCreate, OptionSettle (250 to 252) | `options.rs` | whom an offer meets; settling one that was matched |
| BeneficiarySet (200), PaymentChannelClawback (223) | `accounts.rs` | |
| SubscriptionSet, SubscriptionCancel, SubscriptionClaim (224 to 226) | `subscription.rs` | a claim whose payee has no line yet |
| TokenIssuanceCreate, …Set, …Destroy, TokenConvert (202 to 205) | `tokens.rs` | |
| RepoCreate, RepoAccept, RepoCancel, RepoClose, RepoDefault (206 to 210) | `repo.rs` | what goes to who has no line yet |
| AMMCollectFees, AMMPositionTransfer, AMMBinCreate, AMMBinDestroy (227 to 230) | `pools.rs` | what was earned |
| CouponScheduleCreate, …Set, …Delete, CouponClaim, CouponPay (218 to 222) | `coupons.rs` | a claim in anything but XRP |
| LoanTransfer (243) | `loans.rs` | whether the buyer's vault and cover are enough |
| VaultManagerSet, VaultTrade, VaultMark, VaultManagerCover, VaultManagerClaim, VaultManagerDelete (244 to 249) | `managers.rs` | what a trade fetches; what the fees come to |
| PerpExchangeSet, …Delete, PerpMarketSet, …Delete, MarginDeposit, MarginWithdraw, PerpOrderCreate, …Cancel, PerpLiquidate, PerpRefresh (231 to 240) | `perps.rs` | what an order, a liquidation, a refresh or a new market comes to; whether positions leave a withdrawal free |
| ContractCreate, ContractModify, ContractDelete, ContractClawback, ContractUserDelete, ContractCall (103 to 108) | `contracts.rs` | what a call does; whether a contract's account can be deleted |

**Not checked, so such a transaction may be Valid here and refused there:** whether new code is what the server's machine runs
(ContractCreate, ContractModify), and an OptionCreate that meets an offer in its book whose premium is in another currency.

## Two refusals that were wrong

Writing the contracts' tests showed two cases where the engine refused what AlphaNet takes, since it knows these types (this morning):

- a contract whose functions have parameters, and a call that sends something along: their fields are of two serialized types
  (`Data`, `DataType`) that neither the engine's reader nor the SDK's codec knew, so the transaction was "unreadable";
- a ContractModify was asked for an owner reserve in its fee, which only ContractCreate pays.

A ContractCall's gas counts in its fee now, at the price the validators voted, or the default (a drop for each) where the fees' entry
says nothing, as AlphaNet's own does.

## What the live runs corrected

An entry leaves out a field its template calls `soeDEFAULT` while it is zero. The coupons' rules took a missing pool for one they could
not read; the first live coupon showed it. The tests' ledger leaves such fields out now, as xrpld does.

## The drill

Private networks of three validators each, our own merge of XRPLF's public branches with AlphaNet's amendments, not AlphaNet's build; every
type, twenty of them with each of eight kinds of key. The table is the last run of each, after mistakes in the drivers and the engine were
corrected. Beside each network
the same one with the engine of that morning (d995fdad). `privnet/alphanet-own-rules-2026-12-23.md` in the lab repo.

| Net | What | Transactions | Refused by xrpld | …of which our engine called valid this morning | …and now | Results it says beforehand, all right |
|---|---|---|---|---|---|---|
| OP | Options | 79 | 17 | 16 | 1 (D7) | 25 |
| AC | Beneficiary, channel clawback, subscriptions | 112 | 16 | 16 | 0 | 96 |
| TR | Currencies' own entries, repos | 112 | 13 | 13 | 0 | 99 |
| PV | Pools, coupons, a loan sold, fund managers | 104 | 13 | 12 | 0 | 84 |
| FC | Futures, contracts | 105 | 25 | 22 | 0 | 51 |
| | **All** | **512** | **84** | **79** | **1** | **355** |

Every row was as expected. The one refusal still called valid is D7 (an order book this engine does not read). The engine of the morning also
refused 7 transactions xrpld took (N7, K6, K8, K9, Y1, Y3, Y4: a contract's parameters, and the fee of a ContractModify).
