# Validator-list publisher keys of every type: xrpld and the engine (GAP A, 2026-12-17)

XRPLF's migration page has a row "Validator and list publisher keys". It says "ran" for six key types: secp256k1,
Ed25519, ML-DSA-44, Falcon-512, SHRINCS and UOV. Our engine had verified AlphaNet's real lists, first from a
Falcon-512 publisher and later from a SHRINCS one. It had never seen a list from an ML-DSA-44 or a UOV publisher. This
note closes that gap on a private network of XRPLF's xrpld 5f17c29 (AlphaNet's build).

- §1: which publisher keys xrpld 5f17c29 accepts, and under which amendments, from its code.
- §2: the drill.
- §3: the expected verdicts, committed before the first list is served.
- §4: the results.

Line numbers are those of XRPLF/rippled @5f17c293ab (`3.5.0-alphanet.3+5f17c29`).

## 1. What xrpld 5f17c29 accepts, from its code

A publisher key passes two checks.

**1. The config, at start** (`ValidatorList::load`, `ValidatorList.cpp:264-277`). Each `[validator_list_keys]` entry
must pass `validatorMasterKeyEnabled(key, true, true, true, true, true)`: every key-type amendment is taken as on.
So a server can name a post-quantum publisher before that publisher's amendment is enabled.
- A refused key stops the server. The log says "Invalid validator list publisher key", then "Invalid entry in
  validator configuration." (`Application.cpp:1355-1363`), and the server does not start.
- `validatorMasterKeyEnabled` (`PublicKey.cpp:356-380`) takes secp256k1, Ed25519, ML-DSA-44, Falcon-512, SHRINCS,
  SLH-DSA-SHA2-128s and a UOV validator reference. It refuses ML-DSA-65 and P-256, because `enabledPublicKeyType`
  (`PublicKey.cpp:339-353`) has no arm for either.
- A UOV publisher is named by its 33-byte reference (`F2` ‖ SHA-512Half of the key form), never by its key form.

**2. Each list, when it is applied** (`applyLists` and `applyList`, `ValidatorList.cpp:974-1003, 1157-1233`). The
rules are `getValidatedRules()` (`ValidatorSite.cpp:432-441`): the last validated ledger's rules or, before there is
one, the config's `[features]` (`LedgerMaster.cpp:1606-1616`).
- **Size.** A publisher manifest is at most base64 of 96,000 bytes (`kMaxManifestBase64`). Without QuantumUOV it is
  held to the bound of a listed validator manifest under the same rules (`maxListedValidatorManifestBytes`): 358
  bytes with no key-type amendment, 3,278 with QuantumFalcon alone, 7,616 with Quantum, 11,802 with QuantumShrincs,
  15,928 with QuantumSphincs. A longer manifest is "invalid", unless its master is a UOV key form named by a
  configured reference.
