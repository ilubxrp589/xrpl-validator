# The mempool against xrpld, transaction by transaction (branch `pq/algorithms`) — 2026-12-08

**Branch:** `pq/algorithms` (feature `pq`). **Status:** a test branch: not merged, not deployed, not pushed. This log
adds one example and changes no engine code. The full write-up, with every transaction, is the lab's
`privnet/mempool-drill-2026-12-08.md` (in [ilubxrp589/xrpl-pq-lab](https://github.com/ilubxrp589/xrpl-pq-lab), local
commit).

Until today the mempool's post-quantum checks (`mempool::validate_transaction`: ML-DSA-44, UOV by `F1` reference,
Falcon-512, `PQKeySet` 242, the `SetManifest` 253 envelope, the three amendment gates) had been tested offline only, on
transactions xrpld had applied in earlier runs (`tests/pq_verify.rs`, `tests/pq_uov.rs`, `tests/pq_falcon.rs`). This
drill runs every transaction of a live private network through the mempool at the moment it is submitted, against that
network's state, and compares the verdict with xrpld's.

## 1. How the mempool reads another network's state: `examples/pq_mempool_check.rs`

The mempool reads its state through `pq::read_state` (the reader `pq::set_state_reader` installs) and its amendments
through `amendment_guard::enabled()`. `live_viewer` wires both to the engine's own RocksDB and native shadow, which
follow mainnet only, so nothing in the engine could read a test network's state. The new example (feature `pq`, no
new dependency) does it over the network's admin JSON-RPC:

| What the mempool asks for | Where the example gets it |
|---|---|
| an entry by its 32-byte key (`PQPublicKey`, `FeeSettings`, an `AccountRoot`) | `ledger_entry {"index", "binary": true}` in the ledger pinned for the check, handed over as the binary bytes, as RocksDB hands them; `entryNotFound` is "not found" |
| the amendments (`Quantum`, `QuantumUOV`, `QuantumFalcon`, `OnChainManifests`) | that ledger's `Amendments` object, given to `amendment_guard::observe` as the native shadow gives it the object of each ledger it reads. No `XRPL_FEATURE_*` variable may be set (the tool refuses to start): each would force its amendment on |
| the network ID (`SetManifest` envelope) | `--network-id`, else the server's `network_id` (`pq::set_network_id`) |
| the profile (numbers and meanings) | `--profile alphanet` (`pq::force_profile`) or `XRPL_PQ_PROFILE`; a private network of AlphaNet's code runs under 24199, which names no profile (`uov-2026-12-08.md` §3) |

Each check pins one ledger: `validated` (the newest validated ledger, the closest thing to the state the engine
holds) or `current` (xrpld's open ledger, which the engine does not have, recorded to show what an open ledger would
change). It then calls `validate_transaction` itself, the function `live_viewer` and the RPC `submit` call, and
records the verdict, the reason and every state read. It submits nothing and writes nothing.

```sh
cargo build -p xrpl-node --features pq --example pq_mempool_check
pq_mempool_check --rpc http://127.0.0.1:15921 --network-id 24199 --profile alphanet < requests.jsonl
# one request per line: {"id": "...", "blob": "<hex>", "ledgers": ["validated", "current"]}
```

## 2. The run

Three xrpld of XRPLF `xrplf/alphanet-uov-falcon` @`8b755aec22` (sha256 `e9f62ece…f05f`), localhost only, network
24199, validators on UOV tokens; `Quantum`, `QuantumUOV`, `QuantumFalcon`, `OnChainManifests` and `BatchV1_1` from
genesis; every transaction signed by the SDK's `pq_referee` (`pq/algorithms` @`f5244e2`). A second short network with
none of the four post-quantum amendments ran a few of the same transactions. The engine: this branch at `9e099efd`
plus the example (debug build, sha256 `517d87d3…`).

The mapping from xrpld's answer to the verdict that agrees was written before the run (lab write-up, "The mapping").
Results, on the validated ledger at the moment of submission:

| Network | Transactions compared | Agree | Known differences | Mismatches |
|---|---|---|---|---|
| amendments on | 57 (plus 3 `Batch` inner transactions, which never travel alone) | 48 | 9 | **0** |
| amendments off | 11 | 10 | 1 (a secp256k1-signed `PQKeySet` with a UOV `PQKeySignature`: `temDISABLED` in xrpld's preflight, `Valid` here) | **0** |
| **both** | **68** | **58** (85 %) | **10** | **0** |

Before the amendments the gates agreed: an ML-DSA-44 key and a Falcon key refused (xrpld's words, "Invalid signature.",
AUF `apply.cpp:149-157`; the engine names the amendment), a UOV reference refused ("Transaction signs with a UOV
reference before QuantumUOV.", `apply.cpp:183-186`, the same words here), and a canonical `SetManifest` envelope refused
for now ("An amendment this SetManifest needs is not enabled.", `apply.cpp:142-143`; `Held` here).

The known differences, each predicted by the mapping:
- **The mempool verifies no multi-signature and no role signature**, for any key type (`catchup-2-2026-12-08.md` §7):
  a forged Falcon multi-signer and a forged ML-DSA-44 `BatchSigner` are `Valid` here, `invalidTransaction` in xrpld.
- **The engine has no open ledger**: a UOV payment sent right after its key's `PQKeySet` was applied in xrpld's open
  ledger is `Held` (`terNO_PQ_KEY`) here; the same check against the open ledger says `Valid`.
- **Outside the mempool's check**, pre-existing and not post-quantum: no preflight (a forged payment-channel claim
  signature, `temBAD_SIGNATURE`), no fee floor (`telINSUF_FEE_P` at one drop under: a `PQKeySet`, a multi-signed
  payment, a Falcon payment), no account check (`terNO_ACCOUNT` for a `SetManifest` whose master's account does not
  exist), and the mempool's own 10 XRP fee cap (a 10.000001 XRP fee xrpld applied is `Invalid` here).

Everything the mempool does check agreed with xrpld: all three algorithms' signatures, valid and forged (a flipped
byte, a wrong length, a swapped reference, Falcon's unpadded, non-zero-padded and wrong-header forms), `F1` as master
key, regular key and multi-signer resolved from the live `PQPublicKey` entries, an unpublished `F1` held with
`terNO_PQ_KEY`, a forged `PQKeySignature` refused, a `F2` and a UOV key form as `SigningPubKey` refused, and the
`SetManifest` envelope (UOV + UOV and Falcon + Falcon, priced from the live `FeeSettings`, held one drop off).

## 3. What is still open

**2026-12-09:** the three gaps below are closed, but the open ledger and the fee cap, which stay as documented choices
([`mempool-complete-2026-12-09.md`](mempool-complete-2026-12-09.md)); the drill run again: 107 of 109 agree, 2
documented, 0 mismatches.

- The three known gaps above (multi-signature and role-signature verification; an open ledger; fee floor, preflight
  and account checks in the mempool). None is new; the drill measured them live for the first time.
- `amendment_guard::observe` prints its mainnet alarm wording ("enabled on mainnet, not built by the engine") for a
  test network's `Amendments` object: cosmetic, the example's stderr only.
