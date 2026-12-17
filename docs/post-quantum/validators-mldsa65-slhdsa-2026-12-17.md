# Validators on ML-DSA-65 and SLH-DSA: xrpld and the engine (GAP B, 2026-12-17)

XRPLF's migration page runs validators on four post-quantum key types: ML-DSA-44, UOV, Falcon-512 and SHRINCS. It
lists ML-DSA-65 and SLH-DSA only as account keys. Our lab had written that an SLH-DSA validator was possible "by
reading only". The reason given: an SLH-DSA manifest fits the size bound for a peer's manifest only with QuantumUOV,
and AlphaNet has QuantumUOV. This note tries both types on a private network of XRPLF's xrpld 5f17c29 (AlphaNet's
build) with AlphaNet's amendments. Our engine listens beside it.

This goes beyond XRPLF's table. Where xrpld refuses, the refusal is the result, and this note gives the line that
makes it.

- §1: what xrpld 5f17c29 lets a validator be, from its code.
- §2: the drill.
- §3: the expected results, committed before the first validator starts.
- §4: the results.

Line numbers are those of XRPLF/rippled @5f17c293ab (`3.5.0-alphanet.3+5f17c29`).

## 1. What xrpld 5f17c29 lets a validator be, from its code

**How a validator gets its key.** A validator has one of two config sections (`ValidatorKeys.cpp:83-223`):
- `[validation_seed]`: one key, derived from the seed, with no manifest.
- `[validator_token]`: a manifest plus the secret of its signing key.

Either way, `[validator_key_type]` names the type of the signing key. `configuredValidatorKeyType`
(`ValidatorKeys.cpp:30-58`) accepts secp256k1, dilithium (ML-DSA-44), falcon, shrincs and sphincs (SLH-DSA). Any other
type stops the server with "Invalid key type specified in [validator_key_type]: it must be secp256k1 or dilithium".
That message names two types, but the code accepts five.

**ML-DSA-65: no validator, under any amendments.** Every path is closed:
- **`[validator_key_type] ml-dsa-65`** is refused by the check above. `keyTypeFromString` does know the name
  "ml-dsa-65" (`KeyType.h:40`), so this is the type check refusing, not a parse failure.
- **The node identity reads the same section** (`NodeIdentity.cpp:71-79`) and throws the same error.
- **`validation_create`** answers `badKeyType` for ml-dsa-65 (`ValidationCreate.cpp:53-63`).
- **A manifest** cannot name an ML-DSA-65 key: "An ML-DSA-65 key is an account key: no manifest names one"
  (`Manifest.cpp:83-84`). So a `[validator_token]` cannot carry one either; nor is an ML-DSA-65 secret one of the sizes
  `loadValidatorToken` reads (`Manifest.cpp:441-447`).
- **A proposal** signed by an ML-DSA-65 key falls to `default: return false` in `proposalKeyAndSignatureValid`
  (`PeerImp.cpp:119-143`), so it is "malformed".
- **A validation** with an ML-DSA-65 key is not one `STValidation` takes (`STValidation.cpp:106-113`).

The engine agrees, by reading. `sig_verify.rs` calls an ML-DSA-65 proposal or validation Invalid, and `manifest.rs`
refuses the key. Our SDK refuses to sign an ML-DSA-65 manifest unless told `--unchecked` (GAP A).

**SLH-DSA: a validator, under QuantumSphincs.**
- `[validator_key_type] sphincs` is accepted, with either a seed or a token. A token's secret is 64 bytes
  (`SecretKey.h:39`; `ValidatorKeys.cpp:160-162`).
- **Its node identity stays secp256k1** (`NodeIdentity.cpp:71-79`): "a SLH-DSA signature about half a second", too
  slow to sign each peer handshake.
- **Its proposals** must carry a signature of exactly 7,856 bytes (`PeerImp.cpp:138-139`). `RCLCxPeerPos` keeps a
  signature of up to 7,856 bytes (`RCLCxPeerPos.cpp:32-38`).
