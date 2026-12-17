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
