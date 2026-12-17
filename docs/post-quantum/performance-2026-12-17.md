# Performance runs: our version of XRPLF's "Performance investigations" (GAP D, 2026-12-17)

This doc has three parts:
- XRPLF's method and limits, as published;
- the hardware difference;
- our plan.

All three were written and committed before the first run. The results come after them, in §4.

## 1. XRPLF's method, as published

The sources are XRPLF's quantum-migration page (pages.xrpl.foundation/quantum-migration), read on 2026-12-17:
- its "Performance investigations" item, under "What's next";
- its QA section, which holds the load runs;
- the investigation's export, `perf-inv-0778c577cdb8.json`, linked from that section.

**What an investigation is.** "A set of load runs at the rate of Mainnet, one run for each row." The runs also check
the 1,024-byte limit of a proposal message.
- The rows are ML-DSA-44, UOV, Falcon-512 and SHRINCS keys.
- Two more rows have not started: Ed25519 with the X25519MLKEM768 key exchange, and a ledger of confidential MPT
  transfers.
- The status on the page: ML-DSA-44, UOV and Falcon-512 have had a first run; SHRINCS is in progress.
- **Done when** each row has three runs longer than 30 minutes, the results show the spread between runs, and the
  release limits and the hardware each row needs are stated.

**The test setup.**
- Seven validators with a quorum of six, one peer server and one submission server.
- Mainnet's transaction mix at **44.7 transactions a second for 30 minutes** (1,800 s), from **9,942 accounts**:
  about 80,450 submits a run.
- Every run has Mainnet's 98 amendments, plus the amendment of its algorithm.
- The baseline is 3.5.0-rc7 with today's Ed25519 keys. Each post-quantum run uses its algorithm's keys on every
  validator, every server identity and every account.
- The post-quantum builds are 3.5.0-rc7 plus their branch, and are not public code yet.
- The machines are not named. The load generator is not named either (the export says `generator: not-bound`), nor
  are the shares of the transaction mix (`scenario: mainnet-108788045`).

**The checks.** There are 12, and each post-quantum run is compared with the baseline as a ratio (run ÷ baseline).
The memory-growth check is not counted, which leaves 11 checks.

| Check | XRPLF's limit | Baseline (3.5.0-rc7) |
|---|---|---|
| Validation stall | none | none |
| Fork | none | none |
| Quorum lost | none | none |
| Longest gap between validated ledgers | at most +10% | 10.167 s |
| Validated transactions a second | at least −5% | 40.363 |
| Submitted transactions that validated | at least −1% | 97.071% |
| Time between validated ledgers, p95 | at most +10% | 4.556 s |
| Submit to validated ledger close, p95 | at most +10% | 7.781 s |
| Submit response time, p95 | at most +20% | 3.886 ms |
| Busiest validator CPU, p95 | at most +10% | 2.032 cores |
| Highest peak memory of any validator | at most +10% | 14.717 GiB |
| Fastest memory growth of any validator, second half | (not counted) | −0.272 GiB/h |

**Their results.** There is one run for each key type.

| Key type | Checks within the limit | Checks outside the limit |
|---|---|---|
| ML-DSA-44 | 8 of 11 | submit to validated close +34.6%; submit response +73.6%; peak memory +11.8% |
| UOV | 8 of 11 | longest gap +45.6%; validated tx/s −6.6%; submit to validated close +50.2% |
| Falcon-512 | 9 of 11 | longest gap +15.5%; submit response +158.2% |
| SHRINCS | (in progress) | |

- No run had a stall, a fork or a lost quorum.
- In XRPLF's words, no run "met every limit of the 3.5.0 release".
- The page reports no result for the 1,024-byte proposal check.

## 2. The hardware: the build machine is not XRPLF's

**Our runs use one machine, "the build machine": an AMD Ryzen 5 5500 (6 cores, 12 threads) with 15 GiB of RAM, of
which about 10 GiB is free, and a ZFS pool for the nodes' data.** That one machine runs:
- all four xrpld nodes;
- the load generator;
- the engine's checker and its listener.

XRPLF's validators each peaked at **14.7 to 16.5 GiB** and used **about 2 cores**. Seven of them would not fit here.
So:
- **No absolute number here can be compared with XRPLF's.** A gap, a latency, a CPU or a memory figure from this
  machine says nothing about theirs.
