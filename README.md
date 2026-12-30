# XRPL Rust Validator

[![License: MIT + attribution](https://img.shields.io/badge/License-MIT%20%2B%20attribution-yellow.svg)](LICENSE)

An XRP Ledger validator written in Rust, with its own Rust transaction engine. On mainnet it fetches each ledger's
data from the network's peers, applies the transactions itself, and signs only a ledger hash it worked out itself.
Every ledger is checked against the network's state hash before it counts.

It was built with AI (Claude), and its rules were written by following XRPLF's own server,
[`xrpld`](https://github.com/XRPLF/rippled) (also called rippled). This README says what runs today, what doesn't yet,
and what it needs.

## Where it stands (30 December 2026)

**What runs on mainnet today:**

| Piece | State |
|---|---|
| Peer protocol, networking, consensus tracking | Rust |
| Ledger data | From mainnet peers since 28 October. Since 10 December no `xrpld` feeds it or stands beside it: that day it started from an empty disk with peers only |
| **Transaction application** | **Rust**: the engine in `crates/xrpl-ledger` has written the ledger state since 8 October |
| Transaction order, results and records | Its own since October, each compared with the network's. From the restart on 29 December to this writing: 4.2 million records, 0 different |
| **Signing** | Only a hash it computed itself, and only when the trusted validators' quorum named the same one. If it can't work a ledger out, that ledger goes unsigned |
| State check | A ledger whose state hash doesn't match the network's is rolled back and written from the network's data, and the miss is drilled to a fix |
| Safety checks | `xrpld`'s invariant checks, ported, run on every transaction. They report; they don't block |
| Amendment guard | Alarms if mainnet switches on a rule the engine has not built |
| Validator list and signatures | Verified against the publisher's key; an unverified list is refused. Every proposal and validation is checked |
| Storage | RocksDB (a C++ library, used through its Rust bindings) |
| `libxrpl` (`xrpld`'s C++ engine) | **Cross-check only**, version 3.5.0. It writes nothing, but the production build still links it |

**The 30-day test is done.** From 29 October to 27 November it signed 646,761 of 647,525 mainnet ledgers (99.88%), every
one with its own hash and none borrowed. [The report and the data](docs/reports/30-days-2026-11/README.md) are here, with
a script to recompute the totals.

**What is not done:**

- **A Rust-only build.** The live writer still only compiles together with `libxrpl` (Step 6 below).
- **An installer.** There is no package, no setup screen and no settings file yet.
- **Rules not ready here yet:** `Sponsor`, `DynamicMPT` and `ConfidentialTransfer` are not built, and the cross-chain bridge
  is built but not fully checked. None of them is on mainnet today. `SingleAssetVault` and `LendingProtocol` are built and waiting for the network.
- **An outside audit.** See [Security](#security).

## What it needs today

Measured on our own validator on 30 December. These are not the numbers we want, and bringing them down is the next job.

| | |
|---|---|
| Memory | 43 GB in use, so a 64 GB machine |
| Download | 27 Mbit/s on average, about 9 TB a month, with 124 peers |
| Processor | less than half of one core on average |
| System | Linux x86-64 |

A new validator's votes don't count until other operators put it on their trusted lists. Running one is a second opinion
for the network; it earns nothing.

## The road to independence

The plan is [`docs/INDEPENDENCE-PLAN.md`](docs/INDEPENDENCE-PLAN.md). The rule throughout: every new path ships switched
off, runs in shadow against mainnet's own answers, and is switched on only after a clean run.

| Step | What | Status |
|---|---|---|
| 1 | Amendment guard, signature enforcement, a validator list that fails closed | **Live** |
| 2 | Our own transaction records and transaction tree | **Live** |
| 3 | Our own order and results, fees burned, total XRP | **Live** |
| 4 | Ledger data from peers, not from a local `xrpld` | **Live** since 28 October |
| 5 | Signing our own hash | **Live** since 20 October, when it matches the trusted validators' |
| 6 | A Rust-only build, with `libxrpl` kept as a test oracle | Next |

## How it stays honest

- **Mainnet is the answer key.** Every ledger's state, and now every transaction's record, is compared with what
  the network produced. A mismatch is a *receipt*: it is drilled until the cause is found and fixed.
- **The findings log.** Each divergence from rippled gets an F-number, a fix and (usually) a byte-exact regression
  vector. It passed **F500** in December, most of the new ones found by reading the whole engine against rippled 3.5.0.
- **The differential probe** (`differential_probe`) replays real mainnet ledgers through the engine: results,
  state changes, our own transaction records (`DX_META`) and our own order and passes (`DX_PASSES`), each against
  mainnet's.
- **Crafted campaigns** on testnet and devnet cover what mainnet rarely exercises: multisign, AMM bid/vote, the
  OfferCreate flag matrix, MPT, NFT modify/cancel, Oracle, DID, credentials, LedgerStateFix, permission
  delegation, Batch.
- **One-day soaks.** Every deploy runs a full day before the next one, with the fixes shipped together, after the
  test gate and two replay windows of historical ledgers.

## Progress history

Every number is from the git history or the logged runs. Daily reports:
[xrpl-validator-reports](https://github.com/ilubxrp589/xrpl-validator-reports).

| Date (2026) | Milestone |
|---|---|
| Mar 21 | Project start |
| by Apr 1 | **28,500+ consecutive state-hash matches** against mainnet, zero mismatches |
| Apr 5 | libxrpl via FFI reaches 100% mainnet agreement as the apply path |
| Jul 24 → 30 | Native engine on fresh mainnet ledgers: **18.14 → 2.39 divergences per 1,000 transactions** |
| Aug 29 | The live shadow lands: every mainnet ledger applied natively and compared |
| Sep 14 | The structural port begins: rippled's Number/STAmount arithmetic and flow engine, function for function |
| Sep 20 → 21 | **First full 24-hour run with zero divergences**: 22,985 ledgers, 2.2M transactions |
| Sep 22 → 23 | Second full 24-hour run with zero divergences |
| Oct 8 | **The native engine becomes the production apply path**: it writes the validator's ledger state |
| Oct 9 → 10 | Batch goes live on mainnet and its first ledgers are drilled the same day (F417); fixBatchV1_2 is ported the night rippled 3.4.1's source is published |
| Oct 11 | Findings log reaches F420 (fixCleanup3_4_0, ahead of its activation) |
| Oct 12 → 13 | Step 1 goes live. Offline, the engine's own transaction records and transaction trees match mainnet byte for byte, and it rebuilds ledgers in rippled's order from the transaction set alone |
| Oct 20 | It signs only hashes it computed itself, with its own transaction order |
| Oct 28 | Ledger data comes from mainnet peers instead of a local `xrpld` |
| Nov 27 | **30 days in a row signing only its own hashes**: 646,761 signed, 0 borrowed. Nine engine bugs found and fixed on the way |
| Dec 4 → 5 | The rules of `xrpld` 3.5.0, checked against libxrpl 3.5.0 |
| Dec 10 | Start from an empty disk using peers only; no `xrpld` beside it since |
| Dec 24 | About 84 gaps against today's rules closed (F424 to F508) |
| Dec 29 | Two bugs in how a Batch's inner payments are recorded: the validator went quiet for 299 ledgers, signed none of them wrong, and was fixed the same night |

## Transaction coverage

`crates/xrpl-ledger` has native transactors for every transaction type in use on mainnet, each differential-tested
against rippled:

- **Payments**: transfer fees, trust-line limits, path and AMM strands (rippled's flow engine, ported)
- **DEX**: OfferCreate / OfferCancel, book crossing, quality gates, permissioned domains
- **AMM**: create, deposit, withdraw, bid, vote, delete, clawback
- **Checks**, **Escrow** (XRP and tokens), **Payment channels**, **Tickets**, **TrustSet**
- **NFTokens**: mint, burn, modify, offers, pages
- **Credentials**, **Oracles**, **DID**, **DepositPreauth**, **AccountSet / AccountDelete / SetRegularKey**,
  **SignerListSet** / multisign
- **MPT**, **Clawback**, **LedgerStateFix**, **permission delegation**, **Batch** (all four modes)
- **Vaults** and **lending**: built and compared with libxrpl; not switched on by the network yet
- **System transactions**: amendments, fees, the negative UNL

## Repository layout

```
crates/
  xrpl-ledger/   the engine: SHAMap, ledger types, transactors, the flow engine, transaction records,
                 canonical order and apply passes, close time
  xrpl-node/     peer protocol, sync, consensus tracking, the native writer and its shadows, RPC,
                 live_viewer, and the differential_probe / parity_probe harnesses
  xrpl-ffi/      the libxrpl FFI shim (optional `ffi` feature)
docs/            the independence plan and its tasks, design notes
ffi/             FFI architecture and state-marshalling specs
scripts/         fixture and answer-key fetchers, the regression corpus
tools/xrpl-watch the terminal dashboard, now its own repo: https://github.com/ilubxrp589/xrpl-watch
proto/           the peer protocol's message definitions, taken from rippled
```

## Building

This is **not a turnkey build yet**.

- **The engine and the libraries** build from a clean clone with `cargo +1.94.0 build --release -p xrpl-node`. The XRPL
  types, codec and signatures come from crates.io (`halcyon-xrpl-core`, from our
  [xrpl-sdk](https://github.com/ilubxrp589/xrpl-sdk)).
- **The validator as it runs on mainnet needs the `ffi` feature.** The live writer is built with it, and it links libxrpl
  (rippled 3.5.0) through the shim in `ffi/`, so a full C++ build of rippled comes first. See
  [`ffi/ARCHITECTURE.md`](ffi/ARCHITECTURE.md). Without the feature you get the engine, the libraries and their tests, not
  the production validator. Ending that is Step 6.
- **Running it needs more than the binary:** validator keys and their manifest, and its settings, which are environment
  variables today. No `xrpld` is needed.

The toolchain is Rust 1.94 (`cargo +1.94.0`), plus `libssl-dev pkg-config protobuf-compiler libclang-dev`.
`live_viewer` (in `crates/xrpl-node`) is the validator binary; it serves its API and dashboard on port 3777.

## Testing

```bash
# The engine and node suites (no libxrpl needed).
# A few tests reach testnet; to skip them, as the deploy gate does:
cargo test --workspace --exclude xrpl-ffi -- \
  --skip validate_10_consecutive_ledgers --skip verify_ledger_header_hash \
  --skip verify_payment_application_against_testnet --skip connect_to_testnet_peer \
  --skip validate_real_testnet_transaction --skip follow_consensus_10_ledgers
```

`differential_probe` (built with `--features ffi`) replays mainnet ledgers from fixtures that
`scripts/fetch_ledger_fixture.py` mints, and `scripts/corpus.sh` runs it across the regression corpus.

## Security

Validator identity is a keypair chain (seed → master key → ephemeral signing key → manifest → domain). **Never**
commit or log seed or private-key material; the seed file is `chmod 600` and never lives on network-accessible
storage.

**It has not been audited by a security company.** It has had two AI security reviews: one with the Fable 5 model in April
2026 (1 high-severity and 4 medium-severity findings) and a fresh one in June. The high-severity finding, a signing gate
that could silently stop the validator, was disarmed in June, and the June review's other findings were fixed the same week.
A new AI review comes before anyone else is asked to run it.

The validator list is verified against its publisher and fails closed, and the validator signs only a hash it computed
itself. Fixes ship before their line-level write-ups are published; specifics of anything still open are withheld.

## License

MIT, with an attribution requirement: if you use, copy or modify this code, credit James Turner with a link to
https://github.com/ilubxrp589/xrpl-validator. See [LICENSE](LICENSE).

**Built on XRPLF's work.** Parts of this repository are derived from [`xrpld` / rippled](https://github.com/XRPLF/rippled),
which is under the ISC license: the message definitions in `proto/` are taken from it, and much of the engine was written by
following its C++ code, in places function for function. The optional `ffi` feature links its library, `libxrpl`. Their
copyright notice and license are in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

This is an independent project. It is not affiliated with or endorsed by XRPLF or Ripple.

## Acknowledgements

The XRP Ledger, its rules and its reference server are the work of XRPLF, Ripple and the many contributors to rippled. This
project would not exist without their code to learn from and to be checked against.

The validator began with transaction application delegated to libxrpl, on the advice of a RippleX engineer
(Mayukha Vadari, `@msvadari`): XRPL's transaction semantics carry ~15 years of subtle evolution, and any
divergence is a silent consensus-failure risk. That advice shaped everything here. The native engine was never
trusted on its own word; it earned the production path by matching rippled and mainnet, byte for byte, ledger
after ledger.

## References

- [XRP Ledger docs](https://xrpl.org) · [rippled](https://github.com/XRPLF/rippled)
- [Binary codec](https://xrpl.org/serialization.html) · [Consensus](https://xrpl.org/consensus.html)
