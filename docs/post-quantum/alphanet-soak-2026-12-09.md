# XRPLF's AlphaNet for eight hours, and its real transactions through the mempool (branch `pq/alphanet-live`) — 2026-12-09

**Branch:** `pq/alphanet-live`, from `pq/algorithms` @`38bb3f31`. **Feature:** `pq`. **Status:** a test branch: not merged, not deployed, not pushed. **No engine code changed**: one example grew options, and a test file with its vectors and this log were added, so the branch merges cleanly beside the mempool work on `pq/algorithms`. The lab's write-up, with every number, is `alphanet/soak-2026-12-09.md` (in [ilubxrp589/xrpl-pq-lab](https://github.com/ilubxrp589/xrpl-pq-lab), local commit).

`alphanet-live-2026-12-08.md` had the engine listen to XRPLF's public AlphaNet (network 24100) for 45 minutes: 10,798 Falcon-512 messages, all `Valid`; 883 of 883 ledgers the engine's own tally validated agreed with AlphaNet's RPC; 1,482 relayed transactions arrived and were not checked. This log covers what James asked for next, listen-only as before: **a long soak** of the same consensus check, and **AlphaNet's real transactions through the engine's mempool**, each held against what AlphaNet actually did with it.

## 1. What ran

### The soak: `examples/pq_peer_listen.rs`, eight hours on one connection

The same listener, the same handshake (`Crawl: private`, a throwaway secp256k1 identity), the same AlphaNet profile, amendments and pinned list as on 12-08. New options, for a run of hours (the header of the example lists them):

| Option | What |
|---|---|
| `--tx-out FILE` | every distinct relayed transaction (`TMTransaction`, `TMTransactions`), one JSON line each as it arrives: its hash, bytes, arrival time, and the newest ledger the engine's tally had validated then (the state the engine holds at that moment). Repeats are counted, not written |
| `--events-out FILE` | one JSON line per event: each connection and its end, each ledger the tally saw reach quorum (hash, count), each distinct validation (ledger, validator, outcome), a second hash for a ledger, the first message from a key the list does not name, the first of each other message type, every `TMManifests` (by key algorithms, sequence, listed or not, verdict) and every list message |
| `--progress-out FILE`, `--progress-every S` | the counts so far, rewritten every minute |
| `--reconnect-max-wait S`, `--reconnects-per-hour N` | polite reconnects: the wait doubles after a short-lived connection or a failed handshake (60 s up to 15 min), at most 3 in any hour, at most 12 in all |
| `--apply-lists on` | a list message from the peer that verifies under the pinned publisher and carries a higher sequence replaces the trusted validators, as xrpld takes a publisher's newer list (for a redeploy with new keys) |
| (always) | distinct messages are remembered by a 64-bit digest, not their bytes, so memory stays flat over hours |

Nothing in the listener sends anything new: the options only record.

### Every ten minutes: the lab's `alphanet/soak_check.py`

All RPC requests go through one local proxy (`rpc_proxy.py`, 127.0.0.1): one request at a time, **at least 2 s apart** (never more than 0.5 a second), retried slowly, with answers that cannot change (an entry or header of a numbered validated ledger, a validated `tx`) served from its cache. A pass:
1. reads the status feed (`last_deploy`, generation, validator keys, amendments, each node's state), `server_info`, and in the newest validated ledger B its `Amendments` object and its skip list (`LedgerHashes`: the 256 hashes before B);
2. holds every ledger the engine's tally saw reach quorum since the last pass against the skip list (an older skip list when needed), and three of them, at random, also against `ledger` by index (the same hash, `validated: true`);
3. classifies each new relayed transaction with **AlphaNet's own definitions** (`server_definitions`): its type, every field, the algorithm of every signing key, and whether the engine's codec knows the type and every field;
4. judges each one with the engine's mempool, `examples/pq_mempool_check.rs` **unchanged** (`mempool::validate_transaction`, the function `live_viewer` and the RPC `submit` call), against AlphaNet's state in the ledger the engine's tally had validated when the transaction arrived;
5. looks up what AlphaNet did with the sampled ones once their `LastLedgerSequence` has passed: `tx` by hash (applied, with its result), else the account's own transactions over the same ledgers (`account_tx`; AlphaNet's `tx` never says `searched_all`, even inside its complete ledgers), so "never validated" is a positive answer, not a missing one.

The sample: every post-quantum-signed transaction and every `PQKeySet` / `SetManifest`; every transaction of a type the engine knows that it did not call `Valid`; every known type carrying fields the codec does not know; of the rest, by the first 32 bits of the hash, 25 % of the known types the engine called `Valid` and 10 % of the types it does not know.