- **Validations:** `STValidation` takes the key (`STValidation.cpp:106-113`).
- **Trust** follows QuantumSphincs in the previous ledger (`NetworkOPs.cpp:2500-2511`).
- **The size bound on a peer's manifest** (`maxManifestBytes`, `Manifest.cpp:292-298`) is:
  - with QuantumUOV, 96,000 bytes;
  - with Quantum alone, the ML-DSA-44 bound;
  - with neither, the classic one.
  
  An SLH-DSA validator's manifest carries two SLH-DSA keys and two 7,856-byte signatures, about 15.8 KB. So peers
  take it only with QuantumUOV, as the lab wrote. The validator's own token is read with the 96,000-byte default
  (`Manifest.cpp:986-990`).

**No XRPLF tool makes either key.** The XRPLF validator-keys tool we hold (`alphanet-shrincs-validator-keys`
@3bcfc371c1) makes these master keys: ed25519, secp256k1, dilithium, uov, falcon and shrincs. AlphaNet's build does
not carry the tool. No XRPLF branch we have fetched gives it sphincs or ml-dsa-65. So the drill makes each SLH-DSA
token the way the tool would, from two parts:
- **the manifest:** our SDK signs it (`pq_referee vl-sign`, master and signing keys both SLH-DSA);
- **the signing secret:** xrpld's own `validation_create` (`key_type` sphincs) makes it from the same seed.

The SDK and xrpld must then name the same signing key. The drill checks that.

**The 1,024-byte proposal limit.** XRPLF's page says its performance runs "also check the 1,024-byte limit of a
proposal message". It does not say what is measured. We found no such limit in xrpld 5f17c29's code:
- no 1,024 near a proposal in the overlay or consensus code;
- the only size check on a proposal is the signature length above.

We read it as a check in their test harness. This drill records each proposal message's size against 1,024 bytes and
does not judge it.

## 2. The drill

All on the build machine, localhost only. One run of three.sh, mode `vk`, in three phases:

1. **Keys.** A key server, which is a standalone xrpld with no peers and logging at warning, so no RPC call is logged.
   It answers:
   - `validation_create` for ml-dsa-65, once with a seed and once without;
   - `validation_create` for sphincs, with the seed of each validator's master key and signing key.
   
   For each of three validators, our SDK signs the SLH-DSA manifest (sequence 1) from the same two seeds. The driver
   draws the seeds, keeps them in memory, and checks two things:
   - that the SDK's keys equal xrpld's;
   - that no seed or secret reached the key server's logs.
   
   Then it writes each token: the manifest, and the signing secret from `validation_create`.
2. **ML-DSA-65.** Three validators with `[validation_seed]` and `[validator_key_type] ml-dsa-65`, AlphaNet's 78
   amendments, network 24199, each alone. Each is started and given 60 seconds; the drill records its exit and its
   fatal lines.
3. **SLH-DSA.** Three validators with the tokens of phase 1 and `[validator_key_type] sphincs`. They run with
   AlphaNet's 78 amendments (the set of `account-matrix-2026-12-16.md` §2, QuantumSphincs and QuantumUOV among them) in
   `[features]` and at genesis.
   - **Each node's `[validators]`** lists the three master keys.
   - **The engine's listener** (`pq_peer_listen --algo sphincs`, profile alphanet, QuantumSphincs on) joins n1 for 600
     seconds. It is given the three manifests (`--manifests`).
   - **A watcher** samples `server_info` on all three nodes every second, for the same 600 seconds. It records:
     - the validated ledger;
     - the state;
     - the peers;
     - the last round's converge time and proposers.
   - **At the end**, the drill records each node's validated ledgers with their transaction types, the trusted keys,
     and each node's log lines that name a manifest or a malformed proposal.

