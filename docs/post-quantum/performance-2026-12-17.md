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

(after the runs)