- **What can be compared is the ratio of each run to our own baseline**, on the same machine, with the same
  topology, mix and amendments. XRPLF judges its runs the same way, against its baseline.
- **The four nodes share six cores.** A run whose signatures cost more CPU also slows its neighbours. That makes the
  ratios here more sensitive to CPU than XRPLF's, not less.

## 3. Our plan

**The network.**
- xrpld 5f17c29 (AlphaNet's code, built here; the build all our drills use), not 3.5.0-rc7 with XRPLF's branches.
- Three validators with a quorum of two, and one peer node, `n4`, which is the submission server.
- Everything on localhost; network ID 24199; `node_size tiny`.
- **The amendments are the same in every run**: AlphaNet's enabled set, less the two that 5f17c29 treats as obsolete
  (78, as in the account-matrix drill). That set includes every key type's amendment, so each run differs from the
  others only in its keys.
- XRPLF's baseline has no post-quantum amendment, while ours has them all.

**The keys of each run.**

| Run | Validators' signing keys | Accounts |
|---|---|---|
| baseline | secp256k1 (`[validation_seed]`) | secp256k1 |
| ML-DSA-44 | ML-DSA-44 tokens from XRPLF's validator-keys tool @3bcfc37 (`[validator_key_type] dilithium`) | ML-DSA-44, full key in each transaction |
| UOV | UOV tokens from the same tool (`[validator_ephemeral_key_type] uov`) | UOV, signing by reference after a `PQKeySet` each |
| Falcon-512 | Falcon-512 tokens (`[validator_key_type] falcon`) | Falcon-512 |
| SHRINCS | SHRINCS tokens (`[validator_key_type] shrincs`) | SHRINCS, stateless signatures (5,777 bytes) |

- The server identities stay secp256k1 in every run. XRPLF's are post-quantum.
- If a run's validators cannot form a network with its key type, that run falls back to secp256k1 validators, and §4
  says so.

**The load.**
- **The rate is XRPLF's: 44.7 transactions a second for 1,800 s, 80,460 submits a run.** Each one is a `submit` of
  a signed blob to `n4`, paced by the clock, through a pool of eight connections.
- **The accounts:** 1,000, not 9,942. UOV's setup needs a 46.8 KB `PQKeySet` from every account, and this machine's
  memory is small.
  - The 1,000 accounts send in turn, so each sends about every 22 s, with sequence numbers fixed in advance.
  - Each account's next transaction goes in after its previous one should already be validated.
- **The mix:** XRP payments only, each from one account to another, 1 XRP. Mainnet's mix is not published. A payment
  carries the same signature as any other transaction, and its cost to apply is low, so the run measures the
  signatures.
- **The fee:** a fixed 1,000 drops, so that the queue's fee escalation does not decide which transactions get in.
  XRPLF's mix pays Mainnet's fees.
- **Signing:** every transaction is signed by our SDK before the load starts. A new `pq_referee bulk-sign` command
  does it, made red then green. It reads the driver's seeds on its standard input, signs on several threads, and
  writes only signed blobs.

**What we measure.** These are XRPLF's checks, as we define them, since the page does not:
- **The validated-ledger checks** (longest gap, p95 of the time between, and stall) use a watcher. It asks `n4` for
  its validated ledger every 100 ms and records when each new one appears.
  - The longest gap is the longest wait for a new one.
  - A stall is any wait of 30 s or more.
- **Validated transactions a second:** our transactions in ledgers validated during the 1,800 s, divided by 1,800.
- **Submitted that validated:** our transactions found in a validated ledger by 120 s after the load ends, out of all
  submitted.
- **Submit to validated ledger close:** from a transaction's submit to the moment the watcher saw its ledger
  validated.
- **Submit response time:** the round trip of each `submit` call.
- **Busiest validator CPU:** each validator's CPU time read every second from `/proc`, in cores. We take each
  validator's p95 and report the largest.
- **Peak memory:** each validator's peak resident memory (VmHWM) at the end, and the largest of them.
- **Memory growth:** each validator's resident memory, sampled every second. The slope of a straight line through the
  second half, the steepest of the three. Not counted, as in XRPLF's checks.
- **Fork:** after the run, every ledger of the window is read from each of the four nodes, and any index whose
  hashes differ is a fork.
- **Quorum lost:** a `server_info` sample of a validator, taken every 5 s, that is not `proposing`, or a stall.
- **The 1,024-byte check:** the engine's listener, attached to `n4`, records every proposal's size, how many are
  over 1,024 bytes, and the largest.
  - 5f17c29 has no such bound, so its validators run on whatever the size.
  - `xrplf/quantum` has the bound since its 3.5.0 merge (our potential bug #1).

**The limits.** XRPLF's, from §1, applied to each run's ratio to our own baseline.

**Our engine, beyond XRPLF's checks: does it keep up checking every transaction?**
- **The checker.** `pq_mempool_check` from the L10b build, with `--signing-authority on --in-flight overlay`, is fed
  every blob the moment its `submit` returns. It reads `n4`'s RPC, the same in every run.
  - It keeps up when it has checked all 80,460 within 60 s of the load's end, and its backlog does not grow through
    the run.
  - Every transaction here is genuine, so a signature the engine calls invalid is a defect.
  - We report its checks a second, its latency (p50, p95, max) from feed to answer, its largest backlog, and its
    verdicts by class.
- **The listener.** `pq_peer_listen`, built from the GAP B code, attached to `n4`, checks every proposal and
  validation the validators sign.
  - Its algorithm option is the run's (the baseline's secp256k1 messages are counted under its default).
  - We report the valid and invalid counts.

**The order of the runs, and safety.**
- A 3-minute shakedown of the baseline first. It checks the tools and the memory, and it is not counted.
- Then one 30-minute run each: baseline, ML-DSA-44, UOV, Falcon-512, SHRINCS.
- Every run is under the build machine's shared lock, its guard (which stops at 25 GB of free disk or 2 GB of free
  memory) and low priority.
