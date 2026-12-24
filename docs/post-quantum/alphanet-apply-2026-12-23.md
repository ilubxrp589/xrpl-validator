# The engine applies AlphaNet's transactions to a ledger (from 2026-12-23)

Branch `pq/alphanet-apply`, on `pq/alphanet-own-rules`. Not on main, not in the live validator.

Until now our engine could check AlphaNet's transactions before a ledger, and apply only the types the main network has: 67 of the
141 types of AlphaNet's build `c755b98`. A validator must do both, and end each ledger with the same bytes as the others.

## The exam

Nine private networks of 23 December (three validators each, our own merge of XRPLF's public branches with AlphaNet's amendments, not
AlphaNet's build) held every one of AlphaNet's 49 newest types, twenty of them with eight kinds of key. The lab repo's `export_chain.py`
wrote their ledgers out: 912 ledgers, 2,802 transactions, in the ledgers' own bytes (`crates/xrpl-node/tests/vectors/alphanet_exam`).
A tenth file (`CO`, 69 ledgers, 284 transactions) holds what code may ask: see below.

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
| Swaps through those pools, in payments and offers | `flow/amm_curves.rs` | written; no ledger of the exam has one |
| Vaults on AlphaNet's terms: counted by their parts on a grid, classes of debt, windows with one price, fees (made, changed, paid into) | `vaults.rs` | 16 of 16 |
| Vault managers (6): mandate, cover, marks, trades, fees | `managers.rs` | 29 of 29 |
| Loans of a vault on the grid, and a loan sold to another vault's broker | `loan.rs`, `loans.rs` | 9 of 9 |
| Escrows of a pool's tokens, or of an issuer nobody can sign for (`fixTokenEscrowV1_1`) | `escrow.rs` | 1 of 1 |
| Escrows with code (`SmartEscrow`): made, finished by what the code says, its data kept though it refuses, cancelled | `escrow.rs`, `code.rs` | 9 of 9, and 208 in `CO` |
| Contracts (4 types): their source, payments that come with a call, what they keep for others, transactions they send | `contracts.rs`, `code.rs` | 21 of 21, and 36 in `CO` |
| Offers that are taken whole, by no less than a part, or not at entry (`OfferQualifiers`) | `offer.rs`, `flow/book_step.rs` | 10 of 10; none was taken from the book |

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
The exam proves what its ledgers hold, not every branch of every type. Not in it yet: a token channel's claim, a channel's new key, swaps through the new
pools, what a vault pays back and lends on its new terms, a conditional offer taken from the book, the types with confidential amounts, the firewall's, ballots, sponsorships, proposals; their networks have to be exported too.