- **Key types** (`manifestKeysEnabled`, `Manifest.cpp:213-243`). The manifest's master key and signing key must each
  be enabled. If one is not, the log says "UNL manifest has a key the rules do not accept" and the list is "invalid".

  | Publisher key | In `[validator_list_keys]` | Its lists are applied |
  |---|---|---|
  | secp256k1, Ed25519 | yes | always |
  | ML-DSA-44 (1,312 bytes) | yes | with Quantum |
  | Falcon-512 (897 bytes) | yes | with QuantumFalcon |
  | SHRINCS (49 bytes) | yes | with QuantumShrincs |
  | SLH-DSA-SHA2-128s (33 bytes, `F5`) | yes | with QuantumSphincs |
  | UOV | yes, by its `F2` reference only | with QuantumUOV. Before it a list is "kept" unapplied (`keepUovList`, `:1472-1538`, once the publisher's keys verify it) and applied when QuantumUOV comes (`rebuildListsForUov`, `:1541-1563`). A UOV master needs a UOV signing key. |
  | ML-DSA-65 | **no**: the server does not start | never. No manifest names an ML-DSA-65 key (`manifestKey`, `Manifest.cpp:74-86`). |
  | P-256 | **no**: the server does not start | never |

- **Later.** A list refused for its publisher's key is not stored. The server reads it again at the site's next
  refresh (default 5 minutes, or the list's `refresh_interval`, 1 minute to 24 hours). Lists stored before Quantum or
  QuantumFalcon are parsed again when those come, but only for the validators the list names.
- **The verdicts** (`ValidatorList::verify`, `:1620-1717`):
  - "untrusted": the master key is not a configured publisher;
  - "invalid": the signature does not verify;
  - "stale": the sequence is below the current list's;
  - "same_sequence": the sequence equals it;
  - "expired": the expiration is not after now;
  - "pending": the list takes effect later.

**The engine** (`unl_verify.rs`, `verify_key_sig`) gates each key type on the same amendment and refuses ML-DSA-65.
Three differences, from reading only (not drilled here):
- **The pin is optional** (`XRPL_UNL_PINNED_KEY`). Unpinned, the engine verifies a list from any publisher. Here it is
  always pinned to the node's configured publishers.
- **It reads the site's `public_key` field** and requires it to name the manifest's master key. xrpld never reads that
  field.
- **The sequence gate is the fetcher's** (`unl_fetch`, `sequence_acceptable`). It takes an equal sequence. xrpld calls
  an equal one "same_sequence" and keeps the list it holds.

## 2. The drill

**The network.**
- Three classic secp256k1 validators of xrpld 5f17c29 on localhost, network 24199, with AlphaNet's 78 amendments of
  L11 (`account-matrix-2026-12-16.md` §2).
- Beside them, four servers that do not validate. Each reads lists from files (`file://` sites):
  - **n4**: peers with the validators and has no `[validators]`, so its trust comes only from lists. Its
    `[validator_list_keys]` are the 7 publishers of §3. Its 28 sites are, in this order: G (7), F (7), W (7), S (7).
    The order is the fetch order (`ValidatorSite::setTimer`, `ValidatorSite.cpp:222-230`, takes the earliest due site), so each S list is read
    after its publisher's G list.
  - **n5**: alone. It has the 7 expiry publishers and their E sites. The expired lists are kept off n4 for a reason:
    with them, 7 of 14 publishers would be unavailable, and xrpld turns off quorum when that many are
    (`calculateQuorum`, `:2114-2163`). n4 must keep validating.
  - **n6**: alone, with `[features]` = the 78 less the six key-type amendments (Quantum, QuantumUOV, QuantumFalcon,
    QuantumShrincs, QuantumSphincs, QuantumMLDSA65). It has the 7 publishers and their G sites. It has no validated
    ledger, so its rules are its `[features]`.
  - **n7**: alone, with an ML-DSA-65 publisher key in `[validator_list_keys]`, to see whether it starts.
  - "Alone" means no peers. Its `[ips_fixed]` is a closed local port, so it never bootstraps from public hubs.

**Publisher keys.** Our SDK makes each publisher's master key and signing key, both of the publisher's type. The
seeds stay in the driver's memory. The types:
- secp256k1, Ed25519, ML-DSA-44, Falcon-512;
- SHRINCS, signing statelessly;
- UOV, named by its `F2` reference, its manifest holding both key forms;
- SLH-DSA-SHA2-128s;
- ML-DSA-65, for n7 only.

There are three publishers of each of the seven types: the main one (n4, n6), a second for W that no server is
configured with, and an expiry publisher (n5).

**The lists.**
- Each is version 1, in the shape `validator-keys sign_list` writes: `public_key`, `manifest`, `blob`, `signature`,
  `version`.
- Each blob lists the three validators by master key. Classic seed validators have no manifest, so none is listed.
- Our SDK signs every list with a new `pq_referee vl-sign` command (SDK `pq/lattice`, red then green). For each of the
  seven types:
  - **G**: sequence 10, expiring in 7 days.
  - **F**, a flipped byte: the main publisher's list at sequence 11, with one blob byte flipped after signing.
  - **W**, the wrong publisher: a genuine list at sequence 12 from the second publisher, which no server is configured
    with.
  - **S**, a stale sequence: the main publisher's genuine list at sequence 9, read after G.
  - **E**, expired: the expiry publisher's genuine list at sequence 10, which expired an hour before it is served.
- No document has a `refresh_interval`, so each site is read again only after 5 minutes. The verdicts are read once
  every site has been read once, before any second read.

**xrpld's view.**
- For each site, `validator_list_sites` gives `last_refresh_status`.
- `validators` gives `publisher_lists` and the trusted keys.
- `server_info` gives `validator_list` and n4's validated ledger.
- On n7, the exit and the log.

**The engine's view.**
- `pq_vl_check` is a new engine example, red then green. It runs `unl_verify::verify_vl_at` on each document, in the
  order a node reads them. The pin is that node's publisher keys, under the AlphaNet profile and that node's
  amendments.
- Then it applies the fetcher's sequence gate per publisher (`sequence_acceptable`).
- It sorts each verdict into one of xrpld's words: accepted, invalid, untrusted (not a pinned publisher), expired,
  stale. It also prints the engine's own reason.

## 3. Expected verdicts (written before the first list is served)

| Document | Types | xrpld | Engine |
|---|---|---|---|
| G on n4 | all 7 | accepted | accepted |
| F on n4 | all 7 | invalid (the signature) | invalid (blob signature) |
| W on n4 | all 7 | untrusted | untrusted (not pinned) |
| S on n4 | all 7 | stale | stale (sequence gate) |
| E on n5 | all 7 | expired | expired |
| G on n6, no key-type amendment | secp256k1, Ed25519 | accepted | accepted |
| G on n6 | ML-DSA-44, Falcon-512, SHRINCS, SLH-DSA | invalid: over the 358-byte bound, before the key check | invalid (the manifest does not verify) |
| G on n6 | UOV | kept (applied once QuantumUOV comes) | not applied (invalid). The engine verifies again at its next fetch. |
| ML-DSA-65 list | | n7 refuses its config and does not start | invalid (no manifest names an ML-DSA-65 key) |

What each count means:
- **49 documents**: n4's 28, n5's 7, n6's 7 and the ML-DSA-65 list served to n7.
- **"Agree"**: the engine's word equals xrpld's for that document. n6's UOV list pairs "kept" with the engine's
  "invalid", because neither applies it.
- **The SDK** refuses to sign the ML-DSA-65 list unless told `--unchecked`. The drill makes that list with
  `--unchecked`, and only for the two refusals above.
- **n4** trusts the three validators, each named by 7 lists against a threshold of 4 (7 / 2 + 1), and keeps
  validating ledgers.
- **n5 and n6** never validate; they only read lists.

## 4. Results (run 2026-12-17 03:57 UTC, on the build machine)

**43 of 43 documents went as §3 expected, and on all 43 the engine agreed with xrpld.**

A correction to §3: it says "49 documents", but the parts it lists (28 + 7 + 7 + 1) add up to 43. That was an
arithmetic slip. All 43 were served, and no verdict in §3 changed.

| Document | Node | secp256k1 | Ed25519 | ML-DSA-44 | Falcon-512 | SHRINCS | UOV | SLH-DSA |
|---|---|---|---|---|---|---|---|---|
| G | n4 | accepted | accepted | accepted | accepted | accepted | accepted | accepted |
| F (flipped byte) | n4 | invalid | invalid | invalid | invalid | invalid | invalid | invalid |
| W (wrong publisher) | n4 | untrusted | untrusted | untrusted | untrusted | untrusted | untrusted | untrusted |
| S (stale sequence) | n4 | stale | stale | stale | stale | stale | stale | stale |
| E (expired) | n5 | expired | expired | expired | expired | expired | expired | expired |
| G, no key-type amendment | n6 | accepted | accepted | invalid | invalid | invalid | kept / invalid | invalid |

Each cell is xrpld's word, and the engine gave the same word. The one exception is n6's UOV cell: xrpld kept the
list for QuantumUOV and the engine called it invalid. §3 counts that pair as agreeing, because neither applies the
list.

**What each server did.**
- **n4**:
  - read all 28 sites;
  - trusted the 3 validators, with validation quorum 3;
  - reached state `full` and validated ledger 19;
  - showed `validator_list` with 7 lists, status `active`.
  
  Its log names each refusal, 7 times each:
  - "Invalid signature in manifest from publisher" (F);
  - "UNL manifest is signed by an unrecognized publisher key" (W);
  - "Ignored 1 stale validator list(s)" (S).
- **n5**: applied the 7 expired lists ("Applied 1 expired validator list(s)"). It trusted no validator, so its
  quorum was off (4294967295). Every publisher showed `available: false`.
- **n6**:
  - applied the secp256k1 and Ed25519 lists.
  - Logged "UNL manifest exceeds maximum size" 4 times and ignored the ML-DSA-44, Falcon-512, SHRINCS and SLH-DSA
    lists as invalid. This is the size bound of §1: 358 bytes without Quantum, checked before the key.
  - For the UOV list, logged "Kept a list from uov publisher … until QuantumUOV is enabled".
  
  The engine refused those five lists for a different reason, "publisher manifest: master signature invalid". The
  key type is not enabled under n6's amendments, so the engine never reached the size question. The verdicts are
  the same; the reasons are not.
- **n7**: did not start. Exit 255, with:
  - `ValidatorList:ERR Invalid validator list publisher key: …`
  - `Application:FTL Invalid entry in validator configuration.`
  
  This is the config-load refusal of §1: `enabledPublicKeyType` has no arm for ML-DSA-65. The engine also called
  the ML-DSA-65 list invalid.
- **Our SDK** refused the ML-DSA-65 list without `--unchecked`: "an ML-DSA-65 key is an account key: no manifest
  holds one (Manifest.cpp:83-85)".

**Sizes** (bytes, from the G lists; seq 10; one signing each):

| Publisher type | Master key | Publisher manifest | List signature | Document | Signing time |
|---|---|---|---|---|---|
| secp256k1 | 33 | 222 | 70 | 1,022 | 2 ms |
| Ed25519 | 33 | 208 | 64 | 994 | 2 ms |
| ML-DSA-44 | 1,312 | 7,482 | 2,420 | 17,960 | 6 ms |
| Falcon-512 | 897 | 3,144 | 666 | 7,838 | 41 ms |
| SHRINCS (stateless) | 49 | 11,668 | 5,777 | 27,732 | 579 ms |
| UOV (F2 reference; the manifest holds both forms) | 33 | 93,474 | 135 | 125,488 | 28 ms |
| SLH-DSA-SHA2-128s | 33 | 15,794 | 7,856 | 37,358 | 464 ms |
| ML-DSA-65 (n7 only, `--unchecked`) | 1,952 | 10,540 | 3,309 | 25,098 | 6 ms |

The UOV publisher manifest (93,474 bytes) is under xrpld's 96,000-byte bound, `kMaxManifestBase64`. It is far over
every bound without QuantumUOV, which is why xrpld keeps the list rather than applying it.

**Not drilled:** the three engine differences of §1 (the optional pin, the `public_key` field, the equal sequence).
Every document here had an S sequence below G's, so the equal-sequence case did not arise.

**Builds.**
- xrpld `0.0.0-dev+5f17c29`, sha256 `e68e3674bf9c3797…`.
- SDK `pq_referee` with `vl-sign`, sha256 `438715e5d97865d9…`.
- Engine `pq_vl_check`, sha256 `2a1cd5f163e85a7e…`.

**Suites after the code changes:**
- Engine `pq_vl_check` tests: red 0/4, green 4/0.
- Engine pq suite: 2589 passed, 0 failed, 7 ignored. Default suite: 2429 passed, 0 failed, 6 ignored. Both are
  unchanged, and the default build is unchanged.
- SDK `vl-sign` tests: red, with 2 of 7 (pq) and 4 of 16 (all features, release) failing. Green: 7/0 and 16/0.
  - SDK workspace default: 1710 passed, 0 failed, 2 ignored, unchanged.
  - fmt and clippy (`-D warnings`) are clean.

**Records** are in the lab:
- `privnet/drill-lists-2026-12-17-publisher-keys.json`;
- the 36 documents and the plan in `privnet/publisher-lists-2026-12-17/`.

No seed or secret is in any of them.