- The driver also stops the load early if free memory falls under 3 GiB. **A run cut short, or a lower rate, is
  reported as such, with the reason.**
- The pre-signed blobs live on the ZFS pool, not on the system disk.
- Each record holds no seed and no secret.

**What this will not show.**
- **One run per row, so no spread.** XRPLF's "done" needs three runs per row.
- **Neither the Ed25519 with ML-KEM row nor the confidential-transfers row.**
- **Not their hardware, mix, account count, amendments, topology or code.** Every result is a ratio within this
  machine, nothing more.

## 4. Results

The five runs: 2026-12-17, 06:20 to 09:41 UTC, one at a time, each under the build machine's lock, its guard and
low priority. Every run sent all 80,460 payments at 44.7 a second for 1,800 s; none stopped early.

**Against our own baseline, with XRPLF's limits, the post-quantum runs met 8 of 11 checks (ML-DSA-44), 8 of 11
(UOV), 9 of 11 (Falcon-512) and 7 of 11 (SHRINCS).**
- No run had a stall, a fork or a lost quorum. Every payment of every run validated, `tesSUCCESS`.
- In every post-quantum run, two checks were outside the limits: the submit response time and the busiest
  validator's CPU.
- Peak memory was also outside the limit for ML-DSA-44, UOV and SHRINCS, and for SHRINCS so was submit to validated
  close.
- **Our engine kept up in every run.** Its checker answered for all 80,460 payments within 2.1 s of the load's end.
  It judged no genuine signature invalid.
- **Every ML-DSA-44, Falcon-512 and SHRINCS proposal was over 1,024 bytes** (3,814, 1,645 and 5,907 bytes). UOV
  proposals, which name their key by reference, were 249 bytes, and secp256k1 proposals 183 bytes.

These are ratios within one machine, the build machine. They say nothing about XRPLF's absolute numbers (§2). The
counts (8, 8, 9) happen to match XRPLF's, but the checks outside the limits are different ones.

### 4.1 Before the runs: three shakedowns of the baseline (180 s each, not counted)

1. **The checker could not keep up.** The plan's checker (the L10b build, `--in-flight overlay`) answered 15.8
   transactions a second.
   - Each answer came about 10 s after the transaction was handed over.
   - By then 7,955 of the 8,046 payments had validated, so it called them `Invalid` `tefPAST_SEQ` (their sequence
     already used). This was a late check, not a bad signature.
