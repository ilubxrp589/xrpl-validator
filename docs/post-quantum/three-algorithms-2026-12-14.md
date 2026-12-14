# ML-DSA-65, SLH-DSA-SHA2-128s and SHRINCS in the engine (branch `pq/algorithms`): 2026-12-14

**Branch:** `pq/algorithms` (TEST BRANCH, not for merge). **Feature:** `pq`, off by default; without it the engine is
unchanged. **Status:** §1–§6 written before any run; §7, the results of Phase C (build and tests), after it; §8, Phase D
(AlphaNet's live traffic); §9.1, Phase E's expected verdicts, written and committed before that run; §9.2-§9.3,
its results; §10, Q4 (every key type): the rule, the change and its tests, the drill.

AlphaNet (network 24100) has run `3.5.0-alphanet.3+5f17c29` since 2026-12-13. That build adds three algorithms, each
behind its own amendment, all three enabled on AlphaNet:

| Algorithm | xrpld's key type | Amendment | ID (SHA-512Half of the name) |
|---|---|---|---|
| ML-DSA-65 (FIPS 204) | `MLDSA65` | `QuantumMLDSA65` | `87F1A4985BEF4FA70ABFAE6DEA5C9A5253EBD2820A075CF4DA4DF9EF80A0C24E` |
| SLH-DSA-SHA2-128s (FIPS 205) | `Sphincs` | `QuantumSphincs` | `6204441C29CB39B9D3CE30B1BCFAE31AC4DE9E37D968C5045F92CD3007648223` |
| SHRINCS (draft BIP, `shrincs-rs`) | `Shrincs` | `QuantumShrincs` | `D95A1651167EC3C34C8B603B850C710B85EAA88FEF207D8405097064FE760B89` |

The engine verified ML-DSA-44, Falcon-512 and UOV. It knew none of these three, and AlphaNet's six validators and
its list publisher all sign with **SHRINCS** now, so the engine could not follow AlphaNet at all (§1).

**The rules followed** are those of the xrpld AlphaNet runs: XRPLF/rippled at `5f17c293ab9a84bf7057388e1e1af7321a7593e3`
("X"; its tree is the `alphanet` compose head `a867de5e6`). Every xrpld citation below is a `file:line` in X. The
lab's specs (`research/rippled-mldsa65-slhdsa-spec.md`, `research/rippled-shrincs-spec.md` in the post-quantum lab)
were the starting point; every rule below was read again at X.

## 1. Before this work (feature `pq` on, `pq/algorithms` @cc614e97)

- A SHRINCS or SLH-DSA proposal or validation fell through to the secp256k1 check: **`Invalid`**, counted as a forgery.
  An ML-DSA-65 one the same.
- AlphaNet's validator list (a SHRINCS publisher, six SHRINCS validators) was **refused**: "manifest: master signature
  invalid".
- A transaction signed with any of the three: "signature verification failed" (`BAD_SIGNATURE`), whatever the
  amendments. The same for a multi-signer, a batch signer, a counterparty or sponsor, and a channel claim.
- A manifest with any of the three keys: refused, under every rule set.

## 2. The byte rules (X)

| Rule | ML-DSA-65 | SLH-DSA-SHA2-128s | SHRINCS |
|---|---|---|---|
| Public key | **1952 bytes**, raw, no header | **33 bytes**: `F5` ‖ 32-byte FIPS 205 key | **49 bytes**: `F7` ‖ 48-byte key |
| Recognised by (`publicKeyType`, `PublicKey.cpp:280-318`) | length 1952 alone (`:314-315`) | length 33 and first byte `F5` (`:293-294`) | length 49 and first byte `F7` (`:311-312`) |
| Signature length | exactly **3309** (`verify_internal` refuses any other) | exactly **7856** (`sphincs_keys.cpp:73-90`) | **548 to 4619** (stateful) or exactly **5777** (stateless) (`shrincs_keys.cpp:75-84`) |
| Mode | pure, empty context (pq-crystals mode 3) | pure, empty context: M′ = `00 00` ‖ M (`slh_verify(…, ctx=nullptr, 0, …)`) | empty context (`shrincs::verify(m, sig, b"", pk[1..])`, `crates/shrincs/src/lib.rs`) |
| Message for a transaction, manifest or list blob (`verify`, `PublicKey.cpp:569-622`, `:611-616`) | the raw data | the raw data | **SHA-512Half(data)** |
| Message for a proposal, validation or handshake (`verifyDigest`, `:411-460`, `:432-437`) | the 32-byte digest | the 32-byte digest | the 32-byte digest |
| Sizes (`PublicKey.h:130-160`) | `kMLDSA65Size` 1952 | `kSphincsSize` 33, sig 7856 | `kShrincsSize` 49, min 548, max stateful 4619, stateless 5777 |
| Amendment (`features.macro:172-174`) | `QuantumMLDSA65` | `QuantumSphincs` | `QuantumShrincs` |

Each amendment is independent: none enables another's keys (`enabledPublicKeyType(slice, rules)`, `:321-337`). The
rules-less `enabledPublicKeyType(slice)` (`:339-353`) refuses all three.

**The code the engine verifies with.** The engine does **not** move to the SDK's newer revision: the SDK branch that
carries these algorithms (`pq/shrincs` @`e8df739`) also changes `address.rs`, `signing.rs`, `secp256k1.rs` and
`dilithium.rs` since the engine's pin `a5cd7d7`, and the default build must not change. Only the verify primitives come
in, each behind `pq`:
- ML-DSA-65: `ml-dsa =0.1.2` (already a `pq` dependency), type `MlDsa65`, `verify_with_context(m, &[], sig)`;
- SLH-DSA: RustCrypto `slh-dsa =0.2.0` (the version the SDK branch pins), `Sha2_128s`, `try_verify_with_context(m, &[], sig)`;
- SHRINCS: `halcyon-xrpl-shrincs` (lib `xrpl_shrincs`) from the SDK at `e8df739`: AppliedPQC's `shrincs-rs` at the
  commit xrpld pins (`4bef57d3b9`), no C, `sha2 0.10` only. The engine calls `xrpl_shrincs::verify(m, sig, b"", pk)`.

The engine's functions put xrpld's own wrappers around these (the length gates, the header byte, SHA-512Half for
SHRINCS data), in `src/pq.rs`, so a wrong length is refused before any decoding, as xrpld refuses it.

## 3. The gates

`pq::quantum_mldsa65_enabled()`, `pq::quantum_sphincs_enabled()` and `pq::quantum_shrincs_enabled()` stand for xrpld's
`rules.enabled(feature…)` in its validated rules, read exactly as `quantum_falcon_enabled()` is: a test's or tool's
force (`pq::force_quantum_mldsa65` and the others), else `XRPL_FEATURE_QUANTUM_MLDSA65=1` /
`XRPL_FEATURE_QUANTUM_SPHINCS=1` / `XRPL_FEATURE_QUANTUM_SHRINCS=1` (standing for `[features]` with no validated
ledger), else the amendment's ID in the Amendments object the native shadow read last. The mempool's amendment names
(`mempool::context::amendment_enabled`) and the amendment guard's names learn the three.

## 4. The mapping (written before any run)

`Unsupported` keeps its meaning from `pq/verify-dilithium`: not checked, not evidence of forgery (a key xrpld refuses
only under the current rules). `Invalid`: malformed, forged, or a key that may never sign this message.

### 4.1 Proposals (`TMProposeSet`) — `consensus/sig_verify.rs::verify_proposal_inner`

| Case | xrpld (X) | Engine |
|---|---|---|
| SHRINCS key, `QuantumShrincs` on | `proposalKeyAndSignatureValid` (`PeerImp.cpp:119-143`): sig 5777, or 548..=4619, else "Proposal: malformed" (charged, `:1982-1987`); then `checkSign` whatever the peer (`:3357-3368`): `verifyDigest(pk, signingHash, sig)` (`RCLCxPeerPos.cpp:43-52`) | the same length rule, then `xrpl_shrincs::verify(signingHash, sig, b"", pk[1..])`: `Valid` / `Invalid` |
| SHRINCS key, `QuantumShrincs` off | `enabledPublicKeyType` → none → `Ed25519` → `default: false` → "Proposal: malformed", charged | **`Unsupported`** (not counted): Falcon's rule before `QuantumFalcon`, kept for the same reason (see §6, Q1) |
| SLH-DSA key, `QuantumSphincs` on | sig exactly 7856, then `verifyDigest` → `sphincsVerify(pk, digest, sig)` | the same: `Valid` / `Invalid` |
| SLH-DSA key, `QuantumSphincs` off | "Proposal: malformed", charged | **`Unsupported`** |
| ML-DSA-65 key, any rules | `enabledPublicKeyType` gives `MLDSA65` or none; neither has a `case`: `default: return false`, "Proposal: malformed", charged | **`Invalid`**: an account key never signs a proposal |
| `PROPOSAL_UNSUPPORTED_HELP` | — | names the two new gated types |

### 4.2 Validations (`TMValidation`) — `consensus/sig_verify.rs::verify_validation_inner`

| Case | xrpld (X) | Engine |
|---|---|---|
| SHRINCS / SLH-DSA key, amendment on | `STValidation` takes the key (`STValidation.h:263-284`); the gate `enabledPublicKeyType(signer, validatedRules)` passes (`PeerImp.cpp:2638-2645`); `isValid` → `verifyDigest(pk, signingHash, sig)` (`STValidation.cpp:102-150`) | `Valid` / `Invalid` by the same check over the signing hash |
| SHRINCS / SLH-DSA key, amendment off | dropped at the gate, charged (`kFeeInvalidData`; its log line still says "Dilithium key before featureQuantum") | **`Unsupported`** (Falcon's rule) |
| ML-DSA-65 key, any rules | `STValidation`'s constructor throws "Invalid public key in validation" (`STValidation.h:280-283`): "Validation: Exception", charged | **`Invalid`** |

### 4.3 Manifests and the validator list — `unl_verify.rs`, `manifests.rs`, `pq.rs`

| Site | xrpld (X) | Engine |
|---|---|---|
| A manifest's key | `manifestKey` (`Manifest.cpp:74-86`): an ML-DSA-65 key is no manifest key ("an account key: no manifest names one"); SHRINCS and SLH-DSA are | `verify_key_sig`: never ML-DSA-65 |
| Keys allowed by the rules | `manifestKeysEnabled` (`Manifest.cpp:213-243`): a SHRINCS key needs `QuantumShrincs`, a SLH-DSA key `QuantumSphincs`, for master and signing key alike | `keys_enabled` (manifests.rs) and `verify_key_sig` (unl_verify.rs): the same |
| The signatures | `Manifest::verify` → `xrpl::verify(st, HashPrefix::Manifest, key, sig)` (`:324-360`): SHRINCS over SHA-512Half(`MAN\0` ‖ fields), SLH-DSA over the raw bytes | the same |
| The list blob's signature | `listSignatureValid` → `xrpl::verify(signingKey, blob, sig)` (`ValidatorList.cpp:66-77`): SHRINCS over SHA-512Half(blob) | the same |
| A listed master key | `parseListEntries` → `validatorMasterKeyEnabled(key, quantum, uov, falcon, shrincs, sphincs)` (`ValidatorList.cpp:87-140`; `PublicKey.cpp:365-380`): SHRINCS waits for `QuantumShrincs`, SLH-DSA for `QuantumSphincs`; ML-DSA-65 never ("Invalid node identity") | `pq::master_key_waits` learns SHRINCS and SLH-DSA; an ML-DSA-65 master is left out as one that never counts |
| The bound of a listed manifest | `maxListedValidatorManifestBytes(quantum, falcon, shrincs, sphincs)` (`Manifest.h:386-399`): 15,928 with `QuantumSphincs`, else 11,802 with `QuantumShrincs`, else 3,278 with `QuantumFalcon` alone, else 7,616 with `Quantum`, else 358 | `pq::max_listed_validator_manifest_bytes`: the same order |
| The bound of a manifest from a peer | `maxManifestBytes(rules)` (`Manifest.cpp:293-298`): 96,000 with `QuantumUOV`, 7,616 with `Quantum`, else 358; **the three new amendments do not change it** | unchanged (see §6, Q3) |
| A publisher's manifest | kept unapplied until its keys are enabled (`ValidatorList.cpp:1228`) | the list is refused; the next fetch tries again (as for UOV, Falcon) |
| `SetManifest`'s manifest | `checkManifestAuthority` (`apply.cpp:102-112`): `deserializeManifest` and `verify` with every compiled algorithm, no amendment read; ML-DSA-65 still no manifest key. Preflight (`SetManifest.cpp:246-261`): the peer bound and `validatorKeysEnabled` (temMALFORMED) | `verify_set_manifest_manifest`: SHRINCS and SLH-DSA known on AlphaNet's profile, verified with no amendment read; ML-DSA-65 refused |

### 4.4 Peers — `peer/handshake.rs`

| Case | xrpld (X) | Engine |
|---|---|---|
| Node identity of any of the three | `Handshake.cpp:288-310`: a node key is secp256k1, Dilithium (with `Quantum`) or Falcon (with `QuantumFalcon`); any other type "Unsupported public key type". `NodeIdentity` makes only secp256k1 or Falcon node keys; a SHRINCS or SLH-DSA validator keeps a secp256k1 node identity | refused under every rule set, with that reason; a 33-byte `F5` token now says so rather than failing the signature check |
| Squelch of a validator key | `squelchValidatorKeyValid` → `validatorMasterKeyEnabled(key, rules)` (`PeerImp.cpp:145-149`) | no squelch handling in the engine: nothing to change |

### 4.5 Transactions — the mempool (`mempool/validate.rs`, `pq_tx.rs`, `sign.rs`, `preflight.rs`)

| Site | xrpld (X) | Engine |
|---|---|---|
| Gates, before any signature is checked | `checkValidity` (`apply.cpp:117-240`): after the Quantum and Falcon gates, `shrincsGatesSignature` (`:160-161`), `sphincsGatesSignature` (`:164-165`), `mldsa65GatesSignature` (`:168-169`), each `!rules.enabled(feature) && pq::signsWith…(tx)` (`:354-370`): "Invalid signature.", no verdict cached (`sigBadIsFinal`, `:264-279`) | three gates in the same order, in both paths (`validate.rs` and `pq_tx::validate`), each refusing with a named reason (`"SHRINCS key before QuantumShrincs"`, and the two others) |
| Which keys a gate looks at | `pq::signsWith…` (`STTx.cpp:467-496`) through `forEachSigningPubKey`: the transaction's own key, each `Signers` entry, `CounterpartySignature` and `SponsorSignature` with their `Signers`, each `BatchSigners` entry with its `Signers` | `pq_tx::json_signature_keys`, which the Quantum and Falcon gates already use |
| The transaction's own signature | `STTx::checkSign` → `verifyAnyKey` (`STTx.cpp:538-560`): `enabledPublicKeyType(key, rules)`, then `verify(PublicKey(key), data, sig)`; `data` = `STX\0` ‖ signing fields | `validate.rs`'s dispatch: ML-DSA-65 and SLH-DSA over the raw `STX\0` ‖ fields, SHRINCS over the signing hash; a bad one `BAD_SIGNATURE` |
| Multi-signers, batch signers, counterparty, sponsor | the same `verifyAnyKey` with their data (`SMT\0` ‖ fields ‖ account, `BCH\0` ‖ …) | `pq_tx::verify_any_key`, which `sign.rs` calls for every one of them |
| `PaymentChannelCreate` `PublicKey` | `!enabledPublicKeyType(PublicKey, rules)` → `temMALFORMED` (`PaymentChannelCreate.cpp:96-97`) | **new, narrow**: a channel key of the three before its amendment → `temMALFORMED` (an ML-DSA-65 key with `QuantumMLDSA65` is allowed, as in xrpld). The engine had no check of this field at all (§6, Q4) |
| `PaymentChannelClaim` signature | `CLM\0` ‖ channel ‖ amount, `verify(pk, msg, sig)` (`PaymentChannelClaim.cpp:102-109`): `temBAD_SIGNATURE` | `preflight::claim_key_verifies` learns the three: SHRINCS over SHA-512Half(msg) |
| `AccountSet` `MessageKey` | a non-empty key whose type `enabledPublicKeyType(…, rules)` refuses: `telBAD_PUBLIC_KEY` (`AccountSet.cpp:143-150`) | **new, narrow**: a message key of the three before its amendment → refused with `telBAD_PUBLIC_KEY` (§6, Q4) |
| `SetManifest` envelope | the `canonical_envelope` typed-master check: a SetManifest's master key is a manifest key | the three: SHRINCS and SLH-DSA allowed as for `manifestKey`; ML-DSA-65 never |
| Cluster trust of a transaction | `PeerImp.cpp:1445-1456`: a cluster peer's word never stands in for a post-quantum signature (`hasPostQuantumSignature`, which counts the three) | the engine trusts no cluster: nothing to change |

### 4.6 Numbering

AlphaNet's live `server_definitions` hash to `42FEACC3…AEA7`. That is the SDK's bundled AlphaNet set (`3E5A4A09…8E2B`,
which the engine uses for `Profile::AlphaNet`) plus one field, `ConfidentialAdds` (UInt8, 245), from
`ConfidentialTransferLattice`. None of the three algorithms needs a new field or type: their keys and signatures travel in
the existing `SigningPubKey`, `TxnSignature`, `PublicKey`, `Signature` and `MasterSignature` blobs. **Decision: the
numbering does not change.** A private network of X uses its own `server_definitions` through `XRPL_DEFINITIONS`, as
before. A transaction carrying `ConfidentialAdds` is refused as a field the engine does not know: a numbering item, not
a post-quantum one, and outside this work (§6, Q5).

### 4.7 What is not touched

The default build, mainnet, `live_viewer`, and every rule of ML-DSA-44, Falcon-512 and UOV. Nothing is deployed.

## 5. The test plan (written before any run)

**Phase B (offline, in the suite):**
1. Unit tests in `pq.rs`: the three amendment IDs equal SHA-512Half of their names; each recogniser's exact bytes
   (1952; 33 + `F5`; 49 + `F7`; neighbours refused); each length gate's edges (3308/3309/3310; 7855/7856/7857;
   547/548/4619/4620/5776/5777/5778); the forces and the environment.
2. `tests/pq_three_algorithms.rs`:
   - recorded AlphaNet transactions (`tests/vectors/pq_alphanet_three_2026-12-14.json`: 102 blobs from the lab's three
     drills of 2026-12-13/14, with xrpld's answers; public chain data, no seeds), judged with the amendments on: every
     transaction xrpld accepted passes every signature check here (with no ledger state, the engine stops later, at the
     account), every forgery xrpld refused is refused here at its signature; then with each amendment off, every
     transaction with a key of that type refused by its gate;
   - AlphaNet's live validator list (fetched once, saved with its SHA-256 and the fetch time): all **15** signatures
     verify (the publisher's two, the blob's, and two for each of the six validators), with `QuantumShrincs` on; with it
     off the list is refused and every master waits; tampered copies (a flipped bit in each signature, a cut signature, a
     wrong key header) refused;
   - proposals and validations signed here with known keys (SLH-DSA, SHRINCS stateless and stateful) Valid; a flipped
     byte, a cut signature, a wrong length, a wrong header, a changed SHRINCS leaf index Invalid; amendment off
     Unsupported; ML-DSA-65 Invalid under every rule set;
   - manifests: SHRINCS and SLH-DSA by their amendment; ML-DSA-65 refused always; the listed bounds;
   - the handshake: all three node identities refused;
   - channels and `MessageKey`.

**Phase C (the build machine):** the whole suite with and without `pq`, counts before (`cc614e97`) and after.

**Phase D (drafted, not run now): AlphaNet listener, about 30 minutes, read-only.** `pq_peer_listen` taught the three
(`--algo shrincs`, `--algo slh-dsa`), connected to AlphaNet as a peer with a secp256k1 node key. Expected: every
proposal and validation of the six SHRINCS validators `Valid`, from keys the list names; each SHRINCS manifest a peer
sends accepted (`QuantumUOV` is on there, so the peer bound is 96,000); with the engine's `QuantumShrincs` forced off,
the same messages `Unsupported`; a flipped byte `Invalid`; no `Invalid` on genuine traffic. Pass: zero divergences.

**Phase E (drafted, not run now): a private network of X.** Three X validators (SHRINCS validator keys) and the engine
beside them, network ID 24199, `XRPL_DEFINITIONS` from the network's own `server_definitions`:
- **Net 1, the three amendments on.** Expected before the run: every proposal and validation `Valid`; every manifest
  accepted; recorded transactions of each algorithm `Valid` in the engine and applied by X. Forgeries, each sent to both
  X and the engine, each expected refused by both at its signature: a flipped byte; a cut signature; a wrong length
  (one byte added); a wrong key header (`F5`↔`F7`); a SHRINCS signature whose leaf index was changed; a payment whose
  amount was changed after signing.
- **Net 2, the three amendments off.** Expected: X refuses every transaction of the three with "Invalid signature."
  (the gates) and the engine with the gate's named reason; proposals and validations of SHRINCS validators `Unsupported`
  in the engine (X: not validating with them); an ML-DSA-65 manifest refused by both under both nets.

## 6. Open questions

- **Q1.** Before its amendment, X charges a peer for a SHRINCS or SLH-DSA proposal or validation ("malformed"); the
  engine calls it `Unsupported`, not counted and not a forgery, as it does for Falcon before `QuantumFalcon`. The
  engine has no peer charges, so nothing differs on the wire; only the word differs. Kept.
- **Q2.** X's validators sign proposals and validations with stateless SHRINCS (5777 bytes), yet X accepts the stateful
  lengths (548..=4619) there too. The engine accepts exactly what X accepts.
- **Q3.** The bound of a manifest **from a peer** (96,000 / 7,616 / 358) does not know the three amendments: on a network
  with `QuantumShrincs` but without `QuantumUOV`, a SHRINCS validator's manifest (6,511 bytes on AlphaNet) is over the
  bound from peers and can reach other servers only through a list. The engine follows X. Worth telling XRPLF?
- **Q4.** `PaymentChannelCreate`'s `PublicKey` and `AccountSet`'s `MessageKey` are refused by X for **any** key type the
  rules do not enable. The engine checked neither field before; this work adds the check for the three algorithms only.
  Whether to add the full `enabledPublicKeyType` check for every key type is a separate change. (Tested: §7.1.)
  **Answered in §10 (2026-12-14): the engine now checks every key type, in both builds and both profiles.**
- **Q5.** `ConfidentialAdds` (§4.6).

## 7. Results (Phase C, 2026-12-14)

Run on the build machine, in two separate checkouts: "before" at `cc614e97` and "after" at this branch. Both use the
lockfile the branch was last tested with (2026-12-09), so the two trees differ in their dependencies only by the two
crates this work adds: `halcyon-xrpl-shrincs` 0.9.2 (the SDK at `e8df739`) and `slh-dsa` 0.2.0.

### 7.1 The whole suite

| `cargo test -p xrpl-node --lib --bins --tests` | before (`cc614e97`) | after |
|---|---|---|
| with `--features pq` | 2,547 passed, **1 failed**, 7 ignored (§7.5) | **2,562 passed, 0 failed**, 7 ignored |
| without `pq` | 2,428 passed, 0 failed, 6 ignored | **2,428 passed, 0 failed**, 6 ignored (unchanged) |

`cargo build -p xrpl-node --features pq --bin live_viewer --examples` and `cargo build -p xrpl-node --bin live_viewer`
both exit 0. No new warnings.

The **14 new tests**: the 6 of `tests/pq_three_algorithms.rs`; 5 in `pq.rs` (the amendment IDs, the key types by their
bytes, the signature lengths, xrpld's own stateful SHRINCS vector, the gates independent of each other); 1 in
`peer/handshake.rs` (no node identity of the three); 1 in `amendment_guard.rs` (the three alarm by name); 1 in
`mempool/preflight.rs` (a channel's `PublicKey` and an `AccountSet`'s `MessageKey` wait for their amendment:
temMALFORMED, and telBAD_PUBLIC_KEY, which the engine holds as it holds every `tel` code). The three lib tests that
set the three switches hold one lock (`pq::THREE_SWITCHES_TEST_LOCK`): the switches are process-wide and the tests run
on several threads.

### 7.2 Recorded AlphaNet transactions: the engine against xrpld

The 102 transactions of the lab's three AlphaNet drills (ML-DSA-65 + SLH-DSA 31, SHRINCS stateless 21, SHRINCS stateful
50), each with xrpld's answer at the time, judged with AlphaNet's amendments on. **102 of 102 agree.**

| xrpld | Transactions | Engine |
|---|---|---|
| `tesSUCCESS` | 87 | `Valid` |
| refused, "invalidTransaction" (forgeries: a flipped byte, a cut signature, a wrong key header, a changed SHRINCS leaf index, an amount raised under the same signature) | 12 | "signature verification failed" |
| `temBAD_SIGNATURE` (channel claims with a flipped claim signature) | 3 | `temBAD_SIGNATURE` |

The signature objects in them: ML-DSA-65 28, SHRINCS 59, SLH-DSA 19. xrpl.js's SLH-DSA payment fixture: its signature
verifies; the engine then holds it `telREQUIRES_NETWORK_ID`, because the fixture carries no `NetworkID` (the rule for a
network above 1024; this fixture was not sent to xrpld).

**Correction to §5:** with no ledger state the engine does not "stop later, at the account". Without a `FeeSettings`
entry it skips the ledger checks, so an accepted transaction is exactly `Valid`, and the test asserts that.

With **each amendment off** and the others on:

| Off | Refused by its gate (xrpld: "Invalid signature.") | Channel key: temMALFORMED | Unchanged |
|---|---|---|---|
| `QuantumMLDSA65` | 28 | 1 | 73 |
| `QuantumSphincs` | 19 | 2 | 81 |
| `QuantumShrincs` | 58 | 4 | 40 |

These are what X's code gives (§4.5); they were not run against xrpld with the amendments off (Phase E, net 2).

### 7.3 AlphaNet's live validator list

Fetched once (2026-12-14T14:14:07Z, SHA-256 `e1c0c153…500931`, saved in `tests/vectors/`): a SHRINCS publisher and six
SHRINCS validators. **All 15 signatures verify** (the publisher's manifest 2, the blob 1, the six validators' manifests
12); 6 entries, each with its signing key; nothing rejected, nothing waiting. Refused: the blob's signature flipped or
one byte short; any manifest's master signature flipped; the publisher's key with another header. With
`QuantumShrincs` off the list is refused and every master waits. Each manifest is 6,511 bytes, inside the listed bound
(11,802 with `QuantumShrincs`; 15,928 with `QuantumSphincs`).

Before this work the engine refused this list outright (§1).

### 7.4 Proposals, validations, manifests

Signed here with known keys (no seeds of any network): SLH-DSA and SHRINCS (stateless 5,777 bytes and stateful)
proposals and validations `Valid`; a flipped byte, a cut signature, a changed SHRINCS leaf index `Invalid`; amendment
off `Unsupported`; ML-DSA-65 `Invalid` under every rule set (never a validator key in X). Manifests by their amendment;
ML-DSA-65 refused always.

### 7.5 The one failure before: a test-order flake, not this work

`pq_uov::referee_uov_transactions_from_xrpld` failed once in the "before" tree's whole-suite run ("batch: left
Invalid(temDISABLED…) right Valid"). Re-run on its own seven times (before ×3 in parallel, before ×1 on one thread,
after ×3): 10/10 every time. The cause, read in the code: `uov_byte_rules_profiles_and_the_amendment` records an
Amendments object without `BatchV1_1` (`amendment_guard::observe`), the file's `reset()` does not clear it and nothing
can, and the referee test then reads `BatchV1_1` as off when the scheduler runs it second. It exists at `cc614e97`, this
work does not touch that file, and it is left as found: a fix (let the tests clear the observed set) belongs on its own
branch.

### 7.6 Not run yet

Phase D (the AlphaNet listener) and Phase E (X's own build and a private network) were drafted in §5. Their results are
§8 and §9.

## 8. Phase D: the engine on AlphaNet's live traffic (2026-12-14)

**What was run.** The engine's listen-only peer (`examples/pq_peer_listen.rs`, now with `--algo shrincs` and the
switches `--quantum-shrincs`, `--quantum-sphincs`, `--quantum-mldsa65`), as on 8 and 13 December: one outbound
connection to AlphaNet's public peer port through the engine's own handshake, a throwaway secp256k1 node identity,
`Crawl: private`. It answers pings and sends nothing else. It checks every proposal and validation with the engine's
code (this branch, feature `pq`, AlphaNet's profile), counts the trusted validators' full validations in the engine's
own tally, and holds every ledger that reached quorum against AlphaNet's public RPC (`compare_ledgers.py`). Every
SHRINCS message is also judged a second time with `QuantumShrincs` the other way, and counted. The validator list comes
from AlphaNet's list site; its publisher key (SHRINCS) is pinned by its SHA-256, as served on 2026-12-14 14:14 UTC
(`tests/vectors/alphanet_vl_2026-12-14.json`).

| | |
|---|---|
| Listener | this branch at `063a97da` plus this commit's listener changes, debug build, sha256 `f1df2cda2e80e395…` |
| Peer | AlphaNet's hub, `3.5.0-alphanet.3+5f17c29`, network 24100; its own node identity is Falcon-512 (897 bytes) |
| AlphaNet at the start | validated ledger 1,109,812; the six validators (`vnode1`-`vnode6`) proposing; every post-quantum amendment enabled in the `Amendments` object (recorded) |
| The list | publisher `F7F4E275ED8B…` (SHRINCS), sequence 1,797,013,071, 6 validators, 0 manifests refused, verified; quorum 5 |
| Runs | **on**: the engine as AlphaNet's rules are (`QuantumShrincs` on), 1,800 s, 16:12-16:42 UTC. **off**: `QuantumShrincs` forced off, 600 s, 16:49-16:59 UTC |

### 8.1 QuantumShrincs on: 6,650 messages, all Valid

Per validator (master key) and message type, as the engine judged them, and the same messages judged with
`QuantumShrincs` off:

| Validator (master) | Signing key | Proposals | Validations | Judged with QuantumShrincs on | Judged with it off |
|---|---|---|---|---|---|
| `F73B48C92299…` | `F7C5BEF1F334…` | 557 | 553 | 1,110 Valid | 1,110 Unsupported |
| `F742DC61BA92…` | `F78A3AF2CAF8…` | 553 | 553 | 1,106 Valid | 1,106 Unsupported |
| `F75198A42FB9…` | `F76E4BDB78FE…` | 558 | 553 | 1,111 Valid | 1,111 Unsupported |
| `F784786C8686…` | `F7C4C7786162…` | 554 | 553 | 1,107 Valid | 1,107 Unsupported |
| `F7C5A6DAFF50…` | `F789366C105E…` | 557 | 553 | 1,110 Valid | 1,110 Unsupported |
| `F7E1EF82982D…` | `F75C2F1B2B49…` | 553 | 553 | 1,106 Valid | 1,106 Unsupported |
| **All six** | | **3,332** | **3,318** | **6,650 Valid, 0 Invalid, 0 Unsupported** | **6,650 Unsupported** |

Every message was signed by the validator's SHRINCS signing key (six distinct keys, each a full `F7` key, none by
reference) and every validation was a full validation. **0 Invalid on genuine traffic: pass.**

- **Forgeries** made from the captured messages: one signature byte flipped in a proposal and in a validation, and a
  proposal's signature one byte short: all three `Invalid`. The same proposal and validation with `QuantumShrincs` off:
  `Unsupported`.
- **The tally**: trusted full validations for 553 ledgers (1,109,813-1,110,365), all 553 reached quorum (5); of the
  551 between the run's edges, all 551 with all six validators.
- **Ledger agreement**: all 553 ledgers the tally validated have the hash AlphaNet's public RPC reports as validated (553 agree, 0 differ, 0 unanswered).
- **Manifests**: one `TMManifests` message, 42 manifests, every one verified by the engine: the six validators'
  SHRINCS/SHRINCS manifests (6,511 bytes each; "Stale", since the list had already given the same sequence) and 36
  more from other AlphaNet nodes, accepted: 6 Falcon-512 (3,168 bytes), 6 ML-DSA-44 (7,506), 6 UOV key forms
  (93,498), 12 secp256k1, 6 Ed25519 masters with secp256k1 signing keys. One `ValidatorListCollection` (the list
  above). Other messages: 1,105 `StatusChange`, 17 `GetLedger`, 12 `Endpoints`. No transactions were relayed to a
  listen-only peer.
- **One check failed, and it was the check that was wrong.** The listener asserted that the peer's own node identity
  was a 33-byte classic key. AlphaNet's hub identifies itself with a Falcon-512 key, and X accepts secp256k1, ML-DSA-44
  and (with `QuantumFalcon`) Falcon-512 node keys (`Handshake.cpp:295-303`); the point of the check is only that a
  SHRINCS key is never one. The check now reads that way; on the recorded identity (Falcon-512, 897 bytes, the session
  signature verified at the handshake) it passes. The binary that ran had the old check, so both runs print it as
  `FAIL` and the listener exits 1; no other check failed.

### 8.2 QuantumShrincs forced off

The engine with `QuantumShrincs` forced off, everything else as AlphaNet has it, 600 s from validated ledger
1,110,503. Expected (§5): the list refused, every SHRINCS message `Unsupported`, none `Invalid`.

- **The list was refused**, before any connection: the publisher's manifest has a SHRINCS master, which these rules do
  not accept. With no list nothing is trusted, so the run has no tally and no ledgers to compare.
- **Every message `Unsupported`**: 2,219 from the same six SHRINCS signing keys, 0 `Invalid`, 0 `Valid`:

  | Validator (master) | Signing key | Proposals | Validations | Judged with it off |
  |---|---|---|---|---|
  | `F73B48C92299…` | `F7C5BEF1F334…` | 184 | 185 | 369 Unsupported |
  | `F742DC61BA92…` | `F78A3AF2CAF8…` | 185 | 185 | 370 Unsupported |
  | `F75198A42FB9…` | `F76E4BDB78FE…` | 185 | 185 | 370 Unsupported |
  | `F784786C8686…` | `F7C4C7786162…` | 185 | 185 | 370 Unsupported |
  | `F7C5A6DAFF50…` | `F789366C105E…` | 185 | 185 | 370 Unsupported |
  | `F7E1EF82982D…` | `F75C2F1B2B49…` | 185 | 185 | 370 Unsupported |
  | **All six** | | **1,109** | **1,110** | **2,219 Unsupported** |

  (The masters are named from the six manifests in the list; with the list refused, the engine itself knew only the
  signing keys.) With nothing trusted, the run judged only one proposal and one validation the other way
  (`QuantumShrincs` on): both `Valid`.
- **Forgeries**: the flipped and the shortened signatures are `Unsupported`, not `Invalid`: the gate comes before the
  signature is read, as in xrpld (`apply.cpp`'s gates; for messages, the key type is refused before verification).
- **Manifests**: the same 42 by gossip. The engine's gossip path (`ManifestCache::apply_gossip`) refused the six
  SHRINCS ones unread, for their keys (X's `validatorKeysEnabled`, `OverlayImpl.cpp:715-719`: skipped, no charge), and
  accepted the other 36. One wording note: the listener's own per-manifest diagnostic, and the list's error, say
  "master signature invalid" for a SHRINCS master under these rules, because the signature check refuses a key type
  the rules do not allow without saying so. The decision is X's; only the text is imprecise.
- The peer-identity check failed here too, for the reason in §8.1; no other check failed.

### 8.3 What Phase D shows

- With AlphaNet's rules the engine verified **every** proposal and validation the six SHRINCS validators sent in 30
  minutes (6,650, 0 `Invalid`, 0 `Unsupported`), counted quorum on every ledger, and agreed with AlphaNet's RPC on
  all 553 ledger hashes. **0 Invalid on genuine traffic: pass**, in both runs.
- With `QuantumShrincs` off it refused the SHRINCS list and judged every SHRINCS message `Unsupported` (never
  `Invalid`), forgeries included; judged the other way, the same messages flip to the other verdict in both runs.
- The one failing check was the listener's own expectation about the hub's node identity; it is corrected in this
  commit. The record of both runs is kept on the build machine, not in the repository (80 MB).

## 9. Phase E: a private network of X

### 9.1 The expected verdicts (written before the run, 2026-12-14)

**The network.** X built here from XRPLF/rippled @5f17c293ab (`3.5.0-alphanet.3+5f17c29`, AlphaNet's build), with
`OnChainManifests` forced supported as AlphaNet's compose builds it. Three validators, every port on 127.0.0.1,
`[peer_private] 1`, network ID 24199, `--quorum 2 --start`, the amendments voted into genesis (`[amendments]`). The
validator keys are made the way AlphaNet's are: SHRINCS validator tokens from XRPLF's validator-keys tool of
`xrplf/alphanet-shrincs-validator-keys` @3bcfc371 (`create_keys --key-type shrincs`, then `create_token`: a SHRINCS
master key that signs statefully, a SHRINCS signing key that signs statelessly), run with `[validator_key_type] shrincs`.
Every transaction is signed by our SDK's `pq_referee` (`pq/shrincs` @e8df739, features
`falcon,mldsa65,slhdsa,shrincs,shrincs-leaf-file`, told the network with `--profile alphanet --network-id 24199`).

**Each transaction**, as in the 12-08 mempool drill: first the engine's mempool verdict (`examples/pq_mempool_check`,
feature `pq`, profile AlphaNet, the amendments read from the network's validated ledger, no `XRPL_FEATURE_*` set),
against the newest validated ledger; then xrpld's answer (`submit` on n1's admin port) followed to its final result.
The two are compared by the 12-08 mapping (applied or queued ↔ `Valid`; refused at ingress, `tem` or `tef` ↔
`Invalid`, with xrpld's code when the engine names one; `ter`/`tel` ↔ `Held`), plus one row added here: **`submit
{manifest}` refused by the RPC itself** (`invalidParams`, "The manifest does not parse or verify, or it has no canonical
Fee.", `Submit.cpp:116-130`: X builds no transaction) ↔ `Invalid` on the envelope the driver built. **Pass: 0
mismatches against the tables below.** A difference counts as known only if a row here predicts it; none does.

**One engine change before the run.** Reading X's `SetManifest::preflight` for these tables (`SetManifest.cpp:244-260`)
showed two checks the engine did not make on a `SetManifest` envelope: the manifest within the peer bound
(`maxManifestBytes`) and every key of a type the rules enable (`validatorKeysEnabled`), else `temMALFORMED`. The engine
took such an envelope whenever its signatures verified. Added on AlphaNet's profile, with a test that fails without it
(`set_manifest_envelopes_of_the_three`); rows Q5 and Q6 below expect the engine with it.

Accounts, made by the SDK, funded from genesis: **MA, MB** ML-DSA-65; **SA, SB** SLH-DSA; **HA** SHRINCS, signing
statelessly (5,777 bytes); **LB** SHRINCS with a leaf file, signing statefully (548 bytes and up); keys without an
account of their own: **K1** SLH-DSA, **K2** ML-DSA-65, **K3** SHRINCS (leaf file); classic **CA, CB** secp256k1
(net 2). "tes" is `tesSUCCESS`; "never validated": not in any validated ledger once its `LastLedgerSequence` passed.

#### Net 1: the three on (with Quantum, QuantumUOV, QuantumFalcon, OnChainManifests, BatchV1_1)

| Row | Transaction | X: submit → final | Engine |
|---|---|---|---|
| A1-A8 | fund MA, MB, SA, SB, HA, LB and the two SetManifest masters (Q1, Q2) from genesis (secp256k1) | tes → tes | `Valid` |
| P1 | Payment MA → SA, ML-DSA-65 (1,952-byte key, 3,309-byte signature) | tes → tes | `Valid` |
| P2 | Payment SA → HA, SLH-DSA (33, 7,856) | tes → tes | `Valid` |
| P3 | Payment HA → MB, SHRINCS stateless (49, 5,777) | tes → tes | `Valid` |
| P4 | Payment LB → MA, SHRINCS stateful (leaf 0) | tes → tes | `Valid` |
| R1, R2 | MA sets K1 (SLH-DSA) as regular key; a payment from MA signed by K1 | tes → tes, tes → tes | `Valid`, `Valid` |
| R3, R4 | SA sets K3 (SHRINCS); a payment from SA signed by K3 statefully (K3's leaf 0) | tes → tes, tes → tes | `Valid`, `Valid` |
| R5, R6 | HA sets K2 (ML-DSA-65); a payment from HA signed by K2 | tes → tes, tes → tes | `Valid`, `Valid` |
| M1 | MB's SignerListSet: MA (ML-DSA-65), SB (SLH-DSA), LB (SHRINCS), quorum 3 | tes → tes | `Valid` |
| M3 | forgery: M2 with SB's `Signer` signature one byte flipped (sent before M2) | invalidTransaction → never validated | `Invalid` |
| M2 | Payment from MB multi-signed by MA, SB and LB (stateful) | tes → tes | `Valid` |
| B1 | Batch, outer ML-DSA-65 (MA), BatchSigner SLH-DSA (SA), 2 inner payments | tes → tes (inners tes) | `Valid` |
| B2 | Batch, outer SHRINCS stateful (LB), BatchSigner ML-DSA-65 (MB) | tes → tes | `Valid` |
| B4 | forgery: B3 with its BatchSigner signature one byte flipped (sent before B3) | invalidTransaction → never validated | `Invalid` |
| B3 | Batch, outer SLH-DSA (SB), BatchSigner SHRINCS stateless (HA) | tes → tes | `Valid` |
| C1 | PaymentChannelCreate SA → MA, channel key SLH-DSA | tes → tes | `Valid` |
| C2 | forgery: MA claims C1 with the SLH-DSA claim signature one byte flipped | temBAD_SIGNATURE → never validated | `Invalid` (temBAD_SIGNATURE) |
| C3 | MA claims 2 XRP of C1 with the genuine claim signature | tes → tes | `Valid` |
| C4, C5 | channel MB → SB with an ML-DSA-65 key; SB claims 2 XRP | tes → tes, tes → tes | `Valid`, `Valid` |
| C6, C7 | channel LB → MA with a SHRINCS key; MA claims 2 XRP with LB's stateful claim signature | tes → tes, tes → tes | `Valid`, `Valid` |
| X1-X4 | forgeries of G1 (ML-DSA-65 payment): a byte flipped; signature cut by one byte; one byte added (3,310); amount raised by one drop under the same signature | invalidTransaction → never validated | `Invalid` |
| X5-X9 | forgeries of G2 (SLH-DSA): flipped; cut; one byte added (7,857); key header `F5` → `F7`; amount raised | invalidTransaction → never validated | `Invalid` |
| X10-X14 | forgeries of G3 (SHRINCS stateless): flipped; cut; one byte added (5,778); key header `F7` → `F5`; amount raised | invalidTransaction → never validated | `Invalid` |
| X15-X17 | forgeries of G4 (SHRINCS stateful): flipped; leaf index changed; amount raised | invalidTransaction → never validated | `Invalid` |
| G1-G4 | the four genuine payments the forgeries were made from (sent after them) | tes → tes | `Valid` |
| Q1 | `submit {manifest}`: SHRINCS master + Falcon-512 signing key, at the canonical fee | tes → tes | `Valid` (the SDK's identical envelope) |
| Q2 | `submit {manifest}`: SLH-DSA master + Falcon-512 signing key | tes → tes | `Valid` |
| Q3 | `submit {manifest}`: Q1's manifest with its master key replaced by an ML-DSA-65 key | invalidParams (the RPC builds nothing) | `Invalid` (the driver's envelope: "not canonical") |
| Q4 | the same envelope as Q3, `submit` as a blob | invalidTransaction ("Manifest-authorized envelope is not canonical") → never validated | `Invalid` (the same words) |

In Q3 and Q4 the signatures no longer cover the bytes. Neither side gets that far: X refuses the key type first
(`manifestKey`, `Manifest.cpp:83-85`; `manifestMasterKey`, `SetManifest.cpp:118-120`), and so does the engine
(`canonical_envelope`, `pq_tx.rs`).

**The validators' own messages (V).** `pq_peer_listen --algo shrincs` joins n1 as a peer for about ten minutes, with the
three validators' manifests (`--manifests`, from their tokens' public part):
- every proposal and validation is from a SHRINCS key of one of the three validators, and every one is `Valid`;
- each is also judged with `QuantumShrincs` off, and is `Unsupported` then;
- a flipped byte is `Invalid`, and so is a signature one byte short;
- the manifests n1 gossips (`TMManifests`) are accepted, because `QuantumUOV` is on (bound 96,000).

Pass: 0 `Invalid` on genuine traffic, and each of the three validators seen.

#### Net 2: the three off (Quantum, QuantumUOV, QuantumFalcon, OnChainManifests and BatchV1_1 on)

Three classic validators (secp256k1, `[validation_seed]`; with `QuantumShrincs` off a SHRINCS validator's manifest is
refused, so none can validate here).

| Row | Transaction | X: submit → final | Engine |
|---|---|---|---|
| A | fund MA, SA, HA, LB, CA, CB from genesis | tes → tes | `Valid` |
| N1 | Payment, ML-DSA-65 (MA) | invalidTransaction ("Invalid signature.", the gate) → never validated | `Invalid` ("ML-DSA-65 key before QuantumMLDSA65") |
| N2 | Payment, SLH-DSA (SA) | the same | `Invalid` ("SLH-DSA-SHA2-128s (sphincs) key before QuantumSphincs") |
| N3 | Payment, SHRINCS stateless (HA) | the same | `Invalid` ("SHRINCS key before QuantumShrincs") |
| N4 | Payment, SHRINCS stateful (LB) | the same | `Invalid` ("SHRINCS key before QuantumShrincs") |
| N5 | CA sets K1 (SLH-DSA) as regular key (an account ID; no key in it) | tes → tes | `Valid` |
| N6 | Payment from CA signed by K1 | invalidTransaction (the gate) → never validated | `Invalid` (QuantumSphincs) |
| N7 | CA's SignerListSet: MA and CB, quorum 2 (account IDs) | tes → tes | `Valid` |
| N8 | Payment from CA multi-signed by MA (ML-DSA-65) and CB (secp256k1) | invalidTransaction (the gate sees the `Signers`) → never validated | `Invalid` (QuantumMLDSA65) |
| N9 | Batch, outer CB (secp256k1), BatchSigner HA (SHRINCS) | invalidTransaction (the gate sees the `BatchSigners`) → never validated | `Invalid` (QuantumShrincs) |
| N10-N12 | PaymentChannelCreate by CB with channel key SLH-DSA; SHRINCS; ML-DSA-65 | temMALFORMED → never validated | `Invalid` (temMALFORMED) |
| N13, N14 | AccountSet by CB with `MessageKey` a SHRINCS key; a SLH-DSA key | telBAD_PUBLIC_KEY → never validated | `Held` (telBAD_PUBLIC_KEY) |
| Q5 | `submit {manifest}`: SHRINCS master + Falcon-512 signing key | temMALFORMED (preflight: `validatorKeysEnabled`) → never validated | `Invalid` (temMALFORMED: the manifest's keys) |
| Q6 | `submit {manifest}`: SLH-DSA master + Falcon-512 signing key | temMALFORMED → never validated | `Invalid` (temMALFORMED) |
| Q7 | `submit {manifest}`: an ML-DSA-65 master (as Q3) | invalidParams | `Invalid` |

#### Net 3: Q3, the bound of a manifest from a peer

The same three SHRINCS validators. Expected from X's code (`maxManifestBytes`, `Manifest.cpp:293-298`, does not read the
three amendments; `OverlayImpl::onManifests` holds a peer's manifest to it):

| Net | Amendments at genesis | Peer bound | The validators' manifests (≈6.5 kB) | Expected |
|---|---|---|---|---|
| 3a | QuantumShrincs alone | 358 | over it | each node refuses the others' manifests from its peers, so it knows no signing key but its own. Their proposals and validations are untrusted, and **the network does not form** (as with Falcon on 12-09) |
| 3b | QuantumShrincs + Quantum | 7,616 | under it | the network forms (control) |
| 3c | QuantumShrincs + QuantumUOV | 96,000 | under it | the network forms (control) |

Recorded for each: whether the nodes reach `proposing` with validated ledgers, `validators` (trusted keys), and the
log lines that name a manifest (verbatim, counted). In 3a the engine's listener joins n1 for a few minutes with the same
switches (`--quantum-shrincs on --quantum-uov off --quantum off`), no `--manifests`. Expected: its gossip path
(`ManifestCache::apply_gossip`, bound `pq::max_manifest_bytes`, X's) refuses every SHRINCS manifest n1 sends, unread
(`refused_unread`), as n1 refuses them from its peers.

### 9.2 Results (2026-12-14, 18:32-19:04 UTC)

**0 mismatches.** Every row went as §9.1 predicted, on both sides, and no difference needed explaining:

| Net | Rows | Checked by both | xrpld as §9.1 | Engine as §9.1 | Agree | Mismatches |
|---|---|---|---|---|---|---|
| 1: the three on | 63 (57 submitted, the 6 inner transactions of three `Batch`es) | 57 | 63/63 | 57/57 | 57 | **0** |
| 2: the three off | 23 | 23 | 23/23 | 23/23 | 23 | **0** |
| **Both** | **86** | **80** | **86/86** | **80/80** | **80** | **0** |

By algorithm (a row counts for each algorithm that signs any part of it; the rows checked by both):

| Algorithm | Net 1: rows, applied / refused, all agree | Net 2: rows, all refused, all agree |
|---|---|---|
| SHRINCS (stateless and stateful) | 22: 12 / 10 | 4 |
| ML-DSA-65 | 20: 12 / 8 | 3 |
| SLH-DSA-SHA2-128s | 19: 11 / 8 | 3 |
| Falcon-512 (the SetManifest signing keys) | 4: 2 / 2 | 3 |
| secp256k1 | 8: 8 / 0 | 15: 8 applied (funding, and the two classic controls N5, N7), 7 refused |

- **Net 1.** Each algorithm signed in every role and xrpld applied it: single signature, regular key, multi-signature,
  a `Batch` (outer signature and `BatchSigner`s), channel create and claim, SHRINCS stateless and stateful (the leaf
  file signed 6 transactions for LB and 1 for K3). SetManifest with a SHRINCS master (7,406-byte manifest) and an
  SLH-DSA master (9,469 bytes) applied, and both envelopes were byte for byte the SDK's. All 17 forgeries (X1-X17: a
  flipped byte, a cut, an added byte, the F7 header changed to F5, a changed leaf index, an amount raised under the
  signature) were refused by xrpld (`invalidTransaction`, never validated) and judged `Invalid` by the engine, as was
  the ML-DSA-65 manifest (Q3 `invalidParams`, Q4 `invalidTransaction`; the engine: "Manifest-authorized envelope is
  not canonical"). The channel claim with a bad signature (C2) was `temBAD_SIGNATURE` on both sides.
- **Net 2.** Each gate, in every role, refused as X's `apply.cpp` refuses it (`invalidTransaction`), and the engine
  gave the gate's reason ("SHRINCS key before QuantumShrincs" ×3, ML-DSA-65 ×2, SLH-DSA ×2); a channel key of the
  three was `temMALFORMED` on both sides (×3); a MessageKey of the three `telBAD_PUBLIC_KEY` ↔ `Held` (×2);
  SetManifest with a SHRINCS or an SLH-DSA master `temMALFORMED` ↔ `Invalid` with the same code (Q5, Q6, the check
  added in `063a97da`; xrpld logged "SetManifest: manifest keys not accepted under these rules." 16 times), and the
  ML-DSA-65 manifest `invalidParams` (Q7).
- **The validators' own messages (net 1, row V).** The engine's listener on n1 for 600 s: 569 proposals and 564
  validations from the three SHRINCS validators, **1,133 `Valid`, 0 `Invalid`**, every validation a full one, ledgers
  5-192 from each; a flipped or shortened signature `Invalid`, the same messages with `QuantumShrincs` off
  `Unsupported`. The three manifests it received by gossip were held already (`Stale`).
- **Isolation.** Every socket of every node, before and after each run, on 127.0.0.1 (0 others); every node stopped
  by its own PID at the end of each run; no xrpld left running.

**Two corrections to the harness before net 1 ran, neither after a submission:**
1. XRPLF's validator-keys tool prints a note after the token, with its own `[validator_key_type]` example; the script
   copied it into the configuration, and xrpld refused to start ("it names more than one key type"). The script now
   copies the token only.
2. The nodes had the amendments in `[amendments]` (the votes, so genesis holds them) but not in `[features]`. Until it
   has a validated ledger, X's rules are `Rules(config().features)` (`LedgerMaster.cpp:1606-1616`), so each node held
   its peers' 6,439-byte SHRINCS manifests to 358 bytes ("Malformed manifest #1", kept as evidence), learnt no
   signing key but its own, and the network never validated a ledger. With both sections, as in the Falcon run of
   2026-12-09, it formed in 39 s. §9.1 named `[amendments]` only; this is the one change to its setup.

Also unlike §9.1's setup line: the build reports `0.0.0-dev+5f17c29`, not `3.5.0-alphanet.3+5f17c29`. It is the same
commit, whose tree is the tree of AlphaNet's compose head `a867de5e6` (`a91d9378c370`); built without AlphaNet's version
stamp, X's `cmake/XrplVersion.cmake` names it `0.0.0-dev+<rev>`. The validator tokens hold SHRINCS/SHRINCS manifests of
6,439 bytes (AlphaNet's are 6,511, with a domain): master signature 548 bytes (stateful), signing signature 5,777.

| Binary | sha256 |
|---|---|
| xrpld 5f17c29 | `e68e3674bf9c3797e46ccba65e2cbcb6848e3638fb2b025c2bbc0904acf7e555` |
| validator-keys @3bcfc371 | `c2f197ec1532acf3d336436739d82e3ebb24f32910b075addef512b06c712305` |
| `pq_referee` (SDK `pq/shrincs` @e8df739) | `05b76edc8c3deddf…` |
| `pq_mempool_check` (this branch with `063a97da`) | `e3ddc0119732cfe9…` |
| `pq_peer_listen` (as §8) | `f1df2cda2e80e395…` |

### 9.3 Q3: answered

**Yes: with `QuantumShrincs` alone, X refuses a SHRINCS validator's manifest from a peer for its size, and the
validators never form a network.** Net 3, the same three SHRINCS validators, `[features]` and `[amendments]` both set:

| Net | Amendments | Peer bound | Formed? | Validated ledger | Signing keys each node knew | Each node's log |
|---|---|---|---|---|---|---|
| 3a | QuantumShrincs | 358 | **no, not in 240 s** | **0 on every node** | **its own only** (3 trusted) | `Malformed manifest #1: <its peer's 6,439-byte manifest>` per peer manifest; no other manifest error |
| 3b | + Quantum | 7,616 | yes, in 38 s | 13 when stopped | 3 | `AcceptedNew` ×3, `Stale` copies |
| 3c | + QuantumUOV | 96,000 | yes, in 40 s | 13 when stopped | 3 | `AcceptedNew` ×3, `Stale` copies |

In 3a every node kept `proposing` alone (`last_close.proposers` 0, 15 s rounds) with no handshake failure and no
`ERR` line; it trusts all three masters but cannot tie a peer's validation to one, so it counts only its own (quorum
2). The cause is the one found for Falcon on 2026-12-09: `OverlayImpl::onManifests` parses a peer's manifest within
`maxManifestBytes(rules)` (`OverlayImpl.cpp:711`), and `maxManifestBytes` (`Manifest.cpp:293-298`) reads only
`QuantumUOV` (96,000) and `Quantum` (7,616), else 358, though X has `kMaxShrincsManifestBytes = 11802`
(`Manifest.h:302`) and uses it for validator lists (`maxListedValidatorManifestBytes`, `Manifest.h:380-395`). The
`TMManifests` message bound (`PeerImp.cpp:246-255`) is (300 + 300) × (358 + framing), so the message itself passed and
each manifest was refused alone. AlphaNet enables `QuantumUOV`, so it is not affected. The engine's listener on n1 with
3a's rules (120 s) refused the one manifest n1 sent, unread (`apply_gossip`: received 1, `refused_unread` 1), as n1
refused its peers'. The evidence is kept with the records (`q3-2026-12-14-three.json` in the lab draft).

## 10. Q4: every key type, as X's `enabledPublicKeyType` (2026-12-14)

Q4 (§6) asked whether the engine refuses a key of a type the rules do not enable wherever X does. `b56b22e9` did it
for the three algorithms only. This section reads the rule and every caller again, for every key type, and closes the
gap. §10.1-§10.4 and the change were written and tested before the drill; §10.5, the drill's expected verdicts, was
committed before its first submission; §10.6, its results, after it.

### 10.1 The rule

`publicKeyType(slice)` names a key by its shape (`PublicKey.cpp:279-318`). `enabledPublicKeyType(slice, rules)`
(`:320-336`) returns nullopt for a type the rules do not enable:

| Key type | Shape (`publicKeyType`) | Enabled under X's rules (AlphaNet's profile) | Under `xrplf/quantum` @683bd971f0 (the quantum profile) | Without feature `pq` (mainline `develop` b099b259f) |
|---|---|---|---|---|
| secp256k1 | 33 bytes, `02`/`03` (`:287-288`) | always | always | always |
| Ed25519 | 33 bytes, `ED` (`:284-285`) | always | always | always |
| ML-DSA-44 | 1312 bytes (`:300-302`) | `Quantum` (`:324`) | `Quantum` | never |
| UOV validator reference | 33 bytes, `F2` (`:290-291`) | **never**: `KeyType::UOV` is nullopt under every rule set (`:324`) | never | never |
| UOV account reference | 21 bytes, `F1` (`:296-298`) | **never** (`:324`) | never | never |
| UOV key form | 46,593 bytes, `F0 01`: no case | **never** (`:317`) | never | never |
| P-256 | 65 bytes, `F6` (`:305-306`) | `Passkey` (`:325`) | never | never |
| Falcon-512 | 897 bytes, `09` (`:308-309`) | `QuantumFalcon` (`:327-328`) | never | never |
| SHRINCS | 49 bytes, `F7` (`:311-312`) | `QuantumShrincs` (`:329-330`) | never | never |
| SLH-DSA-SHA2-128s | 33 bytes, `F5` (`:293-294`) | `QuantumSphincs` (`:331-332`) | never | never |
| ML-DSA-65 | 1952 bytes (`:314-315`) | `QuantumMLDSA65` (`:333-334`) | never | never |
| anything else | nullopt (`:317`) | never | never | never |

**The profile question.** `xrplf/quantum` is in the tree read here, so its own code was read: at @683bd971f0 the
same three fields call `publicKeyType(key, rules)` (`AccountSet.cpp:146`, `PaymentChannelCreate.cpp:66`,
`PaymentChannelClaim.cpp:80`), which returns the row of its algorithm table for the role `Account` when the rules
enable it (`PublicKey.cpp:201-207`, `KeyAlgorithm.cpp:45`). The table (`key_algorithms.macro:35-68`) has three rows:
secp256k1 and Ed25519 with no amendment, ML-DSA-44 under `Quantum`. The quantum profile now follows that table, not
X's. **Mainline** (`develop` b099b259f, for the build without `pq`): `publicKeyType` knows secp256k1 and Ed25519 only
(`PublicKey.cpp:208-219`), called at `PaymentChannelCreate.cpp:66-67`, `PaymentChannelClaim.cpp:80-81` and
`AccountSet.cpp:145`. Mainline has no `Passkey`.

**AlphaNet has `Passkey` enabled** (its `Amendments` object at ledger 1,109,812, recorded in Phase D), so P-256 keys
are enabled there.

### 10.2 The callers

| Site in X | What X does | The engine before | Now |
|---|---|---|---|
| `AccountSet` `MessageKey` (`AccountSet.cpp:145-149`) | a non-empty key of a type not enabled: `telBAD_PUBLIC_KEY` | the three only (`b56b22e9`); no check without `pq` | **every type**, both builds (`preflight.rs` `key_fields`) |
| `PaymentChannelCreate` `PublicKey` (`PaymentChannelCreate.cpp:96-97`) | `temMALFORMED` | the three only; no check without `pq` | **every type**, both builds |
| `PaymentChannelClaim` `PublicKey`, with a `Signature` (`PaymentChannelClaim.cpp:102-103`, then the signature: `temBAD_SIGNATURE`) | `temMALFORMED` | right on AlphaNet's profile and without `pq`, but for P-256 under `Passkey`: `temMALFORMED` (X verifies it). Under the quantum profile it verified Falcon-512, ML-DSA-65, SLH-DSA and SHRINCS keys (`temBAD_SIGNATURE` or `Valid`) where `xrplf/quantum` says `temMALFORMED` | the same gate first, by profile and build; a P-256 key under `Passkey` is **held** (§10.4) |
| `UNLModify` (`Change.cpp:325-326`) | `tefFAILURE` unless `validatorMasterKeyEnabled` or `enabledPublicKeyType` | a pseudo-transaction: never in the mempool (xrpld will not submit one). The engine's ledger code (`xrpl-ledger` `tx/pseudo.rs`) takes a classic key only. That is mainnet's rule: none of these amendments exists there, and the engine applies mainnet ledgers only | unchanged: does not apply |
| Node identity (`Handshake.cpp:294-303`) | Falcon-512 taken (`enabledPublicKeyType` is nullopt without `QuantumFalcon`); anything not secp256k1 or ML-DSA-44: "Unsupported public key type" | `peer/handshake.rs`: secp256k1; ML-DSA-44 under `Quantum`; Falcon-512 under `QuantumFalcon`; Ed25519 and the three refused; P-256 and UOV are no node key and never verify | matches: unchanged |
| Proposals (`PeerImp.cpp:124`) | by `enabledPublicKeyType(key, rules).value_or(Ed25519)`: secp256k1, ML-DSA-44, Falcon-512, SHRINCS and SLH-DSA, each with its signature length; anything else (Ed25519, P-256, ML-DSA-65, a type not enabled): malformed | `consensus/sig_verify.rs` `verify_proposal`: the same per type (a gated type before its amendment `Unsupported`; Ed25519, P-256 and ML-DSA-65 `Invalid`) | matches: unchanged |
| Validations (`PeerImp.cpp:2641`; `STValidation.h:272-283`) | the constructor throws for any signing key but secp256k1, ML-DSA-44, Falcon-512, SHRINCS, SLH-DSA or a UOV reference; then a type not enabled is dropped and charged | `check_validation_blob`: the same types; Ed25519, P-256 and ML-DSA-65 fall to `Invalid` | matches: unchanged |

The other callers are not these fields: a transaction's own signatures (`STTx.cpp:556`, `PQPublicKey.cpp:405`; the
gates of `b56b22e9` and before), manifests (`Manifest.cpp:233`; `manifests::keys_enabled`) and the `wallet_propose`
RPC (`Wallet.cpp:86`; no engine counterpart).