**The listener's new mode** is `--algo sphincs`, red then green; the code is in the green step. It checks:
- every SLH-DSA proposal and validation;
- that they come from at least three keys;
- a forged copy of each: one flipped signature byte, a proposal signature one byte short, and the same message judged
  with QuantumSphincs off.

It also records the protobuf size of every proposal, validation and manifests message, and of each manifest, by key
type. The size counts the message without its 6-byte frame header.

## 3. Expected results (written before the first validator starts)

**ML-DSA-65**

| What | xrpld | Engine |
|---|---|---|
| `validation_create`, key_type ml-dsa-65 (with a seed, and without) | error `badKeyType` | n/a |
| Three validators, `[validator_key_type] ml-dsa-65` | none starts; the exit names `[validator_key_type]` ("Invalid key type specified in [validator_key_type]: it must be secp256k1 or dilithium") | nothing to listen to |
| A token naming an ML-DSA-65 key | by reading only: refused (§1) | by reading: refused |

**SLH-DSA**

| What | Expected |
|---|---|
| Keys | xrpld's `validation_create` gives the same SLH-DSA public key as our SDK, from the same seed, for all 6 keys (3 masters, 3 signing keys) |
| Logs | no seed and no secret in the key server's logs |
| Tokens | each validator starts with its token. `pubkey_validator` is its SLH-DSA master key; `pubkey_node` is a secp256k1 identity |
| The network forms | each node is proposing with 2 peers, trusts 3 keys and has validated ledger 3 or later within 240 seconds |
| It keeps going | for 600 seconds no stall: validated ledgers keep coming on all three nodes. Each SLH-DSA signature takes about half a second, so a round takes longer than with classic keys. We measure it and predict no figure. |
| Manifests | each about 15.8 KB, under the 96,000-byte bound with QuantumUOV. Peers take them, and the engine verifies all three |
| Proposals | each signature is 7,856 bytes, so every proposal message is about 7.9 KB, over 1,024 bytes. xrpld has no 1,024-byte limit in code, so it takes them |
| Validations | each about 8 KB |
| The engine | every SLH-DSA proposal and validation Valid, from 3 keys. A flipped signature byte: Invalid. A proposal signature one byte short: Invalid. The same proposal and validation judged with QuantumSphincs off: Unsupported |

What each count means:
- **"Valid"** means the engine's own check (`verify_proposal`, `verify_validation_blob`) verified the SLH-DSA
  signature over the signing hash. No result is taken from xrpld.
- **"No stall"** means no gap of 60 seconds or more between validated ledgers on any node.

## 4. Results (run 2026-12-17 04:23 UTC, on the build machine)

**24 of 25 rows went as §3 expected.** The one that did not is the drill's own mistake, explained below.
- **ML-DSA-65:** xrpld 5f17c29 cannot run an ML-DSA-65 validator.
- **SLH-DSA:** three validators formed a network, validated ledgers 4 to 181 in 600 seconds with no stall, and our
  engine verified every proposal and validation.

**ML-DSA-65**
- **`validation_create` with key_type ml-dsa-65:** with a seed and without, it answered `badKeyType` (error code 76,
  "Bad key type.").
- **The three validators** (`[validator_key_type] ml-dsa-65`) each exited with code 1 within the minute, logging
  `Application:FTL Invalid key type specified in [validator_key_type]: it must be secp256k1 or dilithium`.

  The limit is `configuredValidatorKeyType` (`ValidatorKeys.cpp:30-58`), which is reached at startup. Behind it are
  the gates of §1, read but not reachable here:
  - the manifest (`Manifest.cpp:83-84`);
  - the token's secret sizes;
  - the proposal's `default: return false`.
  
  So the result is that xrpld does not run one. That is by design: its code calls ML-DSA-65 "an account key".

**SLH-DSA**