2. **The overlay was not the cause.** The same with `--in-flight off` gave 15.9 a second.
3. **The cause: the L10b checker and the GAP B listener were debug builds.** They were unoptimized, built by
   `cargo build` without `--release`; earlier drills, at a few transactions a minute, never showed it.
   - Both were rebuilt with `--release` from the engine as pushed (c695721d, which holds the L10b and GAP B code).
   - The third shakedown, with the plan's `--in-flight overlay`: 44.4 checks a second, all 8,046 `Valid`, the last
     answered 1.5 s after the load ended.
   - The five runs used these release builds, with the plan's options.

### 4.2 The measurements

| Check | Baseline (secp256k1) | ML-DSA-44 | UOV | Falcon-512 | SHRINCS |
|---|---|---|---|---|---|
| Stall, fork, lost quorum | none | none | none | none | none |
| Longest gap between validated ledgers | 4.925 s | 4.826 s | 4.719 s | 4.922 s | 5.019 s |
| Validated transactions a second | 44.570 | 44.628 | 44.528 | 44.609 | 44.615 |
| Submitted transactions that validated | 100% | 100% | 100% | 100% | 100% |
| Time between validated ledgers, p95 | 4.024 s | 4.116 s | 4.019 s | 4.031 s | 4.132 s |
| Submit to validated ledger close, p95 | 6.270 s | 6.375 s | 6.464 s | 6.542 s | 7.089 s |
| Submit response time, p95 | 0.848 ms | 1.585 ms | 1.233 ms | 1.146 ms | 2.069 ms |
| Busiest validator CPU, p95 | 0.22 cores | 0.29 | 0.35 | 0.31 | 0.52 |
| Highest peak memory of any validator | 1.113 GiB | 1.432 GiB | 1.375 GiB | 1.123 GiB | 1.937 GiB |
| Fastest memory growth, second half (not counted) | 0.609 GiB/h | 2.368 | −1.196 | 1.544 | 3.297 |
| Signed payment | 185–188 B | 3,818 B | 240 B | 1,649 B | 5,911 B |
| Validated ledgers in the 1,800 s | 538 | 548 | 489 | 492 | 460 |

### 4.3 The ratios to our baseline, beside XRPLF's

"Out" marks a ratio outside XRPLF's limit. XRPLF's ratios are their run against their baseline, from their
investigation's export.

| Check (limit) | ML-DSA-44 ours | XRPLF | UOV ours | XRPLF | Falcon-512 ours | XRPLF | SHRINCS ours |
|---|---|---|---|---|---|---|---|
| Longest gap (≤ 1.1) | 0.980 | 0.976 | 0.958 | 1.456 out | 0.999 | 1.155 out | 1.019 |
| Validated tx/s (≥ 0.95) | 1.001 | 0.965 | 0.999 | 0.934 out | 1.001 | 0.983 | 1.001 |
| Validated share (≥ 0.99) | 1.000 | 0.994 | 1.000 | 0.991 | 1.000 | 1.000 | 1.000 |
| Ledger interval p95 (≤ 1.1) | 1.023 | 1.032 | 0.999 | 1.039 | 1.002 | 1.018 | 1.027 |
| Submit to validated p95 (≤ 1.1) | 1.017 | 1.346 out | 1.031 | 1.502 out | 1.043 | 1.082 | 1.131 out |
| Submit response p95 (≤ 1.2) | 1.869 out | 1.736 out | 1.454 out | 1.127 | 1.351 out | 2.582 out | 2.440 out |
| Validator CPU p95 (≤ 1.1) | 1.318 out | 1.038 | 1.591 out | 1.015 | 1.409 out | 1.025 | 2.364 out |
| Peak memory (≤ 1.1) | 1.287 out | 1.118 out | 1.235 out | 1.081 | 1.009 | 1.072 | 1.740 out |
| **Within the limits** | **8 of 11** | 8 of 11 | **8 of 11** | 8 of 11 | **9 of 11** | 9 of 11 | **7 of 11** |

Plus the three counted checks with no ratio: stall, fork and quorum lost. None occurred, here or at XRPLF. XRPLF has
no SHRINCS result yet.

**Where the two sets of runs agree.** Two checks are out in both:
- the submit response time, for ML-DSA-44 and Falcon-512. Signatures are checked when a transaction is submitted,
  and the bigger the signature, the more work it is;
- peak memory, for ML-DSA-44.