**The `Amendments` object of ledger N** is served from a copy read in a later ledger B only when that copy's `PreviousTxnLgrSeq` is at or below N: it has not changed since (`fixPreviousTxnID` threads it), so it is the object of ledger N. Every other entry is read in its own ledger.

### A supplement: AlphaNet's history, replayed (`alphanet/replay.py`)

Live traffic on AlphaNet comes in bursts. The burst during the 12-08 run (the 1,482 relayed transactions) was still in AlphaNet's RPC history (about 15,000 ledgers), so the whole burst was replayed: every ledger read once (`ledger`, transactions expanded, binary), every transaction classified and judged by the same mempool check against **the ledger before the one that holds it** (the newest validated state an engine could hold when it was submitted), and held against the result its ledger records. A replay sees only applied transactions; the refused and expired ones are the live soak's. The lab's own drill of 12-08 (ledgers 948650-949120, our post-quantum transactions) was replayed the same way. A scan of every 40th ledger of the history (`alphanet/history_scan.py`) found the burst's edges, and two earlier bursts (12:38-13:45, 14:44-15:51), not replayed: one whole burst gave enough to judge, and the requests were kept for the soak.

## 2. Results

### The soak: consensus

| | |
|---|---|
| Run | **2026-12-09 01:10-09:10 UTC, 28,800 s, one connection, never dropped**: no reconnect was needed, no handshake failed. AlphaNet's hub `alphanet.rpc.xrplf.org:51245`, build `3.5.0-alphanet.3+3d9b1ab` throughout |
| Messages | **114,383 proposals and validations, all from the six listed validators, all `Valid`**: 57,437 distinct proposals (9,531-9,652 per validator), 56,946 distinct validations (**9,491 per validator**). None `Invalid`, none `Unsupported`, none from any other key. The live forgeries of each run (a flipped signature byte, the compressed form: `Invalid`; with QuantumFalcon off, or only Quantum on: `Unsupported`) as on 12-08 |
| The engine's tally | quorum 5 of 6: **9,491 ledgers (955273-964763), all 9,491 reached quorum**; the 9,489 between the run's edges each with all six validators; no ledger missing; no ledger with a second hash; no validator late by more than 10 s; the longest wait between two ledgers reaching quorum 5.4 s |
| **Against AlphaNet's RPC** | **9,491 of 9,491 agree** with AlphaNet's skip lists (every ledger the engine validated, in 47 ten-minute passes), and 141 picked at random agree with `ledger` by index too (`validated: true`). 0 differ, 0 unanswered |
| Watched, unchanged | the status feed at each of 47 passes: `last_deploy` 2026-12-07 06:44:25Z (`3d9b1abff8`), the six validators' Falcon keys, all six `proposing` and the hub `full`; the 76 enabled amendments; the list (sequence 1796668356, one list message, no newer one, so `--apply-lists` had nothing to do); the hub's one `TMManifests` (the same 36 manifests as 12-08, all verified) |
| Also received | 677 relayed transactions (no repeat); 6,928 `GetLedger` and 722 `GetObjects` requests from the hub (unanswered, the link held); 18,983 `StatusChange`, 190 `Endpoints`, 180 `HaveTransactionSet` |

**No redeploy, key change, amendment change or new algorithm happened during the run**, so the engine's handling of one (the newer list applied, rotations through the manifest cache) was not exercised live; the listener recorded none.

### The transactions