| What | Result |
|---|---|
| Keys | for all 6 keys (3 masters, 3 signing keys), xrpld's `validation_create` gave the same SLH-DSA public key as our SDK from the same seed |
| Key server logs | none of the 19 seeds and secrets handled was in its logs; after it stopped, none of the 3 token secrets |
| Manifests | 15,794 bytes each (two 33-byte `F5` keys, two 7,856-byte signatures). Every node logged "Manifest: AcceptedNew" for all three, and each knew 3 signing keys. The engine verified all three |
| Identity | each `pubkey_validator` is its 33-byte `F5` master key. Each `pubkey_node` is a 33-byte secp256k1 key (`02`/`03`) |
| The network formed | n1 was proposing with 2 peers and validated ledger 4 after 40 s; n2 and n3 within a second of it. Each trusted 3 keys, with validation quorum 2 (`--quorum 2`, as in every run of this lab) |
| It kept going | all three validated ledgers 4 to 181 in 600 s, each ledger seen by all three. Gaps between validated ledgers: p50 3.0 s, p95 4.0 s, max 4.0 s (sampled each second, so ±1 s). Converge time p50 2.385 s, max 2.405 s, with 2 proposers (the other two). No stall. No "malformed", charge, ERR or FTL line in any node's log |
| The same ledgers | ledgers 4 to 181 have the same hash on all three nodes (178 of 178) |
| Transactions | none in any ledger. During the run no validator wrote its manifest to the ledger, though OnChainManifests is on |
| Proposal messages | 7,970 bytes each (protobuf, no frame header); all 535 over 1,024 bytes |
| Validation messages | 8,022 bytes each (531) |
| Manifests message | one TMManifests with the three manifests: 47,400 bytes |
| The engine | 535 distinct proposals and 531 distinct validations from the 3 keys, every one Valid. Forgeries: a flipped signature byte in a proposal and in a validation, Invalid; a proposal signature one byte short, Invalid; the same proposal and validation judged with QuantumSphincs off, Unsupported. The listener's 10 checks all passed (exit 0) |

**The odd row: "the same ledgers on all three", 178 of 180.** The drill asked every node for ledgers 2 to 181, but
the nodes' validated history begins at ledger 4. So the answers for 2 and 3 had no ledger, and the drill counted them
against the network. The 178 ledgers the nodes hold agree everywhere. The row stays in the record as it ran.

**The 1,024-byte check.** Every SLH-DSA proposal message was 7,970 bytes, so all were over 1,024. xrpld took them all;
it has no such limit (§1). An ML-DSA-44 proposal carries a 2,420-byte signature, so it too is over 1,024 bytes as a
whole message. XRPLF's page does not say what its 1,024-byte check measures, nor how each key type fared on it, so we
draw no comparison.

**What this run does not show.** It was one 10-minute run, with three validators on one machine and no transaction
load. It shows three things:
- SLH-DSA validators work in xrpld 5f17c29 under AlphaNet's amendments;
- their manifests pass the 96,000-byte bound;
- our engine verifies their traffic.

It does not show how SLH-DSA validators perform under load, or against classic keys on the same hardware; GAP D
measures that. It did not time xrpld's SLH-DSA signing directly. The converge time above includes it.

**Builds**
- xrpld `0.0.0-dev+5f17c29`, sha256 `e68e3674bf9c3797…`.
- SDK `pq_referee` (`vl-sign`, `uov-keygen`), sha256 `438715e5d97865d9…`.
- Engine listener `pq_peer_listen` with `--algo sphincs`, sha256 `deef74b17982b457…`.

**Suites after the code change**
- The listener's own tests: red, 2 passed and 3 failed (the three new tests); green, 5 passed.
- clippy on the listener gave no new warning.
- Engine pq suite: 2589 passed, 0 failed, 7 ignored. Default suite: 2429 passed, 0 failed, 6 ignored. Both are
  unchanged, and the default build is unchanged, because the listener needs the `pq` feature.

**Record** in the lab: `privnet/drill-validators-2026-12-17-mldsa65-slhdsa.json`. It holds no seed or secret. Keys
appear only as short prefixes.