**Where they differ:**
- **Ledger timing.** XRPLF's UOV and Falcon-512 runs had longer gaps between validated ledgers, and their ML-DSA-44
  and UOV runs a longer submit to validated time. Ours did not, except SHRINCS's submit to validated time.
  - Three validators on one machine, talking over localhost, reach agreement with little network delay. XRPLF's
    seven validators do not have that.
- **CPU and memory.** Ours are outside the limits in more runs than XRPLF's, and the ratios are larger. That is
  likely because our absolute numbers are small: XRPLF's validators used 2 cores and 15 GiB; ours used 0.2 to 0.5
  cores and 1 to 2 GiB, as `node_size tiny` on a short run.
  - The same extra work is a much larger share of a small number. 0.22 cores against 0.29 is a ratio of 1.32.
  - XRPLF's limits were set for its own numbers. Applied to ours, they are strict.

### 4.4 What differed from the plan

- **The checker and listener.** These were release builds of c695721d, not the L10b and GAP B debug builds the plan
  named (§4.1).
- **Server identities.** The plan said the servers' identities would stay secp256k1 in every run. They did not:
  - in the ML-DSA-44 and Falcon-512 runs, xrpld gave each validator its validator key as its server identity
    (`pubkey_node` 1,799 and 1,232 characters);
  - in the baseline, UOV and SHRINCS runs, identities were secp256k1 (52 characters). For SHRINCS this is because
    5f17c29 refuses a SHRINCS node key in the handshake;
  - n4's identity was secp256k1 in every run.
- **The validators' keys.** XRPLF's validator-keys tool @3bcfc37 made a token for each ML-DSA-44, UOV and
  Falcon-512 validator, with master and signing key of the run's type.
  - The SHRINCS tokens are the three-algorithm drill's (14 December), made by the same tool.
  - Every key type's validators formed a network, so no run needed the secp256k1 fallback.
  - A UOV validator's manifest is 93,474 bytes, with its UOV master key in it. The others: ML-DSA-44 7,482 bytes,
    SHRINCS 6,439, Falcon-512 3,144.
- **The topology.** n1 was the hub. n2, n3 and n4 each had one peer, n1, in every run, as in all our earlier
  three-validator drills.
- **The time before each load.** Each network ran idle while its payments were signed:
  - SHRINCS: 1,696 s (10 threads; a stateless SHRINCS signature takes about 0.2 s);
  - UOV: 52 s, after 1,000 `PQKeySet`s (46,807 bytes each, all `tesSUCCESS`);
  - Falcon-512: 47 s;
  - ML-DSA-44: 14 s;
  - secp256k1: 1.5 s.

  So the SHRINCS nodes held about 500 more ledgers when the load began. Each UOV node's memory peaked while the
  `PQKeySet`s were applied, before the load: n1 was at 0.93 GiB when the load began and fell during it, so UOV's
  memory growth is negative.
- **n4 was the busiest node in every run, at 1.1 to 1.3 cores.** It was the submission server, and its RPC served
  every read the engine's checker made.
- **Logging.** All nodes logged at warning. No node logged an error, apart from the two lines `[rpc_startup]` itself
  writes.

### 4.5 Our engine: did it keep up checking every transaction?

**Yes, in every run, with little room to spare.** The checker gives an answer for each transaction when its `submit`
returns. The latency is measured from that moment.

| Run | Answered | `Valid` | `Invalid` `tefPAST_SEQ` (checked after it validated) | Any other `Invalid` | Checks a second | Latency p50 / p95 / max | Largest backlog | Last answer after the load |
|---|---|---|---|---|---|---|---|---|
| Baseline | 80,460 | 80,314 | 146 | 0 | 44.68 | 0.88 / 1.79 / 2.85 s | 122 | 0.8 s |
| ML-DSA-44 | 80,460 | 80,195 | 265 | 0 | 44.66 | 0.91 / 2.19 / 2.91 s | 128 | 1.3 s |
| UOV | 80,460 | 80,441 | 19 | 0 | 44.64 | 1.62 / 2.10 / 2.80 s | 120 | 1.7 s |
| Falcon-512 | 80,460 | 80,398 | 62 | 0 | 44.66 | 1.47 / 2.01 / 2.62 s | 117 | 1.5 s |
| SHRINCS | 80,460 | 80,458 | 2 | 0 | 44.64 | 2.18 / 2.60 / 3.20 s | 130 | 2.1 s |