Each transaction falls in one of two groups before any comparison:
- **judged**: a type the engine's codec knows (or `PQKeySet` / `SetManifest`, which the mempool reads from their bytes on AlphaNet's numbers), with no field the codec does not know (`PQPublicKey`, `PQKeySignature` and the other post-quantum fields count as known: the engine reads them itself);
- **not judged**: a type the codec does not know (AlphaNet's 25 feature branches: perpetuals, options, smart contracts, coupons, ballots, …), a known type carrying fields the codec does not know, or a `Batch`'s inner transaction (it never travels alone). The engine's verdict on these is recorded, and where it matters it is a finding below, but it is not counted as agreement or disagreement.

A judged transaction agrees when the engine's verdict and AlphaNet's outcome match: `Valid` and applied (`tes` or `tec`), or `Invalid` and never validated.

**The soak's relayed transactions** (live: what the hub relayed while the engine listened):

| | |
|---|---|
| Relayed | **677** distinct, 606 in a burst at 02:54-03:09 and a trickle until 08:37; `Payment` 659, `AccountSet` 10, `Batch` 5, `SetRegularKey` 3; signed Ed25519 633, secp256k1 26, **ML-DSA-44 11, UOV 5, Falcon-512 2** |
| Judged | **all 677** (every type and field one the engine knows) |
| AlphaNet's outcome | all 677 looked up: 184 by the sample during the soak, the other 493 just after (16 minutes, same pacing). **All 677 applied** (676 `tesSUCCESS`, one `tecNEED_MASTER_KEY`); none refused or expired |
| Agreement | **672 agree**, **5 disagree**: the 5 `Batch` transactions, each with a `PQKeySet` among its inner transactions (finding 4). All 18 post-quantum-signed ones agree |

**The replay** (AlphaNet's own ledgers; every transaction in them was applied):

| Set | Ledgers | Transactions | Judged | Agree | Disagree | Not judged: unknown type / unknown fields / Batch inner |
|---|---|---|---|---|---|---|
| The lab's own drill of 12-08 (948650-949120) | 182 read | 28 | 24 | **24** | 0 | 0 / 0 / 4 |
| The burst around the 12-08 run (951400-952960, 21:58-23:12) | 1,561 | 2,332 | 1,620 | **1,570** | **50** (finding 1) | 565 (61 types) / 143 (13 types) / 4 |

**Post-quantum signatures, judged** (the transaction's own signing key; the burst's are AlphaNet's users', the drill's ours):

| Key | Burst: agree | Burst: disagree | Drill: agree |
|---|---|---|---|
| Falcon-512 | 303 | 10 (finding 1) | 10 |
| ML-DSA-44 | 305 | 10 (finding 1) | 3 |
| UOV (`F1` reference, key from the ledger's `PQPublicKey` entry) | 311 | 10 (finding 1) | 5 |
| secp256k1 / Ed25519 | 303 / 348 | 10 / 10 (finding 1) | 0 / 5 |
| multi-signed | — | — | 1 |

**Every post-quantum signature the engine could check verified, and agreed with AlphaNet** (937 in the replay, 18 live). The 30 post-quantum-signed disagreements are finding 1, where the codec fails before the signature can be checked over the right bytes; it hits every key type alike, ten each. The vectors' offline checks add, for each post-quantum-signed one: a flipped signature byte `Invalid`; refused before its algorithm's amendment; a UOV reference with no `PQPublicKey` entry `Held` (`terNO_PQ_KEY`).

**Not judged.** Of the 565 transactions of types the codec does not know, the engine said `Valid` for 100 (every field known: `LoanTransfer`, `VaultTrade`, `CouponPay`, …), and `Invalid` for 465: "signature verification failed" 228 (finding 2), "decode failed" 197, "encode_for_signing failed" 40. Of the 143 known-type transactions with unknown fields, all 143 `Invalid`. Against rippled **3.5.0-rc1** (mainnet's release line, its `sfields.macro` and `transactions.macro`): 105 of the 565 are types 3.5.0 has (`ConfidentialMPT*` ×7, `Sponsorship*`, `TransactionProposal*`), and 73 of the 143 carry only fields 3.5.0 has (`VaultKind`/`SubscriptionDate`/`RedemptionDate` 45, `IssuerEncryptionKey` 15, `Bytecode` 5, `Gas` 5, `Sponsor`/`SponsorFlags` 3). The rest are AlphaNet's own branches.

### Findings

None is in the engine's post-quantum code; finding 4 is where the post-quantum code meets the codec. **Nothing was fixed here** (the mempool belongs to the work on `pq/algorithms`); each is pinned by a test (§3).

**Finding 1. `MPTokenIssuanceCreate` with a `MaximumAmount` is refused by the mempool** (50 of 50 judged in the burst, ten per key type; AlphaNet applied every one, `tesSUCCESS`). Engine wrong, and **not AlphaNet-specific**: `MPTokensV1` is enabled on mainnet.
- Cause: the codec the engine builds with (`../XRPL Rust SDK`, release 0.8.1 merge `9279f39`) decodes `MaximumAmount` as a base-10 string, as rippled renders it (`kSmdBaseTen`: rippled 3.5.0-rc1 `sfields.macro:154`, `STInteger.cpp:212`; AUF `sfields.macro:155`), in `decode.rs:283-300` (`decode_uint64`, `BASE_TEN`); its encoder parses every UInt64 as hex (`encode.rs:182-193`). The mempool decodes, then re-encodes the fields to check the signature (`mempool/validate.rs:79`, `:188`).
- Two faces, both seen: 1000000 (seven digits, odd) is no hex: `Invalid("encode_for_signing failed: invalid hex: Odd number of digits")` (45); 1000000000000000 (sixteen digits) is eight bytes of hex, another number, so the signature is checked over other bytes and a genuine one is called forged: `Invalid("signature verification failed")` (5). Any other even count would be a wrong length.
- Where it shows: the RPC `submit` answers `temMALFORMED` (`rpc/handlers.rs:85-92`); `live_viewer`'s transaction feed shows `sig=FAIL` (`bin/live_viewer.rs:2941-2966`). No peer is penalised.
- The SDK's newer codec reads the base-10 UInt64 fields both ways (`UINT64_BASE_TEN` in `encode_uint64`).

**Finding 2. A field the codec does not know is skipped when its type has a fixed size or a length prefix**, and decoding goes on (`decode.rs:139-170`); the mempool re-encodes without it and checks the signature over the wrong bytes: **a genuine signature is called forged**, `"signature verification failed"`, instead of "cannot decode". xrpld refuses an unknown field when it deserializes ("Unknown field", AUF `STObject.cpp:246-251`), before any signature. Seen on: `MPTokenIssuanceSet` with `IssuerEncryptionKey` (a rippled 3.5.0 field, VL 35, `sfields.macro:322`; `transactions.macro:669`), 15 of 15, each signature verifying over the real bytes; `EscrowCreate` / `EscrowFinish` with smart-escrow fields; `LoanSet` with `CollateralAmount`; 228 transactions of unknown types. Engine wrong; it matters on mainnet the day a transaction carries a field newer than the codec. (When the unknown field has a type the codec cannot size, decoding stops and the length check fails: "decode failed", finding 3.)

**Finding 3. `VaultCreate` with `VaultKind`, `SubscriptionDate`, `RedemptionDate` is undecodable** (45 in the burst, all applied): rippled 3.5.0-rc1 has all three in `VaultCreate` (`transactions.macro:788-790`); the codec skips the two UInt32 dates (finding 2) and stops at the UInt8 `VaultKind`. `Invalid("decode failed: …")`. The codec is behind rippled 3.5.0 (also `ConfidentialMPT*`, `Sponsorship*`, `Sponsor`, `Bytecode`, `Gas`, above); the engine is right to refuse what it cannot read, as an xrpld without those fields would, but on mainnet it will refuse these as soon as they appear.

**Finding 4 (post-quantum). A `Batch` whose inner transaction is a `PQKeySet` is refused as forged** (live: 5 of 5 such `Batch` transactions in the soak, the only live disagreements). The mempool reads `PQKeySet` and `SetManifest` from their bytes only when the transaction itself is one (`mempool/validate.rs:72-76`); inside a `Batch`'s `RawTransactions` the inner `PQKeySet` goes through the codec, which knows neither `PQPublicKey` (VL 246 on AlphaNet's numbers) nor `PQKeySignature` (VL 247), skips both (finding 2), and the outer signature (secp256k1, genuine over the real bytes) fails. AlphaNet applied each (`tesSUCCESS`); AUF's `Batch` refuses only `SetManifest` (and, before `LendingProtocolV1_2`, the vault and lending types) as inner transactions (`Batch.cpp:320-336`), so a `PQKeySet` is allowed. Engine wrong; under `xrplf/quantum`'s numbers the same (its fields 51-53 are as unknown to the codec).

## 3. Tests: `tests/pq_alphanet_mempool.rs` (feature `pq`), 7 tests

Vectors: `tests/vectors/pq_alphanet_mempool_2026-12-09.json` (1.28 MB): 194 real AlphaNet transactions (the drill's 24; from the burst, one per type the engine agrees on, four more per post-quantum algorithm, one per signing key and verdict for findings 1-3, one per unknown type and per known type with unknown fields; 12 live ones, one per type, key, verdict and outcome, finding 4 among them), each with the ledger its check was pinned to, **every ledger entry that check read** (binary, as AlphaNet's RPC served it; the five UOV `PQPublicKey` entries stored once), the engine's verdict then and AlphaNet's outcome.

| Test | Checks |
|---|---|
| `every_vector_is_judged_as_it_was_live` | AlphaNet's transaction ID; the verdict the engine gave live, again; every judged transaction agrees with AlphaNet but those of findings 1 and 4 |
| `alphanets_post_quantum_signatures_verify_and_forgeries_do_not` | every judged, applied transaction signed with Falcon-512, ML-DSA-44 or a UOV reference (ours and AlphaNet's users'): `Valid`; a flipped signature byte `Invalid`; before its amendment refused with xrpld's gate message; a UOV reference with no entry `Held` (`terNO_PQ_KEY`), a `PQKeySet` signed by the key it publishes excepted |
| `finding_mptoken_issuance_create_with_a_maximum_amount_is_refused` | finding 1: decoded as a base-10 string; the verdict by digit count (odd: "invalid hex"; 16: "signature verification failed"); AlphaNet `tesSUCCESS`; the signature genuine over the real bytes (secp256k1, Ed25519, Falcon-512, ML-DSA-44 checked directly) |
| `finding_a_skipped_field_makes_a_genuine_signature_look_forged` | finding 2: `IssuerEncryptionKey` decoded away, the re-encoded bytes shorter, "signature verification failed", AlphaNet `tesSUCCESS`, the signature genuine |
| `finding_vault_create_fields_of_rippled_3_5_0_are_undecodable` | finding 3 |
| `finding_a_pq_key_set_inside_a_batch_is_called_forged` | finding 4: the inner `PQKeySet`'s `PQPublicKey` and `PQKeySignature` in the bytes (`70 F6`, `70 F7`) and gone from the decode; "signature verification failed"; AlphaNet `tesSUCCESS`; the outer signature genuine |
| `types_the_codec_does_not_know_are_recorded_not_judged` | each unknown type: kept as a number by the codec, the recorded verdict again |

When a finding is fixed, its test changes with it: they pin today's behaviour and name the cause.

## 4. Counts

On the build machine, from a copy checked byte for byte against the local tree (`rsync --checksum --dry-run` printing nothing), each command under the shared build lock and the RAM and disk guard, in its own target folder:

| Run | Result |
|---|---|
| `--features pq --test pq_alphanet_mempool` | **7 passed** (new) |
| `--features pq --test pq_alphanet --test pq_manifests --test pq_falcon --test pq_uov --test pq_verify` | 1 (+1 ignored), 11, 11, 10, 17: as at `38bb3f31` |
| `--features pq --example pq_peer_listen --example pq_mempool_check` | build |

No library code changed, so the library and full-suite counts of `ledger-manifests-2026-12-08.md` §4 stand; they were not run again.

## 5. Lessons

- **A test network's traffic comes in bursts.** The twelve hours of history AlphaNet's RPC held (a scan of every 40th ledger) showed bursts of an hour or so (12:38-13:45, 14:44-15:51, 21:58-23:12 on 12-08) between hours of empty ledgers; a sparse sample of 24 ledgers saw almost nothing. Scan before concluding a network is idle, and replay what history still holds.
- **`searched_all` is not always there.** AlphaNet's `tx` never says it, even inside its complete ledgers; "never validated" was confirmed from the account's own transactions over the same ledgers.
- **A codec that skips what it does not know turns "I cannot read this" into "this is forged".** The findings come from two codec properties (a base-10 number re-read as hex; an unknown field skipped instead of refused); the mempool's verdict is only as good as the decode under it.
- **Pin each check to a ledger and serve the unchanging from a cache.** The `Amendments` object is threaded (`PreviousTxnLgrSeq`), so one read covers every ledger since its last change; the run's upstream rate stayed far below the cap: the proxy made 3,168 upstream requests in the eight hours (0.11 a second on average, never more than 31 in a minute), 2,572 of them for the replay and the history scan and 596 for the soak's own checks and outcome lookups (0.02 a second).

## 6. Still open

**Later the same day** this branch was merged into `pq/algorithms` and the findings acted on: 1 and 4 fixed, 2 and 3
refused as xrpld refuses an unknown field, the codec switch assessed
([`soak-findings-2026-12-09.md`](soak-findings-2026-12-09.md)). As of this log:

- Findings 1-4: for the mempool's owner (codec definitions to rippled 3.5.0 or later; a base-10 UInt64 encoder; refusing an unknown field as undecodable rather than skipping it; reading a `PQKeySet` inside a `Batch` as `pq_tx` reads it alone).
- The mempool's known gaps (multi-signatures and role signatures not verified, no open ledger, no fee floor, preflight or account checks) did not show: every relayed transaction was applied, none refused or expired, so the live comparison never met the side where they would (`Valid`, never validated). A soak during a burst of refused traffic would.
- `live_viewer` itself follows mainnet only; this was the listener and the mempool check.

## 7. How to reproduce

```sh
# Sibling checkouts as in uov-2026-12-08.md §14.
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
cargo test -p xrpl-node --features pq --test pq_alphanet_mempool -- --nocapture --test-threads 1
cargo build -p xrpl-node --features pq --example pq_peer_listen --example pq_mempool_check
# the soak (the lab's alphanet/soak.sh, with both binaries in its bin folder): eight hours, listen-only
SECS=28800 bash alphanet/soak.sh
# the replay of a stretch of AlphaNet's history (through the soak's proxy)
python3 -I alphanet/replay.py <out dir> 951400 952960
```
