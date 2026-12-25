# The engine applies AlphaNet's transactions to a ledger (from 2026-12-23)

Branch `pq/alphanet-apply`, on `pq/alphanet-own-rules`. Not on main, not in the live validator.

Before this branch our engine could check AlphaNet's transactions before a ledger, and apply only the types the main network has: 67 of the
141 types of AlphaNet's build `c755b98`. Now it applies 136; what the other five are is at the end. A validator must do both, and end each ledger with the same bytes as the others.

## The exam

Nine private networks of 23 December (three validators each, our own merge of XRPLF's public branches with AlphaNet's amendments, not
AlphaNet's build) held every one of AlphaNet's 49 newest types, twenty of them with eight kinds of key. The lab repo's `export_chain.py`
wrote their ledgers out: 912 ledgers, 2,802 transactions, in the ledgers' own bytes (`crates/xrpl-node/tests/vectors/alphanet_exam`).
A tenth file (`CO`, 69 ledgers, 284 transactions) holds what code may ask, three more (`VA`, `LT`, `LO`, 1,468 ledgers, 907 transactions)
vaults and loans, two (`PO`, `PB`, 467 ledgers, 1,008 transactions) trades, three (`TK`, `TP`, `TQ`) tokens, eleven of 24 December one of each family further down, and two (`CE`, `CF`) the elliptic form of the encrypted balances: 9,215 ledgers in all.

`tests/alphanet_apply.rs` applies them all with our engine, in some fifteen seconds in a release build (most of it the proofs), and compares every entry that changed here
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

Loans that lease an account, and vaults that count interest by the second, came a day later: see "Off on AlphaNet, and here all the same". Not here: two of
`ValidLoanBroker`'s checks after the fact, which only a wrong transactor could fail.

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
The first 831 are the same. No transaction was in any of them, so this shows that we read and hash all of AlphaNet's state as it does, and no more than that. (Those with transactions: see "AlphaNet's own transactions".)

## Who pays for whom, what may leave, what others sign

`Sponsor`: somebody else pays an account's fee, or the reserve of what it owns, or of the account itself. That is asked at some forty-five places where an
entry is made or goes, now by one module (`tx/sponsor.rs`), and the two types of its own are in `sponsorship.rs`. `Firewall`: an account says what may leave it, how much
in a time, and to whom; every transaction is measured after it ran (`firewall.rs`), and `FirewallLimits` with it, which is off on AlphaNet. `Cosign`: a transaction waits in the ledger for others
to sign (`proposals.rs`). `OnChainManifests`: a validator's manifest as an entry (`manifests.rs`).

## Balances that nobody can read

`confidential.rs`: a token whose balances are encrypted with a lattice (`ConfidentialTransferLattice`): put in, merged, refreshed, sent, taken out, clawed back. The ledger adds
ciphertexts without reading them; the arithmetic and the proofs are the SDK's (`crates/xrpl-node/src/alphanet_lattice.rs`). With it came what `MPTokenIssuanceSet` changes under
`DynamicMPT`: flags for good, and what is made unchangeable.

`ballots.rs`: secret ballots. Votes are ciphertexts on the curve secp256k1, added up by the ledger; what was voted with stays locked until the ballot closes. The four proofs
(of a key, of a sum's content, of a number's range, of one amount in several places) are checked in Rust, on the crate `k256` (`alphanet_curve.rs`), after XRPLF's C library mpt-crypto 1.0.2. In the drill
that library makes them, so prover and verifier are not of one hand. A ballot of more than two options can be made, but nobody can vote on it: their range check takes one or two
values (lab repo, `privnet/ballot-options-drill-2026-12-17.md`); ours does the same.

## Off on AlphaNet, and here all the same

- `AccountLeasing` (`lease.rs`): a loan whose XRP pays the reserves of accounts that the borrower makes; and a sponsor who takes back an account that has nothing left.
- Vaults that count interest by the second (`accrual.rs`): they can only be made while `LendingProtocolV1_2` is off. None of AlphaNet's 411 vaults is one.
- `FirewallLimits`, and a channel's new key.
- `QuantumRecover` (`moves.rs`, amendment `QuantumSunset`): who proves to know the seed of an account's older key may sign for it from then on, with a post-quantum key.
- `ConfidentialMPTMigrate` (`confidential.rs`, `ConfidentialMPTMigration`): a holder encrypts for the lattice what was encrypted on the elliptic curve.

The last two rest on receipts of RISC Zero's machine, which the node checks through the SDK. Three private networks of 23 December had made such proofs for real, with XRPLF's two
programs as we built them: 6 of 6 and 2 of 2, three of them with a byte of the proof changed, in 6,122 ledgers, all but two the same to the byte (in the two are the elliptic form's own types).
A normal build takes only proofs of XRPLF's own programs, and refuses those (`tests/alphanet_apply.rs`, both ways).

## What the main network could vote in next: XRPLF's released 3.5.0

3.5.0 has `ConfidentialTransfer` with elliptic curves, supported and voted down so far. `confidential_curve.rs` has its five types: every amount is encrypted by the sender, once for each who may read it
(the holder, the issuer, an auditor), the ledger adds the ciphertexts, and the proofs say that all hold one amount and that nobody spends what is not there. The proofs are checked by the same Rust code as the
ballots' (`alphanet_curve.rs`); in the drill XRPLF's own library makes them (lab repo, `privnet/curve_drill.py`, `curve-proof-driver.c`).

Here the server is not our merge but the released 3.5.0 itself, alone, with the main network's amendments and what it supports besides:

| Drill, on 3.5.0 | Runs | Transactions | Ledgers the same to the byte |
|---|---|---|---|
| `curve_drill.py` (encrypted balances on the elliptic curve) | 21 | 6,640 | 9,375 of 9,375 |
| `money_drill.py` (vaults and loans) | 6 | 5,582 | 106,012 of 106,012 |
| `sponsor_drill.py` (who pays for whom) | 6 | 882 | 1,841 of 1,841 |
| `token_drill.py` (tokens (MPT)) | 6 | 4,386 | 4,543 of 4,543 |
| `trade_drill.py` (trades through pools and books) | 6 | 6,623 | 6,325 of 6,325 |
| `poor_drill.py` (accounts at the edge of their reserve) | 6 | 11,309 | 6,665 of 6,665 |

Not here: `ConfidentialMPTKeyRotation` without the lattice, which 3.5.0 does not support and XRPLF has not finished (its two types do not check their proofs yet). And one thing to know: the curve is
compiled in with feature `pq` only, which the live validator's build does not have.

## Votes

With `SmartEscrow` on, a vote on fees is also one on what code may use, and the amendment itself writes the first limits. The engine left both out, in silence; no drill had voted.
Found by reading XRPLF's code for every amendment our crate never names, shown by `fee_drill.py` (one ledger wrong in each of three runs), fixed. In the same file: a validator with a post-quantum key can be
put on the list of those that are away (its key was no key to us).

## Accounts at the edge of their reserve

When a payment ends a trust line, its owner has one entry less. xrpld lets the payment itself still count with the old number, so the freed reserve cannot be spent in it.
A drill of accounts at the edge of their reserve (`poor_drill.py`) asks that and more: 3,744 of 3,744 ledgers the same.

## The drills of the night of 24 December

One server alone each, random steps, every refusal counted too.

| Drill (lab repo, `privnet/`) | Runs | Transactions | Ledgers the same to the byte |
|---|---|---|---|
| `sponsor_drill.py` | 41 | 43,365 | 248,771 of 248,771 |
| `wall_drill.py` (firewalls) | 36 | 27,011 | 48,832 of 48,832 |
| `proposal_drill.py` | 16 | 16,729 | 106,334 of 106,334 |
| `manifest_drill.py` | 12 | 2,460 | 16,395 of 16,395 |
| `secret_drill.py` (encrypted balances, `DynamicMPT`) | 41 | 8,547 | 7,962 of 7,962 |
| `vote_drill.py` (secret ballots) | 35 | 15,101 | 21,408 of 21,408 |
| `lease_drill.py` (`AccountLeasing`) | 17 | 6,456 | 144,336 of 144,336 |
| `money_drill.py` with interest by the second | 11 | 10,069 | 116,689 of 116,689 |
| `fee_drill.py` (a vote on the fees) | 4 | 180 | 1,080 of 1,080 |
| `poor_drill.py` (at the edge of the reserve), on both rules | 8 | 12,973 | 7,578 of 7,578 |

With `MIX=<seed>` any of these drills sends some of its transactions another way: with a ticket, in a batch beside another, signed by a delegate, or with a sponsor
paying the fee. 56 of the runs (37,561 transactions) are of that kind. They found what no drill of one feature could: `DelegateSet` did not know the names of
AlphaNet's own types, and a batch refused loans and vaults, which `LendingProtocolV1_2` lets in (the mempool, the other way round, let a vault manager's in, which never may be).
Two more such crossings were found by looking for every field that only AlphaNet has in XRPLF's older code: an issuer cannot take back what was voted with, and a place for a token cannot be given up while it may hold something encrypted.

All recordings of these two days together, with the engine as it is now: 642 files, 428,931 of 428,933 transactions, 1,198,308 of 1,198,310 ledgers (the released 3.5.0's above included). The two are a contract's
transaction under its old id (see "Code") in two recordings made before the tool noted such ids.

## AlphaNet's own transactions

AlphaNet's public server keeps the whole state of its last day or so. Where one of its ledgers held transactions, we read the state before it and after it, and let the engine apply them (reading only, one question at a time):
**630 transactions of other people's, in 60 ledgers: all 60 the same to the byte.** They are 616 payments, 8 trust lines and 6 account settings. This is the first look at AlphaNet's own build, `c755b98`, and not at our merge of
its branches. For 71 more ledgers the server no longer had the state.
From 1:10 to 5:54 (New York) on 24 December we followed every ledger it closed: 5,271 in a row, 12 of the 60 among them, all the same.

## From the set alone

So far the exam gave the engine each ledger's transactions in the order they were applied. A validator is given only the set, and has to find the order, and which transactions wait for a second pass, by
itself. `alphanet_exam --from-sets` asks that too: the canonical order and the three passes that the live engine's shadow already uses (`native_order.rs`, `ledger/close.rs`), on AlphaNet's transactions.

- AlphaNet's own ledgers: 60 of 60, order and every result.
- The nine networks and `CO`: 981 of 981. The first time 980: what an escrow's or a contract's code refuses (`tecBYTECODE_REJECTED`) is claimed in the first pass, like four other results, and our list had only those four.
- 28 fresh runs over all ten drills, tickets, batches, delegates and sponsors mixed in: 11,807 of 11,807 ledgers with transactions.

The order is salted with the hash of the whole agreed set, and that set may hold a transaction that came to nothing and is in no ledger. The older recordings do not have that hash, so in 541 of their 229,590 ledgers
with transactions our order was another, and in one of the 263 we looked at also a result, which hung on it; `lone.py` now takes it from the server's log. In a network a validator knows it: it is what the validators agree on.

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

Each type is off (`temDISABLED`) where its amendment is not enabled, so a network without them is not touched.

After every transaction XRPLF's code checks what it left (its invariants), and where a check fails the transaction becomes `tecINVARIANT_FAILED`.
So when a transactor of theirs slips, the check decides what is in the ledger, and a server without that check has another ledger. It does happen: the
lab repo's `findings/2026-12-24-clawing-back-what-was-voted-with.md` is such a case. AlphaNet has 49 checks, and all are here now:

- the main network's 32, with what AlphaNet's build adds to them: XRP that lies in repos, coupon pools and options, what its pseudo-accounts may
  own, classes of debt, loans on collateral, sold loans, pools of ranges and bins, what may never change in its entries;
- the firewall's two (`tx/alphanet/firewall.rs`);
- fifteen for its own entries (`tx/alphanet/checks.rs`): offers with a condition, channels of tokens, repos, subscriptions, manifests,
  beneficiaries, tokens' own entries, coupons, published keys, proposals, futures, managed vaults, leases, interest by the second, ballots.

The fifteen, and what was added to the others last, have tests that give them something right and something wrong. None raised a false alarm in the recordings above.

What may not be paid, sent a check, a channel or an escrow because it is no person's account is now one rule in one place (`is_pseudo_root`),
with AlphaNet's five kinds beside the main network's three.

What looks like a mistake in XRPLF's options code (the lab repo's `findings/2026-12-23-options-settling.md`) is ported as it is: a ledger has to
come out as theirs.

## The released rules, read once more

On 24 December the main engine was read beside the source of XRPLF's released 3.5.0 and drilled against it, and about eighty rules of rare
transactions were put right there (`main`, findings 424 to 508). They are in this engine too, in the form AlphaNet's rules give them: who pays for
an entry, tokens in books and paths, what an account that is nobody's may be sent.

After it, every recording made so far, of AlphaNet's code and of the released 3.5.0: 2,510 files, 3,000,248 of 3,000,250 ledgers the same to the byte,
and AlphaNet's own ledgers as before. The two are from recordings that lack a transaction's id where code sent one. On a network without AlphaNet's
amendments the exam has to be run as the validator runs, with `XRPL_FLOW_ENGINE=port`; otherwise the older payment engine answers.

The last two of them (507 and 508) came from transactions changed as raw bytes: a server's JSON refuses some fields that its binary reader takes, so
ledgers made through JSON never show them.

The same was then done with AlphaNet's own types: a field changed, added (any that XRPLF's server lists for the type) or left out, signed again, alone or in
a Batch. 79 runs, 130,303 ledgers, 15,701 things changed, of which XRPLF's code put 5,776 into a ledger. Three things were wrong here, and are right now:

- a transaction refused with one of AlphaNet's own `tef`, `tem` or `ter` codes inside a Batch used up its number, as if a fee had been claimed (509);
- a pool with a token in it that has hardly more than 1e-81 left made an offer; what stays in a pool is an amount, and below that it is nothing (510);
- with `MPTokensV2` an offer whose price cannot be written does not rest, whether there is a token in it or not (511).

The exam also asks more: a ledger counts as wrong when one of its transactions, or a record, is not written back to its own bytes. All of them are.

## What is left

Five of the 141 types:

- `ContractClawback` and `ContractUserDelete`, which XRPLF's code refuses always, and `ConfidentialMPTMirrorUpdate` and `ConfidentialMPTHolderKeyUpdate`, which it refuses while
  `ConfidentialTransferLattice` is on, as on AlphaNet (new keys for the elliptic form; without the lattice their proofs are not checked yet, XRPLF's code says so);
- `PasskeyListSet`, on hold.

So of what AlphaNet takes today only the passkeys' list is missing.

The exam proves what its ledgers hold, not every branch of every type, and AlphaNet's build changes.
