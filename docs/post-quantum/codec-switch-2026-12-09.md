# The codec switch on the post-quantum branch: the SDK's own codec, one numbering per profile (branch `pq/algorithms`) — 2026-12-09

**Branch:** `pq/algorithms`, from `900ca9ef`. **Status:** a test branch: not merged, not deployed, not pushed (its
GitHub remote's push URL stays disabled; James pushes the engine himself). James asked for it on 2026-12-09: "use the
newer sdk reader". **Commits:** listed at the end. The lab's run: `privnet/codec-switch-drill-2026-12-09.md`
([ilubxrp589/xrpl-pq-lab](https://github.com/ilubxrp589/xrpl-pq-lab), local commit).

**Why.** The soak-findings job ([`soak-findings-2026-12-09.md`](soak-findings-2026-12-09.md) §4) assessed switching
this branch from the forked 0.1 codec to the SDK's 0.9 core and found 84 tests that passed before and failed after, in
seven groups, one of them writing wrong MPT amounts into ledger state silently. The production branch
(`codec/halcyon-0.9`, on `main`) has since made the same switch and fixed groups 1-5 and 7 in the engine. This job
ports those fixes here by content, from that branch's commits (that branch and `main`, 166 commits ahead of this
branch's base, are **not** merged: nothing of `main` reaches this public branch), and solves group 6, the one only this
branch has: **which numbering the engine reads a transaction with, per post-quantum profile.**

## Results at a glance

| | Result |
|---|---|
| Codec | `halcyon-xrpl-core` 0.9.1 (lib `xrpl_core`), and `halcyon-xrpl-falcon`/`halcyon-xrpl-uov`, from **one pinned commit of the SDK's `pq/algorithms`**: a git dependency on `github.com/ilubxrp589/xrpl-sdk`, `rev = "a5cd7d7…"` (pushed). It replaces the forked 0.1 codec at `../XRPL Rust SDK` and the sibling checkout `../wt-sdk-algos`: the build needs no SDK beside the repository |
| SDK changes it pins | `e2564dc` (PR #62 cherry-picked: `ConfidentialOutstandingAmount` base 10, as rippled 3.5.0) and `a5cd7d7` (the base-10 UInt64 list per numbering: AlphaNet's adds `VoteLockedAmount`) (§6) |
| Numbering per profile | without `pq` rippled 3.5.0's; profile `Quantum` the develop definitions; profile `AlphaNet` AlphaNet's own `server_definitions`, unbound from network 24100; or a network's own `server_definitions` (§4) |
| The seven groups | all fixed in the engine, none by weakening a test (§3) |
| Findings 2 and 3 | **now agree**: `IssuerEncryptionKey` (Blob 35) and `VaultCreate`'s `VaultKind`, `SubscriptionDate` (UInt32 75), `RedemptionDate` read and judged as xrpld judges them, on AlphaNet's real transactions and in the drill (§5) |
| Suites, `--features pq` | **2,030 passed / 502 failed → 2,548 / 0** (7 ignored both); `default`: **1,914 / 502 → 2,428 / 0** (6 ignored); `xrpl-ledger`: **796 / 5 → 802 / 2** (the two: tests that read public Testnet; one passed at the base's run time and fails the same way on both trees on the same ledgers, §7). The 502 were the five snapshot targets (`campaign27` 141, `campaign28` 278, `vault` 52, `loan_broker` 16, `loan` 15), the same set at `900ca9ef`: **all 502 pass** with the SDK's codec. No test that passed before fails after, but for that live-Testnet one (three renamed to their new claims) (§7) |
| `pq_alphanet_mempool` | 7 of 7; **every judged vector agrees with AlphaNet: 144 of 194** (AUF's types; 111 judged before the switch), the 50 of AlphaNet's other branches refused for their type (§5) |
| Drill | the soak-findings drill again with the switched engine reading each node's own numbering: on three validators of AlphaNet's code (AUF) 27 rows compared, on a standalone `xrplf/quantum` node 11: **38 of 38 agree, 0 documented** (the morning: 23 of 25, 2 documented), 40 of 40 as written before the run (§8) |

## 1. What changed

Seven commits on `900ca9ef` (the end of this file). In files:

- **The dependency** (`Cargo.toml`): the three SDK crates from one commit, `rev` pinned; Cargo.lock (not tracked)
  records it again. The test runs here started from `900ca9ef`'s lock, so cargo resolved only what the switch needs.
- **The API port** (§2), as production's: `encode_transaction_json` without its flag, the tests' signing data, `Seed`
  and `Keypair` accessors, the node's signatures on the curve functions, the definitions from the crate; and here the
  tests' secrets (`derive_keypair` gives a `Zeroizing` secret) where they are kept in a `Vec`.
- **Production's regression fixes**, by content: `ledger/canon.rs` (UInt64 fields pass through),
  `bin/differential_probe.rs`, `tx/credential.rs` (no `Accepted` key), `peer_source.rs` (`TransactionResult` by name).
- **The numbering** (§4): `src/numbering.rs` (new), `mempool/validate.rs` (the unknown-field rule and the decode),
  `bin/live_viewer.rs` (the feed's type name), `examples/pq_mempool_check.rs` (`--definitions server|<file>`).
- **Tests** (§7): `tests/pq_numbering.rs` (new) with AUF's own `server_definitions` as a vector;
  `tests/pq_alphanet_mempool.rs`, `tests/pq_uov.rs`, `tests/mempool_checks.rs` (AlphaNet's numbering for AlphaNet's
  transactions; group 7); production's `tests/codec_corpus.rs`, `tests/node_signatures.rs` and its mempool checks
  (as `tests/mempool_codec.rs`).

No engine rule, transactor or consensus code changed.

## 2. The API port

The 0.9 core's API differs from the 0.1 codec's in five places the engine uses (production's
`docs/CODEC-HALCYON-0.9.md` §2 on `codec/halcyon-0.9` has the same table):

| 0.1 | 0.9 | Here |
|---|---|---|
| `encode_transaction_json(json, for_signing)` | `encode_transaction_json(json)`; `encode_for_signing(json)` returns `STX\0` and the signed fields | every `false` call, mechanical; the three `true` calls were the tests' signing data (the mempool builds its own from the bytes since `d7286d7e`), which now take the fields after `STX\0` |
| `derive_keypair` → `(Vec<u8>, Vec<u8>)` | the secret is `Zeroizing<Vec<u8>>` | the tests keep it as a `Vec` (`.to_vec()`); deref coercion covers the rest |
| `Seed { bytes, key_type }` | `Seed::from_bytes`, `as_bytes()` | `peer/identity.rs`, `paths.rs`, a test |
| `Keypair` fields | accessors | `peer/identity.rs` |
| `Keypair::sign(message)` (secp256k1: the message **as the digest**) | `sign_message` hashes a secp256k1 message itself | `NodeIdentity::sign`/`verify` call `secp256k1::{sign, verify}` on a `&[u8; 32]` digest, `master_sign` `ed25519::sign`: the same bytes as before (§7, `node_signatures`) |

## 3. The seven groups of the attempt, and their fixes

| # | Group (tests at the attempt) | Fix | Where |
|---|---|---|---|
| 1 | `canon_for_encode` wrote the base-10 MPT amounts as hex; 0.9 reads them base 10: errors, and **other numbers written silently** (45) | `canon_for_encode` leaves UInt64 fields alone (engine JSON spells them as rippled does); `differential_probe` calls the shared function. `canon::uint64_tests` checks every UInt64 field, all five `kSmdBaseTen` ones base 10 (here `ConfidentialOutstandingAmount` too: the pinned SDK has PR #62, so production's `CODEC_READS_HEX` pin is empty here) | production `cd2385b` |
| 2 | the engine's Credential JSON carried `Accepted`, no field; 0.9 refuses a name that is no field (8) | no `Accepted` key; the flag records it | production `acb1f23` |
| 3 | a ledger record's `TransactionResult` decoded by name (5) | `peer_source::assemble` takes the name | production `aa7e1d5` |
| 4 | `secp256k1::sign` refuses a digest that is not 32 bytes (1) | the digest is a `[u8; 32]` | the API port (§2) |
| 5 | the signing data prefixed twice (13) | the tests' helpers take the fields after `STX\0` | the API port (§2) |
| 6 | **numbering by profile** (11 with `pq`, 1 without) | §4 | this job |
| 7 | a test pinned the old codec (it could not write `MaximumAmount` back) (1) | it pins the new one: the codec writes it back as signed | `mempool_checks` |

Production's fourth fix (`0e7b747`, a `tefTOO_BIG` fixture with a VL longer than rippled can write) has no counterpart
here: that test is `main`'s.

## 4. The numbering, per profile (group 6)

xrpld compiles its numbering into the build (`sfields.macro`, `transactions.macro`, …), so a network's numbering is
its build's, whatever its network ID says. The SDK carries numberings as `Definitions` and refuses to write a
transaction with the wrong one. `src/numbering.rs` gives the engine the one its network runs:

| Build | `numbering::active()` |
|---|---|
| without `pq` (rippled 3.5.0, mainnet's rules) | `rippled()`: the SDK's develop definitions **less** the items of `xrplf/quantum` they add (`PQKeySet`, `SetManifest`; the `Manifest` and `PQPublicKey` entries; seven fields; six results). What remains is item for item the `server_definitions` of the SDK's released 0.9.1 (rippled 3.5.0's), which production builds with. So the build without `pq` reads exactly rippled 3.5.0's fields and refuses the post-quantum ones as unknown, as before the switch |
| `pq`, profile `Quantum` (`xrplf/quantum` @683bd971f0) | `Definitions::develop()`: rippled 3.5.0's and `PQKeySet` 96, `PQPublicKey` VL 52, … |
| `pq`, profile `AlphaNet` (AlphaNet's code) | `numbering::alphanet()`: AlphaNet's own `server_definitions` as the SDK bundles it (hash `3E5A4A09…8E2B`), read with `from_server_definitions` so it is checked against its hash and **not bound to network 24100** (the SDK's `Definitions::alphanet()` is, and our private networks of AlphaNet's code run 24199) |
| any, when told | the network's own `server_definitions` answer, hash-checked: `numbering::set`, `XRPL_DEFINITIONS=<file>`, or `pq_mempool_check --definitions server` (read from the node it checks against) |

**Why the last row.** AlphaNet runs a composed build (`3.5.0-alphanet.3+3d9b1ab`: develop and 25 feature branches,
one of them `xrplf/alphanet-uov-falcon` @8b755aec22, "AUF", the rules this profile follows). A private network of AUF
alone numbers every item it has as AlphaNet does, but has **241 fields and 58 transaction types fewer**
(`tests/pq_numbering.rs`, against AUF's own `server_definitions`, saved from a standalone xrpld of 8b755aec22: hash
`9A4F67BD…6C17`, 362 fields against AlphaNet's 603, every shared item at the same number). With AlphaNet's numbering the
engine would read, on such a network, a field AUF refuses as unknown (`VoteLockedAmount`, UInt64 253, of AlphaNet's
other branches); with AUF's own it refuses it as AUF does (the test, and drill row X1).

**What reads with it.** The mempool (`mempool/validate.rs`): a field the numbering does not hold, at any depth, refuses
the transaction first, as xrpld's `STObject::set` throws "Unknown field" (`invalidTransaction: Unknown field (type T,
field F)`); the profile's post-quantum fields are in its numbering, so the separate list of them is gone. Then the codec
decodes with the same numbering. `live_viewer`'s feed names a transaction's type with it. The ledger engine
(`xrpl-ledger`, the state's objects) keeps the codec's default, the develop definitions, which hold every rippled 3.5.0
item at its number (a mainnet object never holds a post-quantum one).

**Another network's transaction.** The SDK refuses to read a transaction whose `NetworkID` names a network of another
numbering (AlphaNet's 24100 under any numbering but AlphaNet's): a guard for its users against writing with the wrong
numbers. xrpld has no such guard: it reads the bytes with its own numbering and refuses another network's transaction
later, in `preflight0` (`telWRONG_NETWORK`, or `telNETWORK_ID_MAKES_TX_NON_CANONICAL` at or below 1024), and so does the
mempool. `numbering::decode` therefore sets the top-level `NetworkID` aside when the codec gives that refusal, decodes
the rest with the same numbering and puts it back: the codec's own JSON (a unit test checks it equals what AlphaNet's
numbering decodes). Without it, the build without `pq` answered such a transaction "decode failed" where xrpld answers
`telWRONG_NETWORK` (`mempool_checks`' preflight test, and `pq_drop_or_log`, were the attempt's two cases).

## 5. Findings 2 and 3: read as xrpld reads them

| Finding | xrpld (AlphaNet, AUF, xrplf/quantum) | `900ca9ef` | Now |
|---|---|---|---|
| 2: `MPTokenIssuanceSet` with `IssuerEncryptionKey` (Blob 35) | applied | `Invalid` "Unknown field (type 7, field 35)": documented difference | **`Valid`**; forged: "signature verification failed", as xrpld refuses it |
| 3: `VaultCreate` with `VaultKind`, `SubscriptionDate`, `RedemptionDate` | applied | `Invalid` "Unknown field (type 2, field 75)": documented | **`Valid`**; forged: refused for the signature |

Both are rippled 3.5.0's fields, in every numbering above. On AlphaNet's real transactions (`pq_alphanet_mempool`, the
soak's vectors, each judged against the state AlphaNet's RPC served for it): the five `MPTokenIssuanceSet`s and five
`VaultCreate`s are read, `Valid` as AlphaNet applied them, written back byte for byte by the codec, and a flipped
signature byte is a forgery. The whole set: **144 of 194 vectors are of AUF's types and every one is judged as AlphaNet
judged it** (`Valid` exactly when it applied; before the switch 111 were judged, the other 83 carrying a field or a
type the old codec did not know); the 50 of AlphaNet's other branches are read (AlphaNet's numbering names each type) and refused for
their type, as an xrpld of AUF refuses them. The verdicts changed since the soak on purpose, named and counted by the
test: 12 `b9da35c1` (a type the branch does not have), 10 finding 1, 1 finding 4, **32 read and `Valid`** (findings 2
and 3, and every other field the old codec did not know on AUF's types: `MPTokenSchema`, `Sponsor`, `Gas`, `Bytecode`,
`CurveType`, the `ConfidentialMPT*` fields, …), **38 read and then refused for their type**; 93 as before. No vector is
refused as an unknown field now.

(Since 2026-12-23 the engine judges the 45 transactions of types the branch does not have as well, each as AlphaNet did:
`second-signer-2026-12-23.md`.)

## 6. The SDK: two changes, pushed to its `pq/algorithms`

- **`e2564dc`**: PR #62 (`5d40ef1`, on the SDK's `main`) cherry-picked: `ConfidentialOutstandingAmount` (UInt64 32) is
  base 10, as rippled 3.5.0 flags it `kSmdBaseTen` (`sfields.macro:165`) and renders and parses it (`STInteger.cpp:212`,
  `STParsedJSON.cpp:481`). Production found it and pinned the released 0.9.1's hex reading in a test; here the pinned
  SDK has the fix, so the test checks all five base 10.
- **`a5cd7d7`**: the base-10 list belongs to the numbering. AUF @8b755aec22 flags exactly rippled 3.5.0's five
  (`sfields.macro:155-163`); **AlphaNet's composed build flags one more**, `VoteLockedAmount` (UInt64 253,
  `sfields.macro:501` at the `alphanet` compose `f55c277147`, whose tree is `3d9b1ab`'s); its other UInt64 fields
  (`BallotWeight`, `Strike`, `Shares`, the liquidity ones) are hex. The SDK's AlphaNet definitions hold it, so they read
  and write it base 10 now; the develop ones do not hold the field at all. `Definitions::uint64_base_ten()` says which.
- Tested on the build machine: the SDK's whole matrix (fmt, clippy ×8, tests ×6, no_std, docs ×6, packaging) 34 of 34,
  every test that passed before passing (3 new in each test step); its end-to-end `pq_xrpld.rs` (12 tests) against
  standalone xrpld of AUF (network 24100) and of `xrplf/quantum` @ab285170bf (1025, and 0 with the lending amendments):
  12 of 12 each.
- Not handled (outside this change): AlphaNet's build also reads `kSmdBaseTen` for a UInt64 inside its `Data` type
  (`STData.cpp:637` at the compose), a type the SDK does not have.

## 7. Tests: before and after

Every build and test ran on the build machine (not on the workstation), from copies checked against the commits (the
base: `git archive 900ca9ef`, with the sibling SDK copies and the lock its earlier runs used; the branch: the worktree's
files), each cargo command under the shared build lock and the disk and RAM guard, `cargo 1.96.0` (the machine's
default, as `900ca9ef`'s runs), no debug info, no incremental cache. The "before" is this session's run of `900ca9ef`:
it reproduced the soak-findings job's numbers exactly.

| Run | `900ca9ef` (the forked 0.1 codec) | This branch (the SDK's codec) |
|---|---|---|
| `cargo test -p xrpl-node --features pq --lib --bins --tests` | 2,030 passed, **502 failed**, 7 ignored | **2,548 passed, 0 failed**, 7 ignored (2,546 before §10's two RPC tests) |
| `cargo test -p xrpl-node --lib --bins --tests` | 1,914 passed, **502 failed**, 6 ignored | **2,428 passed, 0 failed**, 6 ignored (2,427 before §10) |
| the 502 | `campaign27_vector` 141, `campaign28_vector` 278, `vault_vector` 52, `loan_broker_vector` 16, `loan_vector` 15 | all pass |
| `cargo test -p xrpl-ledger --lib --tests` | 796 passed, 5 failed (4 `vault_devnet_round_trip_tests`: "needs the SDK codec of branch validator-k256-vault"; 1 `apply_verify` against public Testnet) | 802 passed, 2 failed: the same `apply_verify`, and `validate_consecutive`, which reads the newest Testnet ledgers at run time (below) |
| `pq_peer_listen` example tests | 2 | 2 |
| the drill's two example binaries | — | the final run's build of this tree: the same sha256 as the drill's (`6dd23b33…`, `13b3df9b…`) |
| warnings (both builds) | 121 | 121, at the same places |

Per test (every test name of both runs compared): **no test that passed at `900ca9ef` fails now**. Three of
`pq_alphanet_mempool` were renamed for their new claims (`finding_2_…_is_read_as_alphanet_reads_it`,
`finding_3_…_are_read`, `types_the_branch_does_not_have_…`). New: `numbering` 3 unit tests, `pq_numbering` 3,
`codec_corpus` 2, `node_signatures` 1, `mempool_codec` 5 (both builds: 11 without `pq`, 14 with, and the 3 renamed);
and §10's `mempool_codec::submit_answers_a_bad_signature_as_xrpld` (both builds) and
`mempool_pq::submit_answers_a_bad_post_quantum_signature_as_xrpld`.

- **`codec_corpus`** (production's): **121,594 recorded objects** of this branch's vectors (2,079 of them MPT issuances
  and holdings) decode, are re-spelled and encode back to their own bytes, 0 do not; **1,528 mainnet transaction blobs
  and 1,706 vector transactions** with their signatures: the codec writes the network's bytes (the recorded IDs), the
  mempool finds each `Valid` (none over its fee cap, none held). The same numbers as production's run.
- **`validate_consecutive`** (`xrpl-ledger`) applies the newest ten ledgers of public Testnet: it passed in the base run
  and failed in the final one, on a Testnet ledger (352161) where the engine answers `temMALFORMED` to a transaction
  Testnet applied (12 drops of fee). Run again on both trees with the same ten ledgers (a copy of the test with its
  start pinned, not committed): **the same failure, the same numbers, at `900ca9ef` and here**: a gap of the engine's
  transactors, not of the codec. Production's gate runs these network tests as informational, outside the suites.
- **`node_signatures`**: the 21 values (three seeds: node and master keys, three signatures, the master's signature,
  the manifest) are production's, captured from `faffe5e`; this session captured them again from `900ca9ef` (a copy of
  production's capture test in the base tree): **21 of 21 identical**. secp256k1 (RFC 6979) and Ed25519 are
  deterministic: nothing a peer or a validator list sees changed.
- **The mempool tests**, targeted (`--test-threads 1`, final run): `pq_alphanet_mempool` 7, `mempool_pq` 5,
  `mempool_checks` 10, `mempool_codec` 5, `pq_numbering` 3, `pq_uov` 10, `codec_corpus` 2, `node_signatures` 1 with
  `pq`; without it `mempool_checks` 10, `mempool_codec` 5, `codec_corpus` 2, `node_signatures` 1, `pq_drop_or_log` 6
  (after §10: `mempool_codec` 6 and `mempool_pq` 6, all passing):
  all pass.

## 8. The drill

Lab write-up: `privnet/codec-switch-drill-2026-12-09.md` (driver `codec_switch_drill.py`, network `codec-switch.sh`, the
records, and the 40 transactions in its tx-log, each with its screenshot; lab commit `639730b`, local). The engine:
`examples/pq_mempool_check.rs` of this branch's code (`fa8859dd`), debug, feature `pq`, sha256 `6dd23b33d948d2f3…`
(the final run's build of the same tree gives the same binary), with **`--definitions server`**: it read each node's
own `server_definitions` at start (AUF `9A4F67BD…6C17`; `xrplf/quantum` 683bd97 `E5323B1E…1A71`). Every expected
result, xrpld's and the engine's, was written in the driver before the run.

| Phase | Network | Rows | Compared | Agree | Documented | Mismatch |
|---|---|---|---|---|---|---|
| auf | three validators of AUF @8b755aec22, network 24199, 127.0.0.1 only; MPTokensV1, SingleAssetVault, LendingProtocol, LendingProtocolV1_1, ConfidentialTransfer and the post-quantum amendments in genesis | 29 | 27 | **27** | 0 | 0 |
| quantum | one standalone xrpld of `xrplf/quantum` @683bd971f0, network 24199, `ledger_accept` every second; Quantum and the same five | 11 | 11 | **11** | 0 | 0 |

- **Findings 2 and 3 agree** (F1, V1; QF1, QV1 on the other profile): applied by xrpld, `Valid`. Their forgeries (F2,
  V3) are refused by both for the signature; in the morning the engine refused the field first.
- **A field of AlphaNet's other branches** (X1, X2): a `Payment` carrying `VoteLockedAmount` (UInt64 253), signed with
  AlphaNet's numbering, refused by AUF's xrpld as an unknown field and by the engine, reading AUF's own numbering, as
  "Unknown field (type 3, field 253)", forged or not.
- **The other profile**: secp256k1 controls, an ML-DSA-44 `MaximumAmount` and its forgery, an ML-DSA-44 `PQKeySet` (96)
  at 1,324 drops and a payment by its F1 reference: all agree; an AlphaNet-numbered `PQKeySet` (242) is unreadable for
  both ("Unknown field (type 7, field 246)" from the engine, `invalidTransaction` from xrpld).
- Finding 1 (every key type) and finding 4 (the `Batch` with an inner UOV `PQKeySet`, its floor and every wrong inner
  proof) as in the morning.

## 9. Open items

- **The ledger engine on AlphaNet's numbering.** Only the mempool and the feed read with the profile's numbering; the
  ledger engine keeps the develop definitions. On AlphaNet a ledger object of AlphaNet's other branches would not
  decode there. The engine follows mainnet's state only; nothing on this branch applies AlphaNet's ledgers.
- **AlphaNet's numbering on a private AUF network**: the bundled AlphaNet numbering knows 241 fields AUF does not;
  give such a node its own `server_definitions` (`XRPL_DEFINITIONS`, `--definitions server`), as the drill does.
- **RPC `submit`'s other refusals**: a refusal the mempool names with xrpld's code (`temDISABLED: …`, `tefPAST_SEQ: …`)
  is answered with that code, as before; a multi-signer's, a counterparty's or a batch signer's bad signature ("Invalid
  signature on account …") and the amendment gates are still answered `temMALFORMED`, where xrpld answers
  `invalidTransaction`, "fails local checks: …" (§10 aligned the transaction's own signature and the unknown field, as
  production did).
- **`fitsTemplate`** is still not run: a field of the numbering on a transaction type whose template lacks it is read
  and its signature checked (xrpld refuses it later, in its template check).

## 10. RPC `submit`: a bad signature answered as xrpld answers it (production's `7c1319a`, ported afterwards)

Production's branch followed its switch with `7c1319a`: xrpld's `submit` runs `checkValidity` before anything else and
answers a transaction whose own signature fails, or whose key is of no type it knows (`STTx::checkSign`:
`singleSignHelper`, and `verifyAnyKey` for an account reference; rippled 3.5.0, AUF and `xrplf/quantum` alike), with

```json
{"error": "invalidTransaction", "error_exception": "fails local checks: Invalid signature.", "error_message": null,
 "request": {"command": "submit", "tx_blob": "…"}, "status": "error"}
```

and no `error_code`, where the engine answered `temMALFORMED`. Ported by content (commit `2933cdff`): the mempool's
reason is a constant, `mempool::BAD_SIGNATURE`, for the single signature of every key type and a `PQKeySet`'s own;
`rpc::handlers` answers it with that object, and the unknown field (`"Unknown field (type T, field F)"`) and a
`SetManifest` envelope the mempool cannot take yet ("fails local checks: …") with the same shape (both had a shorter
one). xrpld answers a second submission of the same ID "Transaction has bad signature." (its HashRouter); the engine
keeps no verdict cache and repeats the first answer.

Tests: production's (`mempool_codec`, both builds: a flipped signature byte with secp256k1 and Ed25519, twice each, a
flipped signed field, a 33-byte key of no type; a genuine transaction still `tesSUCCESS`; the unknown-field answer
whole) and the post-quantum key types (`mempool_pq`, under both profiles, with the state the references resolve in):

| Profile | Genuine, then one signature byte flipped |
|---|---|
| AlphaNet | ML-DSA-44 (raw key), Falcon-512, a UOV `F1` reference: `tesSUCCESS`, then xrpld's refusal, twice |
| Quantum | ML-DSA-44 (raw key), Falcon-512, an ML-DSA-44 `F1` reference: the same |
| Quantum | a UOV `F1` reference: no key of that numbering at its keylet (space 'k'; AlphaNet's UOV entry is in '8'): **held `terNO_PQ_KEY` (−80)**, genuine or forged, as `xrplf/quantum` holds it; not a bad signature |

Run on the build machine with the rest (`cargo test -p xrpl-node --features pq`: **2,548 passed, 0 failed**, the two new
tests the only difference from §7's run; default **2,428 / 0**; warnings 121 both; the mempool and RPC targets, with
`--test-threads 1`: `mempool_checks` 10, `mempool_codec` 6, `mempool_pq` 6, `pq_alphanet_mempool` 7, `pq_numbering` 3,
`pq_uov` 10 with `pq`, `mempool_checks` 10 and `mempool_codec` 6 without: all pass). The drill (§8) ran before this
change; its mempool verdicts are the same (the change is in RPC's answer only).

## Commits

On `900ca9ef`, in order:

| Commit | |
|---|---|
| `98a91f38` | codec: build on the SDK's own core, halcyon-xrpl-core 0.9.1 of its pq/algorithms branch, pinned by commit, not the forked path codec |
| `26e15636` | canon: UInt64 fields pass through as rippled spells them (production `cd2385b`) |
| `7eb2cb48` | credential: no JSON-only Accepted key on a Credential (production `acb1f23`) |
| `990e907f` | peer_source: a ledger record's TransactionResult by name (production `aa7e1d5`) |
| `77d658c5` | numbering: the engine reads a transaction with its network's numbering, one per post-quantum profile |
| `fa8859dd` | tests: every recorded object and transaction through the SDK's codec; the node's signatures; production's mempool checks |
| `95741d2a` | docs(pq): the codec switch, and the link from the soak-findings log |
| `2933cdff` | rpc: submit answers a signature that does not verify, of any key type, as xrpld does (production `7c1319a`, §10) |
| (this file's update) | docs(pq): §10 |

The commits are in the order production's are; only the final tree was built and run (checked file by file against
the commit before the run), not each commit on its own.