### 10.3 The change and its tests: red, then green

`mempool/preflight.rs`: `key_type_enabled` (the table above, by build and profile; `Passkey` read from the ledger like
any amendment, so unknown rules refuse nothing), `key_fields` (create and `MessageKey`, both builds; it replaces the
three-only `algo_key_fields`) and, in the claim, the same gate before the signature. Two tests, each written first and
run on the code before the change:

| Test | Build | Answers | Before the change | After |
|---|---|---|---|---|
| `mempool_pq::channel_and_message_keys_of_every_key_type` | `pq` | 12 shapes (the eight types, the three UOV forms, one 33-byte non-key) × 3 fields × 10 rule sets (AlphaNet: all on, each of five gates off alone, `Passkey` off, all off; the quantum profile with and without `Quantum`) = 360 | **FAILED: 128 of 360 differ** | ok, 360 of 360 |
| `mempool_codec::channel_and_message_keys_hold_to_mainline_key_types` | default | 10 shapes × 3 fields = 30 | **FAILED: 16 of 30 differ** | ok, 30 of 30 |

The 128 before: 114 refusals the engine took (`Valid`): every UOV form and the non-key under every rule set; Falcon-512
with `QuantumFalcon` off ("AlphaNet, Falcon-512's amendment off: Falcon-512 in a channel create: want refused, got
Valid", the example the task named); ML-DSA-44 with `Quantum` off; P-256 with `Passkey` off; and, under the quantum
profile, every type outside its table. 8 claims refused by the wrong check (`temBAD_SIGNATURE` for `temMALFORMED`):
Falcon-512 and the three under the quantum profile. 6 P-256 claims under `Passkey` refused as `temMALFORMED`, where X
verifies the signature. The 16 without `pq`: every non-classic shape as a channel key or a `MessageKey`. The new test
replaces the unit test of `b56b22e9` (the three only).

### 10.4 What the engine still does not do

It verifies no P-256 signature, in a claim or anywhere else, and AlphaNet enables `Passkey`. A claim by a P-256 key
under `Passkey` is now held, never relayed: not X's answer (X verifies it), but no longer a final refusal of what X
may accept. A transaction signed by a P-256 key is outside Q4 and not examined here.

### 10.5 The drill's expected verdicts (written and committed before its first submission, 2026-12-14)

Three private networks of X (the binary of §9, sha256 `e68e3674…`), each with three classic secp256k1 validators (the
off run's keys), every port on 127.0.0.1, network 24199, `[features]` and `[amendments]` both set; an amendment not
on is also in `[veto_amendments]` (all seven are `DefaultNo` at X, `features.macro:158-178`, so the veto only rules
out a default vote). The drill (`three_drill.py run --mode kt-off|kt-on|kt-mix --name keytypes`) funds two classic
accounts, CA and CB, from genesis, then for each key form, in this order:

- **C*n***: `PaymentChannelCreate` CA → CB, 10 XRP, `PublicKey` = the key;
- **L*n***: `PaymentChannelClaim` by CB of 1 XRP, `PublicKey` = the key, `Signature` = the key's own claim signature
  (our SDK's `channel-claim`) over its channel, or, when C*n* was refused, over the secp256k1 channel C1 (the type is
  checked before the channel is read). UOV and P-256 have no SDK claim signer: 64 bytes of `AB`;
- **M*n***: `AccountSet` by CA, `MessageKey` = the key.

Keys: secp256k1, Ed25519, ML-DSA-44, Falcon-512, ML-DSA-65, SLH-DSA and SHRINCS from our SDK (`keys-as` of a fresh
seed; every claim signature checked by the SDK's `claim-verify` before it is sent); the two UOV references from our
SDK's `uov-keygen`; P-256: `F6` and 64 random bytes (the shape only: neither side reads more before the signature).
Every transaction is signed by CA or CB (secp256k1); the engine's verdict (`pq_mempool_check`, AlphaNet's profile,
the rules read from the ledger) is taken before xrpld sees the transaction. Cells: xrpld's preliminary result → its
final, then the engine's verdict. Pass = every row as written here: 0 mismatches.

One difference is expected and written down: **L10 in net K-on**, a P-256 claim under `Passkey`. X verifies it (here
a wrong signature: `temBAD_SIGNATURE`); the engine verifies no P-256 signature and holds it (§10.4). Its comparison is
recorded `documented`, as the mapping's other known differences are.

#### Net K-off: every key-type amendment off (and vetoed)

| # | Key form | Rule | C (create) | L (claim) | M (MessageKey) |
|---|---|---|---|---|---|
| 1 | secp256k1 | always | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 2 | Ed25519 | always | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 3 | ML-DSA-44 | Quantum off | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 4 | Falcon-512 | QuantumFalcon off | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 5 | UOV account reference (F1) | never | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 6 | UOV validator reference (F2) | never | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 7 | ML-DSA-65 | QuantumMLDSA65 off | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 8 | SLH-DSA-SHA2-128s | QuantumSphincs off | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 9 | SHRINCS | QuantumShrincs off | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 10 | P-256 | Passkey off | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |

#### Net K-on: all seven on (Quantum, QuantumUOV, QuantumFalcon, QuantumMLDSA65, QuantumSphincs, QuantumShrincs, Passkey)

| # | Key form | Rule | C (create) | L (claim) | M (MessageKey) |
|---|---|---|---|---|---|
| 1 | secp256k1 | always | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 2 | Ed25519 | always | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 3 | ML-DSA-44 | Quantum on | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 4 | Falcon-512 | QuantumFalcon on | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 5 | UOV account reference (F1) | never | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 6 | UOV validator reference (F2) | never | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 7 | ML-DSA-65 | QuantumMLDSA65 on | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 8 | SLH-DSA-SHA2-128s | QuantumSphincs on | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 9 | SHRINCS | QuantumShrincs on | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 10 | P-256 | Passkey on | tesSUCCESS → validated / `Valid` | temBAD_SIGNATURE / `Held:the engine does not verify P-256` | tesSUCCESS → validated / `Valid` |

#### Net K-mix: Quantum, QuantumMLDSA65, QuantumShrincs on; QuantumUOV, QuantumFalcon, QuantumSphincs, Passkey off (and vetoed)

| # | Key form | Rule | C (create) | L (claim) | M (MessageKey) |
|---|---|---|---|---|---|
| 1 | secp256k1 | always | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 2 | Ed25519 | always | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 3 | ML-DSA-44 | Quantum on | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 4 | Falcon-512 | QuantumFalcon off | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 5 | UOV account reference (F1) | never | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 6 | UOV validator reference (F2) | never | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 7 | ML-DSA-65 | QuantumMLDSA65 on | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 8 | SLH-DSA-SHA2-128s | QuantumSphincs off | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |
| 9 | SHRINCS | QuantumShrincs on | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` | tesSUCCESS → validated / `Valid` |
| 10 | P-256 | Passkey off | temMALFORMED / `Invalid:temMALFORMED` | temMALFORMED / `Invalid:temMALFORMED` | telBAD_PUBLIC_KEY / `Held:telBAD_PUBLIC_KEY` |

Each net: 2 fundings (`tesSUCCESS` / `Valid`) and 30 rows; 96 rows in all.

### 10.6 Results (2026-12-14)

**Suites** (the build machine, under the memory and disk guards, nice 19, idle I/O, one job at a time; the tree of
`f7dee398`, checked file by file against it):

| Suite | Before (§7.1) | Now | Why the count moved |
|---|---|---|---|
| `cargo test -p xrpl-node --features pq --lib --bins --tests` | 2,562 passed, 0 failed, 7 ignored | **2,563 passed, 0 failed, 7 ignored** | +1 from `063a97da` (the SetManifest envelope test); this change +1 (`mempool_pq`) −1 (the unit test of `b56b22e9`) |
| `cargo test -p xrpl-node --lib --bins --tests` | 2,428 passed, 0 failed, 6 ignored | **2,429 passed, 0 failed, 6 ignored** | +1 (`mempool_codec`) |

`pq_mempool_check` rebuilt from the same tree (debug, feature `pq`): sha256 `f86d4efda910b1f5…`. Reused unchanged and
hashed again: xrpld 5f17c29 `e68e3674bf9c3797e46ccba65e2cbcb6848e3638fb2b025c2bbc0904acf7e555`, our SDK's
`pq_referee` (`pq/shrincs` @`e8df739`) `05b76edc8c3deddf3f401f060e5f260b55fa99cd70be525a14a7b37b0efdec91`.

**The drill: 96 of 96 as §10.5 wrote, 0 mismatches.** Three nets, one after another (K-off 20:20-20:22 UTC, K-on
20:22-20:25, K-mix 20:26-20:28), each formed with its three classic validators. The `feature` RPC confirmed each
net's amendments before the first submission (all seven off; all seven on; Quantum, QuantumMLDSA65 and QuantumShrincs
alone). Each net: 2 fundings and 30 rows, all 32 as expected on both sides. 95 agree; 1 is the documented
difference written down in advance (L10 in K-on); 0 mismatches. No socket left 127.0.0.1; no record holds a seed.

| # | Key form | K-off: C · L · M | K-on: C · L · M | K-mix: C · L · M |
|---|---|---|---|---|
| 1 | secp256k1 | applied / Valid · applied / Valid · applied / Valid | applied / Valid · applied / Valid · applied / Valid | applied / Valid · applied / Valid · applied / Valid |
| 2 | Ed25519 | applied / Valid · applied / Valid · applied / Valid | applied / Valid · applied / Valid · applied / Valid | applied / Valid · applied / Valid · applied / Valid |
| 3 | ML-DSA-44 | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held | applied / Valid · applied / Valid · applied / Valid | applied / Valid · applied / Valid · applied / Valid |
| 4 | Falcon-512 | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held | applied / Valid · applied / Valid · applied / Valid | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held |
| 5 | UOV account reference (F1) | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held |
| 6 | UOV validator reference (F2) | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held |
| 7 | ML-DSA-65 | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held | applied / Valid · applied / Valid · applied / Valid | applied / Valid · applied / Valid · applied / Valid |
| 8 | SLH-DSA-SHA2-128s | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held | applied / Valid · applied / Valid · applied / Valid | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held |
| 9 | SHRINCS | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held | applied / Valid · applied / Valid · applied / Valid | applied / Valid · applied / Valid · applied / Valid |
| 10 | P-256 | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held | applied / Valid · temBAD_SIGNATURE / Held (documented) · applied / Valid | temMALFORMED / Invalid · temMALFORMED / Invalid · telBAD_PUBLIC_KEY / Held |

Cells: xrpld's answer ("applied": `tesSUCCESS`, in a validated ledger; otherwise its preliminary result, and the
transaction never reached a validated ledger) / the engine's verdict, given before xrpld saw the transaction. The
engine's reasons name xrpld's code (`temMALFORMED: the channel's PublicKey is of a key type these rules do not
enable`, `telBAD_PUBLIC_KEY: the MessageKey is of a key type these rules do not enable`, `temMALFORMED` for a claim).

What it shows:
- **The gates are independent, on both sides.** In K-mix, ML-DSA-44, ML-DSA-65 and SHRINCS keys were applied in all
  three fields while Falcon-512, SLH-DSA and P-256 keys were refused in all three, with their amendments off and
  the others on. The engine read each type's own amendment from the ledger.
- **UOV is never a channel key or a message key in X**, even with `QuantumUOV` on (K-on): both references refused
  in every field, as `enabledPublicKeyType` reads (§10.1).
- **P-256 under `Passkey`** (K-on) is taken as a channel key and as a message key by both. Its claim, with 64 bytes
  that are no P-256 signature, X refused as `temBAD_SIGNATURE`: it read the type as enabled and verified the
  signature. The engine held it (§10.4).
- The claims of refused types named the secp256k1 channel C1; those of our SDK's types carried a real signature by
  their own key over it (UOV and P-256: 64 bytes of `AB`). X refused them all as `temMALFORMED`, by type, before any
  signature or channel check, and so did the engine.

The records (transactions with both answers, metadata and blobs; the ledgers) are in the lab
(`privnet/drill-transactions-2026-12-14-keytypes-{off,on,mix}.json`, `privnet/drill-ledgers-2026-12-14-keytypes-*.json`).
