# The types the main network has too, in the mempool check (2026-12-23)

Feature `pq`, AlphaNet's profile. Branch `pq/alphanet-own-rules`, on the commit with AlphaNet's 49 own types. Not on main, not in the
live validator, whose mempool check is untouched.

## What was missing

For a type the main network has, the mempool checked what every transaction shares, and little of the type's own: an offer of XRP for
XRP was Valid. XRPLF's branches add something to 21 of these types besides, five of the amendments switched on at AlphaNet:

| Amendment | Adds |
|---|---|
| OfferQualifiers | OfferCreate: all or none, post only, `MinQuantity` |
| MPTStructuredData | MPTokenIssuanceCreate, …Set: a schema that says what the metadata hold |
| VaultContinuousAccrual | VaultCreate, VaultSet: rolling vaults, fees, how interest is counted; when one may pay in |
| StructuredCredit | VaultCreate: a vault in parts; VaultDeposit, …Withdraw, …Clawback: which part |
| LoanCollateral | LoanBrokerSet, LoanSet, LoanPay, LoanManage: what is lent on |
| AMMCurves | the AMM types: pools in ranges, near one price, in bins |
| fixTokenEscrowV1_1 | EscrowCreate: tokens of a pool, or of an issuer that signs no more |
| AccountLeasing (off at AlphaNet) | Payment, LoanSet, LoanManage, SponsorshipTransfer |

## What it does now

1. **The fields** a type must and may have, for every type (`templates.rs`; before: AlphaNet's own).
2. **The flags** it has, from the network's own `server_definitions`, less what an amendment that is off takes away.
3. **The first checks** (`preflight`): AlphaNet's additions are judged and taken out (`known_types.rs`), then the type's own rules are
   run. The transactors the engine applies ledgers with (`xrpl_ledger::tx`) have them for vaults, brokers and loans. For the other types they
   leave most of them out, because a transaction that fails one is never in a ledger; those are in `known_types/first.rs`.
4. **What the ledger refuses** (`preclaim`, where it takes no fee): `known_types/refused.rs`.
5. **The result**: the transactor itself runs on a view that is filled with what it asks for (`known_types/result.rs`), for 43 types. It says
   that it does not know where AlphaNet's code differs or the reader cannot follow: a field AlphaNet added, in the transaction or an
   entry it reads; an order book or a directory; somebody else's fee or reserve, a delegate; a currency its issuer has locked.

6. **What it costs**, where that is not the usual fee: an escrow with code (nine base fees more and 5 drops a byte), finishing one with
   fuel (its gas at the validators' price, or a drop each), a loan's instalments (a base fee for each five that an amount pays). A drop
   short was Valid here and `telINSUF_FEE_P` there.

**Not told:** the results of vault and loan types (AlphaNet counts their interest in ways of its own), AccountDelete, Batch, EscrowFinish.
**Not checked:** whether an escrow's code runs.

## How it is tested

- `tests/mempool_known_types.rs`: a row for each rule.
- The same file reads the public lab repo's records when `XRPL_LAB_RECORDS` names them: 2,973 transactions that XRPLF's code took in
  our drills. None is refused by a type's first checks. It found one mistake before any network did: a loan whose borrower signs with a
  post-quantum key was refused, because the ledger crate knows classic keys only.
- Private networks: `privnet/known_drill.py` in the lab repo.

| Net | What | Transactions | Refused by xrpld | …of which our engine called valid before | …and now | Results it says beforehand, all right |
|---|---|---|---|---|---|---|
| KA | Offers, payments, settings, signer lists, checks, lines | 76 | 47 | 46 | 0 | 24 of 29 |
| KB | NFTs, tokens, credentials, identities, prices, domains | 69 | 32 | 32 | 0 | 36 of 37 |
| KC | Escrows, channels, pools, vaults, loan terms | 62 | 38 | 38 | 0 | 14 of 24 |
| | **All** | **207** | **117** | **116** | **0** | **74 of 90** |

Every row was as expected. Before: the engine of commit 75e71a15.

The fees (item 6) on a network of their own, KD: 9 of 9. An escrow whose program returns 1 was released at its exact fee, one whose program
returns 0 was not (`tecBYTECODE_REJECTED`); a drop short was `telINSUF_FEE_P` in all three cases, which the engine had called Valid.

## XRPLF's other branches

Of ten `xrplf/*` branches not studied before, nine have their amendments in what the drills run (looked through on 23 December). The tenth is
`xrplf/alphanet-pq-kem`. Its sealed peer link is here since
22 December (`peer-ratchet-2026-12-22.md`). Its new type KEMKeySet (an account publishes an ML-KEM-1024 key) is not: the branch numbers it 254, which
AlphaNet's build gives ConfidentialMPTMigrate, so it cannot come to AlphaNet under that number.