- **By the plan's test, the checker kept up in every run.** It checked all 80,460 within 60 s of the load's end (it
  took 2.1 s at most), and its backlog stayed bounded (117 to 130).
- **It judged no genuine signature invalid.** Every `Invalid` named a sequence already used. Those payments had
  validated before their check began, so these were late checks.
- **The checker was close to its limit here.** Latencies of 1 to 2 s at 44.7 a second mean a queue, and it grew
  with the signature's size: SHRINCS's p50 was 2.18 s.
  - Most of that time is the harness. Each check reads n4's state over JSON-RPC.
  - The in-flight overlay also re-reads the account of every transaction in flight at each check (250 to 280 of
    them), and n4's CPU shows it.
  - In `live_viewer`, the engine reads its own RocksDB, so these runs do not measure the engine's own speed. They
    show that it judges every transaction of a mainnet-rate load correctly, and keeps pace even through this
    slower path.
- **The listener checked every proposal and validation the validators signed, and found every one `Valid`:**
  - secp256k1: 2,541 proposals and 1,752 validations;
  - ML-DSA-44: 2,494 and 1,777;
  - UOV: 2,569 and 1,606;
  - Falcon-512: 2,525 and 1,611;
  - SHRINCS: 2,362 and 1,507.

  Its own checks passed in every post-quantum run. In the baseline it was run with `--algo ml-dsa`, only to record
  sizes, so its two forgery checks had nothing to forge and its exit code (1) means nothing there.

### 4.6 The 1,024-byte check

| Run | Proposal | Validation | Over 1,024 bytes |
|---|---|---|---|
| Baseline (secp256k1) | 182–184 B | 234–245 B | none |
| ML-DSA-44 | 3,814 B | 3,866–3,875 B | every proposal (2,494) and validation (1,777) |
| UOV (by reference) | 249 B | 300–309 B | none |
| Falcon-512 | 1,645 B | 1,697–1,706 B | every proposal (2,525) and validation (1,611) |
| SHRINCS (stateless) | 5,907 B | 5,959–5,968 B | every proposal (2,362) and validation (1,507) |

The sizes are of the protobuf message, without the frame header, as the listener received them from n4.
- xrpld 5f17c29 has no 1,024-byte bound, so its validators ran on proposals of every size.
- Under a 1,024-byte limit, only the UOV and secp256k1 proposals would fit.
- XRPLF's page reports no result for this check yet. On `xrplf/quantum`, the bound since its 3.5.0 merge is our
  potential bug #1.

### 4.7 The build machine's memory and disk

| Run | Least memory free | The four nodes' memory at most | Each node's ledger store at the end |
|---|---|---|---|
| Baseline | 7.2 GiB | 3.7 GiB | 175 MiB |
| ML-DSA-44 | 5.2 GiB | 6.0 GiB | 758 MiB |
| UOV | 6.1 GiB | 5.0 GiB | 349 MiB |
| Falcon-512 | 6.9 GiB | 4.0 GiB | 418 MiB |
| SHRINCS | 3.1 GiB | 7.5 GiB | 1.1 GiB |

**The SHRINCS run came within 0.12 GiB of the driver's 3 GiB stop, near the end of its load.** It was not cut
short, and the guard's 2 GB floor was never reached. A longer SHRINCS run, or one more node, would not fit on this
machine.
- The system disk stayed at 39 GB free.
- The ledger stores were on the pool.

### 4.8 What this shows, and what it does not

- **It shows:**
  - at a mainnet rate for 30 minutes, xrpld 5f17c29 validated every payment of every key type, with no stall, fork
    or lost quorum;
  - which of XRPLF's checks each key type met against our baseline;
  - that our SDK signed all 402,300 payments, and our engine checked every one and every proposal and validation,
    without calling a genuine signature invalid.
- **It does not show:**
  - the spread between runs (one run per row; XRPLF's "done" needs three);
  - XRPLF's hardware, mix, account count, amendments, topology or code;
  - the Ed25519 with ML-KEM row;
  - the confidential-transfers row.
- **Smaller numbers make bigger ratios.** The CPU and memory ratios are of small numbers, so a small absolute
  difference makes a large ratio.

The records (no seed or secret): the lab's `privnet/perf-2026-12-17-*.json`, with `perf.sh`, `perf_drill.py` and
`perf-chain.sh`. The SDK's `bulk-sign` command was made red then green (8a01086, e40d78e).
