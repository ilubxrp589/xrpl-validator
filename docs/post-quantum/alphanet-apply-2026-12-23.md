# The engine applies AlphaNet's transactions to a ledger (from 2026-12-23)

Branch `pq/alphanet-apply`, on `pq/alphanet-own-rules`. Not on main, not in the live validator.

Until now our engine could check AlphaNet's transactions before a ledger, and apply only the types the main network has: 67 of the
141 types of AlphaNet's build `c755b98`. A validator must do both, and end each ledger with the same bytes as the others.

## The exam

Nine private networks of 23 December (three validators each, our own merge of XRPLF's public branches with AlphaNet's amendments, not
AlphaNet's build) held every one of AlphaNet's 49 newest types, twenty of them with eight kinds of key. The lab repo's `export_chain.py`
wrote their ledgers out: 912 ledgers, 2,802 transactions, in the ledgers' own bytes (`crates/xrpl-node/tests/vectors/alphanet_exam`).
A tenth file (`CO`, 69 ledgers, 284 transactions) holds what code may ask, three more (`VA`, `LT`, `LO`, 1,468 ledgers, 907 transactions)
vaults and loans, and two (`PO`, `PB`, 467 ledgers, 1,008 transactions) trades: see below.

`tests/alphanet_apply.rs` applies them all with our engine, in under a second in a release build, and compares every entry that changed here
or there, byte for byte, with the checks a ledger ends with (invariants) on. Each ledger starts from the true state of the one before.
Where an escrow's or a contract's code ran, the fuel it used is compared too. A transaction the codec cannot read stops the exam: at first
four with a contract's parameters were passed over in silence (their ledgers were counted as wrong all the same).

    cargo run --release -p xrpl-node --features pq --example alphanet_exam -- crates/xrpl-node/tests/vectors/alphanet_exam/*.gz

| | Ledgers the same to the byte |
|---|---|
| The engine as it was | 588 of 912 |
| Subscriptions | 626 |
| Repos, the beneficiary | 677 |
| Options | 739 |
| Coupons | 766 |
| Channels of tokens | 773 |
| Tokens' own entries | 806 |
| Published post-quantum keys | 815 |
| Perpetual futures | 854 |
| Pools of ranges and of bins | 865 |
| Vaults counted by their parts, their classes, their managers | 891 |
| Offers with conditions, a token's schema | 895 |
| Loans of such vaults, and loans sold | 901 |
| Escrows of a pool's shares | 902 |
| Escrow code and contracts | **912** |

## What is done

| Family | Where | Transactions |
|---|---|---|
| Subscriptions (3 types) | `tx/alphanet/subscription.rs` | 73 of 73 |
| Repos (5) | `repo.rs` | 56 of 56 |
| Who inherits (1), and the time of an account's last word, which every transaction keeps | `beneficiary.rs` | 19 of 19 |
| Options (3), with their books, and an expiry whose changes stay under `tecEXPIRED` | `options.rs` | 73 of 73 |
| Coupons of a bond (5), worked out wherever a holding of the bond changes | `coupons.rs` | 44 of 44 |
| Channels of tokens (their claw back, and what changes in three types), a channel's new key | `channels.rs` | 18 of 18; no claim of tokens and no new key in the exam |
| Tokens' own entries (4): what is out, its cap, its lock and its fee, asked wherever an issued currency moves | `tokens.rs` | 48 of 48 |
| Post-quantum keys that others may name (1) | `keys.rs` | 9 of 9 |
| Perpetual futures (10): funding, margin, the book, liquidation, who bears a loss | `perps.rs` | 59 of 59 |
| Pools of ranges, of bins, and of two assets of one worth: made, paid into and out of (4 types, and three changed ones) | `curves.rs`, `pools.rs` | 24 of 24 |
| Swaps through those pools, in payments and offers; their votes, bids, claw backs and end | `flow/amm_curves.rs`, `pools.rs`, `pool_checks.rs` | see below |
| Vaults on AlphaNet's terms: counted by their parts on a grid, classes of debt, windows with one price, fees: made, changed, paid into; what they pay back, to whom it belongs or to an issuer, and their end | `vaults.rs`, `payouts.rs` | 16 of 16, and see below |
| Vault managers (6): mandate, cover, marks, trades, fees | `managers.rs` | 29 of 29 |
| Loans of a vault on the grid, and a loan sold to another vault's broker | `loan.rs`, `loans.rs` | 9 of 9, and see below |
| Loans on collateral: its price by oracles, margin calls, liquidation, what is recovered after a default; brokers for members of a domain only (`LoanCollateral`, `LendingProtocolV1_2`) | `collateral.rs`, `lending.rs` | see below |
| Escrows of a pool's tokens, or of an issuer nobody can sign for (`fixTokenEscrowV1_1`) | `escrow.rs` | 1 of 1 |
| Escrows with code (`SmartEscrow`): made, finished by what the code says, its data kept though it refuses, cancelled | `escrow.rs`, `code.rs` | 9 of 9, and 208 in `CO` |
| Contracts (4 types): their source, payments that come with a call, what they keep for others, transactions they send | `contracts.rs`, `code.rs` | 21 of 21, and 36 in `CO` |
| Offers that are taken whole, by no less than a part, or not at entry (`OfferQualifiers`) | `offer.rs`, `flow/book_step.rs` | 10 of 10, and see below |

## Vaults and loans

`money_drill.py` of the lab repo runs one server alone, with a clock it can move, and does thousands of random things with vaults of XRP, of an
issued currency and of a token: open, with fees, with windows, closed-ended, in classes. Money goes in and comes out, issuers claw back, loans
are paid on time, late, early and too much, impaired, defaulted. Random steps rarely get a loan into real trouble, so other worlds tell such stories
on purpose: a loan just inside its limit, then the price falls or a season passes, a margin call, the cure or the liquidation, the default,
and what others still recover.

| | Transactions | Ledgers the same to the byte |
|---|---|---|
| 42 runs, vaults counted by their parts | 34,583 | 97,660 of 97,660 |
| 6 runs, vaults of before (without `LendingProtocolV1_2`) | 3,935 | 11,351 of 11,351 |

Among them, with success: 3,735 loans, 958 liquidations, 841 margin calls, 2,324 defaults, 374 withdrawals, 28 claw backs. The first run, before any of
this was written, had 88 of 919 transactions wrong. Two smaller things the runs found: our checks after a transaction did not know that collateral
may move without its vault, nor that a broker may hold a second asset.

Not here: loans that lease an account (`AccountLeasing` is off on AlphaNet), vaults that count interest as it is earned (accounting method 2, which no
vault can have while `LendingProtocolV1_2` is on), and two of `ValidLoanBroker`'s checks after the fact, which only a wrong transactor could fail.

## Trades

`trade_drill.py` of the lab repo, one server alone: pools of `x * y = k`, of ranges, of two assets of one worth and of bins between XRP, dollars and
euros, books beside them, and random offers and payments through one or two of them, with every flag and AlphaNet's conditions; lenders come,
go, vote, bid and take their fees, issuers claw back, emptied pools are deleted.

| | Transactions | Ledgers the same to the byte |
|---|---|---|
| 86 runs | 58,481 | 57,751 of 57,751 |

Among them, with success: 9,338 payments, 7,889 offers, 4,263 deposits, 3,657 withdrawals, 150 votes, 40 claw backs; and 360 results that xrpld's own checks
refused, for the same reasons here.

The first runs had up to one in ten transactions wrong, depending on the pool. What was missing or wrong:

- **`MPTokensV2`**, which AlphaNet has on and no other network, also changes a little for XRP and issued currencies: a drop too many at the end of a pool's
  offer that would be worse than the wanted price is left, an offer of which nothing remains after the fee goes from the book, a pool may not lose
  both sides while LP tokens are out. Without that amendment the engine was right in every ledger from the start: the main network is not touched.
- Pools of two assets of one worth: the pool's own token (its code names the curve), votes on the amplification, and that LP tokens stand for the sum of
  the curve, not for the root of the product, when a deposit or a withdrawal is judged.
- What an amount is rounded to on its way through a curve: the rounding xrpld asks for counts for whole units only, an issued currency goes to the nearest.
- A pool of bins offers at one price, which carries the transfer fee like an offer in the book.
- AlphaNet's build is from before the release of 3.5.0. It has `fixCleanup3_5_0` on, without what that amendment got last: strands ranked
  again when the tip of a book was no good, who may hold a pool's token, the floor of a bid, who is the issuer of a frozen
  line (`amendments::fix_cleanup_3_5_0_released`). To be looked at whenever AlphaNet gets a new build.
- xrpld's checks of its pools after a transaction (`pool_checks.rs`) refuse some of its own swaps and withdrawals. The engine makes the same swaps, so it has to
  refuse the same; why they are refused is in the lab repo (`findings/2026-12-24-pools-of-ranges-and-bins.md`).

## Tokens in books, paths and pools

`MPTokensV2` is on at AlphaNet and on no other network: a token (MPT) trades like a currency. Payments go through a token's books and pools, and every payment of
a token now takes the payment engine's way; offers, all four kinds of pools and checks may name one; who buys a token they never had gets a place for it.
In the engine: a third kind of amount beside XRP and issued currencies (`flow/amounts.rs`), its arithmetic, its step at a strand's end and what
the payment remembers of its moves (`flow/tokens.rs`, `flow/payment_sandbox.rs`), offers (`tx/alphanet/token_offers.rs`), checks (`token_checks.rs`) and pools
(`token_pools.rs`). On a ledger without the amendment none of it is reached.

`token_drill.py` of the lab repo: `trade_drill.py`'s world with tokens of coarse, fine and huge units, with a fee, with a limit, one of which there is almost as much as
there may be, one that asks for permission, one that may not be traded, one that may not be passed on, and the shares of a vault. Tokens are locked and let go,
permissions given and taken, checks written and cashed; one amount in a hundred is near the largest there is.

| | Transactions | Ledgers the same to the byte |
|---|---|---|
| 159 runs, each another random seed | 84,251 | 58,818 of 58,818 |

The first runs of the finished code had 15 of 3,271 ledgers wrong; the larger ones after them, six more transactions. What was wrong (all fixed, and the runs done again):

- Two roundings: a pool's price formula leaves its own rounding on while it turns the result into an amount, and what is left of a pool's
  issued currency after a swap is an amount (sixteen digits) before the formula goes on.
- An offer's token amount was read with sixteen digits; it can have nineteen.
- Where xrpld throws: a payer whose own offer is taken holds, for a moment, more of a token than an amount can say, and a swap of one unit through a
  range moves nothing. Both end the whole payment (`tecINTERNAL`), not only the path.
- Our check after a transaction of who may make a place for a token did not know AlphaNet's pools.

AlphaNet's own ledgers, from its public server since 24 December (reading only): the state's hash is worked out from ours and compared.
The first 831 are the same. No transaction was in any of them, so this shows that we read and hash all of AlphaNet's state as it does, and no more than that.

## Code

The machine that runs an escrow's or a contract's code is XRPLF's own, unchanged (`vendor/xrplf-wasm`, their three Rust crates and wasmi
2.0.0), so what is ours is only what it asks: 78 functions that read the transaction and the ledger, make keys, check signatures, count with
19 digits, keep a contract's data and send its transactions. `code_drill.py` of the lab repo asks all of them, with right and wrong arguments:
every field of 25 kinds of entry, every key, 2,400 sums with random numbers in each rounding, and more. The code keeps each answer in the
ledger, so an answer of ours that differs is a byte that differs. The first runs found five such places (all fixed); with 45,000
more sums in three other runs, none.

One thing looks like a mistake in XRPLF's code, and is followed as it is: a contract may send a ready-made transaction without the flag of an
inner one; xrpld adds the flag to its copy, and files the copy under the id the transaction had before. In that ledger's transaction tree the
id is not the hash of what stands under it. Seen on the private server in each run (the drill computes the tree both ways).

Each type is off (`temDISABLED`) where its amendment is not enabled, so a network without them is not touched. The invariants know
AlphaNet's entries: which types there are, which hold XRP that is in no account, what their pseudo-accounts may own. Its own new invariants
(such as `ValidCouponSchedule`) are not ported: they only speak up when a transactor is wrong, and the exam compares what it wrote.

What may not be paid, sent a check, a channel or an escrow because it is no person's account is now one rule in one place (`is_pseudo_root`),
with AlphaNet's five kinds beside the main network's three.

What looks like a mistake in XRPLF's options code (the lab repo's `findings/2026-12-23-options-settling.md`) is ported as it is: a ledger has to
come out as theirs.

## What is left

24 types, and what AlphaNet's amendments change in 21 of the main network's (`alphanet-known-types-2026-12-23.md`): the firewall, confidential amounts and ballots, sponsorships, proposals, and the lattice key type. Passkeys are on hold.
The exam proves what its ledgers hold, not every branch of every type. Not in it yet: a token channel's claim, a channel's new key, the types with confidential amounts, the firewall's, ballots, sponsorships, proposals; their networks have to be exported too.
