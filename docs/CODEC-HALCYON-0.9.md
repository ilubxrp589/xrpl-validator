# The codec switch: the SDK's published core (halcyon-xrpl-core 0.9) — 2026-12-09

**Branch:** `codec/halcyon-0.9`, from `faffe5e` (main, deployed: cycle 198, soak #72 clean). **Status:** ready for a deploy
cycle; not merged, not deployed, not pushed. James asked for it on 2026-12-09: "fix the MPT, use the newer sdk reader".

## In short

| | |
|---|---|
| Codec | `xrpl-core = { version = "0.9", package = "halcyon-xrpl-core" }` from crates.io (lib `xrpl_core`), in place of the path dependency on the forked 0.1 codec (`../XRPL Rust SDK`, deployed from branch `validator-k256-vault` @48828ff, definitions sha256 `e14d41af6005`). Its definitions are rippled 3.5.0's, embedded in the crate (`xrpl_core::codec::definitions::DEFINITIONS_JSON`) |
| Regressions | Every group of regressions the 2026-12-09 attempt found on the post-quantum branch that applies to `main` (1-5 and 7; 6 is post-quantum numbering), and one more the full suite found here, fixed in the engine, none by weakening a test (§3). The worst: `canon_for_encode` re-spelled the base-10 MPT amounts as hex, which 0.9 reads back as base 10, silently writing other numbers into ledger state |
| MPT fix | Ported from `pq/algorithms` d7286d7e without its post-quantum parts: a transaction's own signature is checked over its bytes; a field the engine cannot read is refused as xrpld refuses it; RPC `submit` answers that, and a bad signature, `invalidTransaction` exactly as xrpld 3.5.0 does (§4) |
| Gate | Final run, on the build machine with gate198's commands and `cargo +1.94.0`, faffe5e beside it: GREEN 36/36 ok both; SUITES **3,643 → 3,659** passed (+16 new tests), **0 failed** both; PORT 1,012/0 both; clippy **141 → 141** (the same findings); release `state_replay` built; `--features ffi` type-checks (§7) |
| Signatures | **Byte-identical to `faffe5e`**: 2,288 full signed validations of 286 real mainnet ledgers (3 voting), 160 handshake proofs with their headers, 160 Ed25519 signatures and 8 manifests, 8 test seeds, old tree against new (§6a); a committed test pins three seeds' signatures; a released xrpld 3.5.0 accepts the switched engine's handshake (§6) |
| Drill | Private network of the released xrpld 3.5.0, 24 transactions each judged by the engine after and before the switch: **24/24 agree with xrpld after, 24/24 as expected**; `MaximumAmount` of 7, 16, 19 and 3 digits `Valid` after (`temMALFORMED`, `sig=FAIL` before); an unknown field refused as xrpld refuses it (the old engine called it `Valid`); 50 ledgers replayed, whole state, every one `MATCH` xrpld's account hash (§7) |
| SDK bug found | 0.9.0 (and 0.9.1's source) reads and writes `ConfidentialOutstandingAmount` as hex; rippled 3.5.0 renders and parses it base 10. Not on mainnet; reported, not fixed here (§5) |
| The cycle | Cycle 199, after the validator session's "m3060 clear" (the no-xrpld launcher's shakedown) and James's tap. Ship the branch's `Cargo.lock`; crates.io (or a vendored copy) on the build box and m3060; drop the SDK_SRC/definitions checks; adapt RED; run a full-state codec census once; the cold-start drill after it covers the mirror build's audit and the peer catch-up (§8) |

## 1. What changed

Ten commits on `faffe5e` (listed at the end). In files:

- **The dependency** (`Cargo.toml`): `halcyon-xrpl-core` `"0.9"` from crates.io; the lock pins 0.9.1 (§8).
- **The API port** (§2): 81 mechanical `encode_transaction_json` calls in 62 files (engine, binaries, tests);
  `peer/identity.rs` (signing through the curve functions), `paths.rs`, `validation.rs`, `meta_check.rs`,
  `peer_source.rs` (definitions from the crate), `tests/seed_permissions.rs`.
- **The regressions** (§3): `ledger/canon.rs` (UInt64 fields pass through) and `bin/differential_probe.rs` (no private
  copy of the old table); `tx/credential.rs` (no `Accepted` key); `peer_source.rs` (`TransactionResult` by name);
  `native_apply.rs` (one test fixture rippled could not hold).
- **The MPT fix** (§4): `mempool/stobject.rs` (new), `mempool/validate.rs`, `mempool/mod.rs`, `rpc/handlers.rs`;
  RPC `submit` answers a bad signature as xrpld does (`7c1319a`).
- **Tests** (§7): `canon::uint64_tests`, `mempool::validate` (the not-signing set), `mempool::stobject` (the reader),
  `tests/mempool_checks.rs`, `tests/codec_corpus.rs`, `tests/node_signatures.rs` (all new).
- **Drill tools**: `examples/mempool_check.rs`, `examples/handshake_check.rs` (new).
- This file, and the signing-evidence harness beside it (`docs/codec-halcyon-0.9/`, §6a; not built into the engine).

Nothing else: no engine rule, no transactor, no consensus code changed, apart from what the regressions name.

## 2. The API port

The 0.9 core's API differs from the 0.1 codec's in five places the engine uses:

| 0.1 | 0.9 | Where |
|---|---|---|
| `encode_transaction_json(json, for_signing: bool)` | `encode_transaction_json(json)`; `encode_for_signing(json)` returns `STX\0` and the signed fields | 81 calls with `false`, mechanical; the one `true` (the mempool) is gone (§4) |
| `secp256k1::derive_keypair` / `ed25519::derive_keypair` → `(Vec<u8>, Vec<u8>)` | the secret is `Zeroizing<Vec<u8>>` | tests only; deref coercion covers every site |
| `Seed { bytes, key_type }`, `seed.bytes` | `Seed::from_bytes(bytes, key_type)`, `seed.as_bytes()` | `peer/identity.rs`, `paths.rs`, `tests/seed_permissions.rs` |
| `Keypair { public_key, private_key, key_type }` (fields) | accessors `public_key()`, `private_key()`, `key_type()` | `peer/identity.rs` |
| `Keypair::sign(message)`: Ed25519 over the message, secp256k1 over the message **taken as the digest** (padded or cut to 32 bytes, k256 0.13's `bits2field`) | gone. `Keypair::sign_message` hashes a secp256k1 message itself (SHA-512Half), so it is **not** a drop-in: mapped onto it, every handshake and validation signature would sign SHA-512Half of the digest | `NodeIdentity::sign`/`verify` now call `xrpl_core::crypto::secp256k1::{sign, verify}` on a `&[u8; 32]` digest (rippled's `signDigest` takes a `uint256`), `master_sign` calls `ed25519::sign` on the message. Same bytes as before (§6) |

`meta_check.rs` and `peer_source.rs` read the definitions through `include_str!("../../../../XRPL Rust SDK/tests/vectors/definitions.json")`;
they now read `xrpl_core::codec::definitions::DEFINITIONS_JSON`, so the build needs no SDK checkout beside the repository.

## 3. The regressions and their fixes

The attempt on `pq/algorithms` (2026-12-09, `docs/post-quantum/soak-findings-2026-12-09.md` §4 there) switched that
branch to the 0.9 core and found 84 tests that passed before and failed after, in seven groups. Groups 1-5 and 7 are in
code `main` shares; group 6 (post-quantum numbering) does not apply here. Each is fixed in the engine:

| # | Group | Cause | Fix (commit) | Tests that catch it |
|---|---|---|---|---|
| 1 | **MPT amounts written as other numbers** (45 tests there: 33 errors, 12 silent byte differences) | `canon_for_encode` (`xrpl-ledger/src/ledger/canon.rs`) re-spelled `MaximumAmount`, `OutstandingAmount`, `MPTAmount` and `LockedAmount` as 16 hex digits, because the 0.1 encoder read every UInt64 string as 8 hex bytes. The 0.9 encoder reads those four in base 10, as rippled's `STParsedJSON` does: an error where the hex has a letter, and **a different number where it has none** (`MaximumAmount` 100 → `"0000000000000064"` → 64 in the state's bytes) | `canon_for_encode` no longer touches UInt64 fields: engine JSON already spells them as rippled's JSON does (base 10 for the `kSmdBaseTen` four, hex otherwise, or a JSON integer), and 0.9 reads each exactly so. `differential_probe` kept a private copy of the old table; it now calls the shared function | `canon::uint64_tests` (new, 3 tests): every UInt64 field of the 3.5.0 definitions (28) round-trips byte-exactly at 0, 1, 100, 2^53+1, 2^63−1 and 2^64−1; the engine's own spellings (from its rippled field table, `field_meta`) encode the numbers they mean; the four MPT fields one by one, as strings and integers, inside an object and inside metadata, and the recorded 100-became-64 case. `tests/codec_corpus.rs` (new): every recorded object (121,594, 2,079 of them MPT) round-trips byte-exactly. And the vector suites (campaign 18, 20, 23, 25, escrow, large330). Red with the old canon put back: §7 |
| 2 | **An unknown key refused** (8 tests) | The engine's Credential JSON carried `"Accepted"`, which is no ledger field (a Credential records acceptance in `lsfAccepted`, which the engine also set and reads). The 0.1 encoder skipped names it did not know; 0.9 refuses them, as rippled's JSON parser does | `tx/credential.rs` writes no `Accepted` key (nothing read it since finding 346 moved the check to the flag); its two unit tests check the flag and that no such key exists | `credential_vector`, campaigns 20, 23, 26; `tests/codec_corpus.rs` |
| 3 | **A ledger record's `TransactionResult` not found** (5 peer-ledger tests) | 0.9 decodes `TransactionResult` by name (`"tesSUCCESS"`), as rippled's JSON writes it; `peer_source::assemble` read a number | `assemble` takes the name (checked against the definitions' results) or, for a code the definitions do not hold, the number as before | `peer_source`, `peer_ledgers`, `peer_fetch` lib tests |
| 4 | **`secp256k1::sign` refuses a digest that is not 32 bytes** (1 test) | the 0.1 signer took any length from 16 bytes (padded or cut, as k256 0.13 did); `NodeIdentity`'s own unit test signed an 18-byte message. Every caller in the engine signs a 32-byte digest, as rippled's `signDigest` (`uint256`) | `NodeIdentity::sign`/`verify` take `&[u8; 32]`: the length is a type now. The unit test signs SHA-512Half of its message (why it changed: it was the only caller that signed something rippled never signs) | `peer::identity` tests; `tests/node_signatures.rs` (§6) |
| 5 | **Signing data prefixed twice** (13 tests there) | 0.9's `encode_for_signing` returns `STX\0` and the fields; the 0.1 `encode_transaction_json(x, true)` returned the fields alone | On `main` the only such caller is the mempool, which no longer encodes for signing at all (§4). The tests there that hit it were the post-quantum branch's | `tests/mempool_checks.rs` |
| 7 | **A test pinning the old codec's behaviour** (1 test there) | the post-quantum branch's `mempool_checks` asserted that the codec could not write `MaximumAmount` back | `main` has no such test; the new `mempool_checks` asserts the opposite (the transaction's signature verifies over its bytes, and the 0.9 codec now writes the field back as signed) | — |

One more test changed on `main` that the attempt did not list, found by this branch's full suite:
`native_apply::postapply_tests::a_batch_inner_whose_claim_is_too_long_too_is_teftoo_big`. Its fixture gave Alice's
AccountRoot a single 950,000-byte `Domain`. No ledger object can hold that: rippled writes no VL longer than 918,744
bytes (`Serializer::addEncoded`, rippled 3.5.0 `Serializer.cpp`: "length is too large to encode"), and the 0.9 codec
refuses to encode it as rippled would (the 0.1 codec wrote it), so the record's length could not be measured and the
bound never fired. The fixture now spreads the same 950,000 bytes over `Domain` and `MessageKey` (475,000 each), as an
over-the-bound root could really be; the test's claim (the fee claim's own record is too long: `tefTOO_BIG`, nothing
applied, the sequence not consumed) is unchanged and passes.

## 4. The MPT fix (from `pq/algorithms` d7286d7e)

`main`'s mempool (`crates/xrpl-node/src/mempool/validate.rs`) checked a transaction's own signature over
`encode_transaction_json(decode(blob), true)`, the codec's re-encoding of its own decode. Wherever the codec did not write
a field back exactly as it was signed, a genuine signature was called forged:

- **an `MPTokenIssuanceCreate` with a `MaximumAmount`** (MPTokensV1, enabled on mainnet): the 0.1 codec decoded it base
  10 and encoded it as 8 hex bytes, so an odd number of digits did not encode ("encode_for_signing failed: invalid hex")
  and 16 digits encoded as another number ("signature verification failed"). On mainnet today the engine's RPC `submit`
  answers such a transaction `temMALFORMED`, and `live_viewer`'s feed shows it `sig=FAIL` (and counts it in `sig_fail`);
  nothing else (peers' transactions are not relayed, no peer is charged, no ledger state is touched);
- **a field the codec does not know**: skipped by the 0.1 decoder, so the signature was checked over the transaction
  without it.

Ported from `pq/algorithms` d7286d7e (the AlphaNet soak's findings 1-3), without its post-quantum parts:

- `mempool/stobject.rs` (new): a transaction's fields read from its own bytes, by type and field code, as xrpld's
  `STObject::set(SerialIter&)` reads them (sizes of every 3.5.0 serialized type, objects and arrays to any depth);
- **the signing data from the bytes**: `STX\0` and the top-level fields less the not-signing ones, in canonical order,
  as xrpld's `STTx::getSigningData` builds it (`STObject::addWithoutSigningFields`). The not-signing set comes from the
  codec's definitions (`isSigningField: false`): rippled 3.5.0's seven, `TxnSignature`, `Signature`, `MasterSignature`,
  `CounterpartySignature`, `SponsorSignature`, `Signers`, `BatchSigners` (a unit test pins it). The mempool no longer uses
  the codec's encoder; the codec still decodes, for the fields it reports;
- **a field the engine cannot read is refused first**, as xrpld refuses a field it does not know when it deserializes
  (`STObject::set` throws "Unknown field", rippled 3.5.0 `STObject.cpp:247-248`), at any depth (inside objects, inside the
  objects an array holds, array members' own headers included): `Invalid("invalidTransaction: Unknown field (type T, field
  F)")`, with no fields reported, so `live_viewer` shows it "undecoded", not `sig=FAIL`. "Can read" is "in the codec's
  definitions", which are now rippled 3.5.0's: the engine and xrpld 3.5.0 know the same fields;
- **RPC `submit`** answers what xrpld refuses before it applies anything as xrpld 3.5.0's `submit` does
  (`Submit.cpp`: `error` `invalidTransaction`, `error_exception` the exception), field for field as the released xrpld
  3.5.0 answered on 2026-12-09 (standalone, JSON-RPC, captured for this; HTTP 200): `{"error": "invalidTransaction",
  "error_exception": …, "error_message": null, "request": {"command": "submit", "tx_blob": …}, "status": "error"}`, no
  `error_code`. A field the engine cannot read: `error_exception` "Unknown field (type 7, field 99)" (xrpld's words are
  "Unknown field"; the engine adds the code). **A signature that does not verify**, or a key of no type xrpld knows:
  "fails local checks: Invalid signature." (`checkValidity` → `STTx::checkSign`, `singleSignHelper`; commit
  `7c1319a`). Before, both were `temMALFORMED`. xrpld answers a second submission of the same ID "Transaction has bad
  signature." (its HashRouter remembers the verdict; seen in the capture); the engine keeps no such cache and gives the
  first answer every time. The mempool's own reason is unchanged ("signature verification failed",
  `mempool::BAD_SIGNATURE`), as `live_viewer` shows and counts it.

Two examples, used by the drill and kept as tools: `examples/mempool_check.rs` (one transaction per line: the mempool's
verdict, what the feed shows, and what RPC `submit` answers; it builds unchanged on `faffe5e`, for before-and-after) and
`examples/handshake_check.rs` (one outbound peer handshake with a new identity, then the peer's messages).

## 5. An SDK bug: `ConfidentialOutstandingAmount`'s radix

`ConfidentialOutstandingAmount` (UInt64, field 32) is in the 0.9 core's definitions, but not in its list of base-10
UInt64 fields (`UINT64_BASE_TEN`, `crates/xrpl-core/src/codec/definitions.rs:171-176`, unchanged in 0.9.1): the core
decodes it as 16 hex digits and parses a string for it as hex. rippled 3.5.0 (tag `3.5.0`, commit `fc46e966d2`) marks it
`kSmdBaseTen` (`include/xrpl/protocol/detail/sfields.macro:165`), renders it base 10 (`STUInt64::getJson`,
`src/libxrpl/protocol/STInteger.cpp:212`) and parses it base 10 (`STParsedJSON.cpp:481`). So rippled's JSON
`"ConfidentialOutstandingAmount": "100"` encodes through the SDK as 256 (`0x100`).

Impact on the engine: none on mainnet today. The field exists only with ConfidentialTransfer, which mainnet has not
enabled, and the engine has no ConfidentialTransfer transactor (it never writes the field). Decoded-then-encoded objects
round-trip byte-exactly (the core is consistent with itself), so state hashes are unaffected. What would be wrong once the
field appears: the engine's invariant checks read it base 10 (`invariants/mpt_sponsor.rs`, `dec`), while the core hands
it over as hex, and `peer_source::respell` would spell it as hex where rippled's JSON says base 10.

Not fixed here (the SDK is not to be modified by this job). `canon::uint64_tests::CODEC_READS_HEX` pins the core's
current reading, with this evidence, so a fixed core fails that test and the pin is removed in the same change. Report
for the SDK: add `"ConfidentialOutstandingAmount"` to `UINT64_BASE_TEN` (a 0.9.2), and a test that every
`kSmdBaseTen` field of rippled's `sfields.macro` is in it.

## 6. Signatures: byte for byte the old codec's

The node signs three things: the peer handshake's shared value (secp256k1, `NodeIdentity::sign`), each validation's
signing hash (the same), and its manifest (both keys: `validation::build_manifest`). After the port each goes through
`xrpl_core::crypto::{secp256k1, ed25519}::sign` directly. Evidence that nothing a peer or a validator list sees changed:

- **Byte for byte the old codec's.** `tests/node_signatures.rs` holds what the engine at `faffe5e` (the 0.1 codec)
  produced for three fixed seeds (0x11, 0x5A, 0xC3 repeated), captured on the build machine from that tree: the node
  key and master key, the signature over SHA-512Half of three messages, the master key's signature over a message, and
  the whole manifest (both signatures). secp256k1 signs with an RFC 6979 nonce and Ed25519 deterministically, so the
  same key and data must give the same bytes. On this branch all 21 values are identical (`signatures_match_the_old_codec` passes on the final build, with `halcyon-xrpl-core` 0.9.1), and each
  signature verifies as a peer verifies it. The dependency moved ed25519-dalek from 2.2.0 to 3.0.0 (and
  curve25519-dalek from 4.1.3 to 5.1.0): the master signatures and manifests are still the same bytes.
- **Verified by the other side.** The drill (§7, and the lab's write-up) made the engine's peer handshake against a
  released xrpld 3.5.0: xrpld checks the engine's session signature before it answers `101 Switching Protocols`, and
  the engine checks xrpld's with the 0.9 `secp256k1::verify`. Both the switched engine and the deployed one completed the handshake and received xrpld's messages (21 in 8 s: manifests, status changes, proposals, validations).
- Validations: their signature is `NodeIdentity::sign` over the 32-byte signing hash, covered by the vectors above
  (the validation's other bytes are the engine's own serializer, untouched). The live check is the cycle's (§8 item 10).

## 6a. The signing path changed: byte-identical output, old tree against new

Cycle 199 changes how the node signs (§2: `NodeIdentity` now calls the 0.9 core's curve functions; the key derivation,
the seed file reader and ed25519-dalek 3.0 under it are new). So both trees were run on the same inputs and their
complete outputs diffed. **Result: byte-identical. 2,625 lines from each, sha256 `f65e1517f8a76854…` for both; `cmp`
finds no difference.**

| What | Count | Path in the engine |
|---|---|---|
| **Full signed validations** (the complete serialized STValidation `sign_validation` returns, the bytes `live_viewer` sends: Flags, LedgerSequence, SigningTime, Cookie, ServerVersion and Amendments on voting ledgers, LedgerHash, ValidatedHash, SigningPubKey, Signature) | **2,288**: 8 test seeds × **286 real mainnet ledgers** (#106,605,215 to #107,381,775, the parent ledgers the repository's mainnet vectors record: hash, sequence, close time), **3 of them voting ledgers** (#106,868,991, #107,068,415, #107,068,671), whose validations carry the 45 amendment votes `amendment_votes()` gives | the node key (secp256k1), `NodeIdentity::sign` over SHA-512Half(`VAL\0` ‖ fields) |
| **Handshake proofs** (the session signature over the shared value, the `Session-Signature` header built from it (base64), the `Public-Key` header (base58 node key), and the peer-side check `outbound_handshake` makes: the header decoded, `secp256k1::verify`) | **160**: 8 seeds × 20 fixed shared values (all zero, all 0xFF, SHA-512Half of 0 to 17); 160 verify | the node key (secp256k1) |
| **Ed25519 signatures** (the master key, `master_sign`, over the same 20 values; and the check `outbound_handshake` makes of an Ed25519 peer's session signature, `ed25519::verify`) | **160**; 160 verify | the master key (Ed25519) |
| **Manifests** (`build_manifest`: both signatures, default domain) | **8** | node key (secp256k1) and master key (Ed25519) |
| Keys (node and master public keys) | 8 | `paths::load_or_create_seed` (a seed file, mode 600) → `NodeIdentity::from_seed`, the production path |

**Key types.** The engine derives, from one 16-byte seed, a **secp256k1** node key (validations, handshakes, the
manifest's signing signature) and an **Ed25519** master key (the manifest's master signature); there is no other signer
(`NodeIdentity::from_seed`; `live_viewer` loads the seed through `observe::validator_identity` →
`paths::load_or_create_seed`). No path signs a validation or a handshake with Ed25519 (xrpld refuses both,
`sig_verify` and `handshake` tests), and none makes a secp256k1 master key; the Ed25519 rows above cover the Ed25519
signer the engine has, and the verify side it has for an Ed25519 peer.

**How.** Each side built from its own tree with its own codec and lock: `git archive faffe5e` with the SDK of
`validator-k256-vault` @48828ff beside it and .39's lock (md5 `89f1b842…`), and `git archive 7c1319a` with this branch's
lock (md5 `ca8ace3c…`); `cargo +1.94.0 test -p xrpl-node --lib zz_signing_evidence -- --test-threads 1` under the
shared lock. The harness (kept beside this file, `docs/codec-halcyon-0.9/`, never compiled into the engine) is applied
identically to both trees by `patch_tree.py`: it makes two **inputs** of `sign_validation` settable, the clock
(`SigningTime`: each ledger's recorded close time + 3 s) and the per-process cookie (fixed), and appends one test module
to `peer/handshake.rs` (identical in both trees after patching; it calls the handshake's own header helpers) that writes
every output. After patching, `peer/handshake.rs` is the same file in both trees and `validation.rs` differs only in the
one test of §3 group 4, so every byte compared comes from each tree's own signing code and codec. Test seeds only: four
fixed (0x01, 0x5A, 0xC3, 0xFF repeated) and four SHA-512Half-derived; no production key was read. The outputs are kept
with the build machine's logs and the lab's git-ignored evidence (`signing-evidence-old.txt`, `-new.txt`).

## 7. Tests: before and after

Every build and test ran on the build machine (not .39, not the build box), from a copy of each tree checked against
the commit (base: `git archive faffe5e` with the SDK of `validator-k256-vault` @48828ff beside it and .39's
`Cargo.lock`, as the cycle builds; branch: the worktree, its lock), each cargo command under the shared build lock and
the disk and RAM guard, with gate198's commands and toolchain (`cargo +1.94.0`). Differences from the build box: 6 jobs,
no debug info, no incremental cache (the machine's disk rules), and no RED step (gate198's RED checked out faffe5e's
files onto faffe5e: a no-op; §8 item 6 for this cycle's). The branch's final run is of the tree of `7c1319a`
(checked file by file against it), with §8 item 1's lock; the run before it, of `4824728`, gave the same numbers less
that commit's one test (3,658).

| Step (gate198) | gate198 on the build box, faffe5e | faffe5e here (baseline) | This branch here |
|---|---|---|---|
| GREEN (36 vector suites) | all ok | all ok | **all 36 ok** |
| SUITES (`cargo test --workspace --exclude xrpl-ffi`) | 3,643 passed, 0 failed | **3,643 passed, 0 failed**, 12 ignored | **3,659 passed, 0 failed**, 12 ignored |
| PORT SUITES (`XRPL_FLOW_ENGINE=port`) | 1,012 / 0 | **1,012 / 0** | **1,012 / 0** |
| NETTESTS (public testnet, informational) | 1 / 1 | 0 / 2 | 1 / 1 |
| CLIPPY (`-p xrpl-ledger -- -D warnings`, the gate's count) | 141 | **141** | **141** (the same 140 findings) |
| RELEASE `state_replay` | built | built | built |
| extra: clippy `-p xrpl-node --all-targets` (informational) | — | 232 warnings, 3 errors | 232 warnings, 3 errors |
| extra: release `live_viewer` (no ffi) | — | built | built |
| extra: `cargo check --features ffi --all-targets` (dummy shim, no link) | — | 0 errors | 0 errors |

The nettests read public Testnet over the network (`s.altnet`); they pass or fail with it, as at every gate. The
clippy findings are the same 140 by file and kind on both trees (compared line by line); the branch's one more
`xrpl-node` warning was a needless borrow in the new mempool code, fixed before the final run.

**New tests: 16** (the SUITES difference): `canon::uint64_tests` 3, `mempool::validate` 1 (the not-signing set),
`mempool::stobject` 3 (the reader), `tests/mempool_checks.rs` 6, `tests/codec_corpus.rs` 2, `tests/node_signatures.rs` 1.
**Changed tests:** `peer::identity::sign_and_verify` signs a 32-byte digest (§3 group 4),
`validation`'s signature test passes its digest as `[u8; 32]` (the type only), `credential`'s two unit tests check the
flag instead of the `Accepted` key (group 2), `native_apply`'s tefTOO_BIG fixture (§3), `seed_permissions` reads the
seed through `as_bytes()` (the API). No test was removed or weakened.
`codec_corpus` covers 121,594 recorded objects (2,079 MPT issuances and holdings), all byte-exact, and 1,528 mainnet
transaction blobs plus 1,706 recorded network transactions, all the network's bytes and all `Valid` in the mempool (none
over its fee cap).

**Red: the old canon put back.** With `canon_for_encode`'s old body alone restored on this branch (the UInt64
re-spelling for the 0.1 codec) and nothing else changed, these fail: the 3 `uint64_tests`; `codec_corpus`'s object test
(1,580 of 121,594 recorded objects do not round-trip); and **the same 45 vector tests the attempt on `pq/algorithms`
found** (campaign 18: 27, campaign 25: 9, escrow: 6, campaigns 20 and 23 and large330: 1 each), among them
`c18_1_3_…_max_100…` failing on the post-state's bytes (the silent case: `MaximumAmount` 100 written as 64).
`mempool_checks` still passes (the mempool no longer goes through the canon). Restored, all pass.

**What the engine reads, old codec against new.** Every recorded object and mainnet transaction blob (123,122) decoded
by each tree's codec, the JSON compared: **123,024 identical**. The 98 that differ, differ only in rippled's own
spellings, which the 0.1 codec did not use: `PermissionValue` by name (`"Payment"`, not `1`; the engine reads both),
an STNumber without trailing zeros (`"0.02"`, not `"0.02000000000000000000"`; `"1000000000000001"`, not
`"1000000000000001e0"`), the Oracle's `noCurrency` as `"1"`; and one devnet MPTokenIssuance holding two rippled 3.5.0
fields (`ConfidentialOutstandingAmount`, `IssuerEncryptionKey`) that the old codec dropped without a word. Every one
of them round-trips byte-exactly through the new codec.

**The drill against xrpld 3.5.0.** The post-quantum lab's `privnet/mainline-codec-drill-2026-12-09.md` (local commit in
the lab; the records and a screenshot of each transaction in its `tx-log/`). A private network of three validators of
XRPLF's released xrpld 3.5.0 (the `3.5.0-1` package, the binary mainnet runs), 127.0.0.1 only, network 1000, mainnet's
enabled amendments in genesis; every transaction signed by xrpld itself, checked by this branch's engine and by
`faffe5e`'s (`examples/mempool_check`, release builds) before it was submitted; every expected result written in the
driver before the run.

| Rows | xrpld | This branch | `faffe5e` |
|---|---|---|---|
| 9 controls (fundings, a TrustSet, an IOU payment, two OfferCreates, an XRP payment) | applied | `Valid` | `Valid` |
| 4 `MPTokenIssuanceCreate`, `MaximumAmount` 1,234,567 / 10^15 / 2^63 − 1 / 100, secp256k1 and Ed25519 | applied | **`Valid`**, RPC `tesSUCCESS`, `sig=OK` | `Invalid` (3 "encode_for_signing failed: invalid hex", 1 "signature verification failed"), RPC `temMALFORMED`, `sig=FAIL` |
| 2 `MPTokenAuthorize`, 3 MPT payments (to `MaximumAmount` exactly; 2^63 − 1 at once), 1 `MPTokenIssuanceDestroy` | applied | `Valid` | `Valid` |
| 3 forgeries (an amount byte, an Ed25519 signature byte, an MPT amount byte) | `invalidTransaction` ("fails local checks: Invalid signature.") | `Invalid`, "signature verification failed"; RPC `temMALFORMED` in the drilled build, `invalidTransaction` "fails local checks: Invalid signature." since `7c1319a` | `Invalid` |
| 2 transactions with an unknown field put in after signing (top level, inside a Memo) | `invalidTransaction` ("Unknown field") | **`Invalid`, "invalidTransaction: Unknown field (type 7, field 99)"**, RPC error `invalidTransaction`, "undecoded" | **`Valid`** (its codec dropped the field; the signature over the rest verified) |

**24 of 24 agree with xrpld after the switch; 24 of 24 as expected for both engines.** Both engines' peer handshakes
with a node were accepted (21 messages followed in 8 s). Each engine's `state_replay` replayed the run's 50 ledgers (5 to
54, 19 transactions) from the node's state at ledger 4: **every ledger `MATCH`** (the state root the engine computed =
xrpld's `account_hash`), base root `MATCH`, census 0 mismatches. Two earlier attempts stopped before any transaction on
bugs in the drill's own scripts (the write-up's "Failures and lessons").

## 8. For the deploy cycle (cycle 199)

**When.** The validator session is switching m3060 to the "no xrpld" launcher (James's ask #246), which patches the
cycle's deploy templates and `mkcycle` (`~/xrpl-ops/cycle`). The agreed order: their switch-on → 24 h shakedown → **this
codec cycle, 199** (full gate, windows, soak) → the cold-start drill → code freeze around 28 December. **Cycle 199 waits
for the validator session's "m3060 clear" and James's tap.** Nothing under `~/xrpl-ops` was touched by this job, no
script was drafted and `mkcycle` was not run: below is what the cycle must do, to be applied to the **new** templates
after their patch (today's file names are given only to say where each thing lives now).

**Build inputs**

1. **`Cargo.lock`.** The repository ignores it (`.gitignore`); the cycle ships the working tree's (today
   `deploy_stage.sh` copies it to m3060 and `gate<N>.sh` copies .39's to the build box). This branch's lock is the one
   the final gate ran with: `~/Desktop/wt-validator-codec/Cargo.lock` (md5 `ca8ace3c141a…`), the deployed lock plus exactly
   this delta (`cargo` resolved nothing else): added `halcyon-xrpl-core` 0.9.1 (checksum `cf8ea1c8fb1e91d7…`) and `unicode-normalization` 0.1.26; `ed25519-dalek` 2.2.0 → 3.0.0, `ed25519` 2.2.3 → 3.0.0, `curve25519-dalek` 4.1.3 → 5.1.0, `fiat-crypto` 0.2.9 → 0.3.0; removed the path `xrpl-core` 0.1.0 and `const-oid` 0.9.6, `der` 0.7.10, `pkcs8` 0.10.2, `signature` 2.2.0, `spki` 0.7.3 (ed25519 2's); 384 packages → 380. After the merge, copy it over
   `~/Desktop/xrpl-validator/Cargo.lock` before the gate. A build with the old lock still builds (`"0.9"` takes the
   newest 0.9.x), but then what is built is not what was gated. The gate and the stage should check, on each host:
   `grep -A3 'name = "halcyon-xrpl-core"' Cargo.lock` → `version = "0.9.1"`, checksum `cf8ea1c8fb1e91d7…`.
2. **crates.io on the build box (.220) and on m3060.** The codec is no longer a path dependency: the first build after
   the switch downloads `halcyon-xrpl-core` 0.9.1 and the five crates of the delta (crates.io's sparse index, about
   1 MB). If m3060 must not reach the network during the cycle, fetch once beforehand in a quiet window (`cargo fetch`
   with the new lock in the prod tree) or vendor (`cargo vendor` on .39, ship `vendor/` and a `.cargo/config.toml`
   source replacement). The SDK checkout on m3060 is then unused.
3. **The SDK tree and its definitions check.** Today's stage rsyncs `$SDK_SRC` to m3060 and logs `sdkdef`
   (`tests/vectors/definitions.json`), and the deploy aborts unless m3060's copy hashes to `e14d41af6005`. Neither
   means anything after the switch: the definitions are embedded in the crate (`src/codec/definitions.json` of
   `halcyon-xrpl-core`, rippled 3.5.0's) and the build reads no file outside the registry. The new templates should drop
   `SDK_SRC` and the `sdkdef` abort for this engine, and check item 1's lock line instead (shipping the SDK tree may
   stay, harmless, or go).
4. **`~/xrpl-ops/engine_rules.json`.** No new entry needed: the engine's rules stay rippled 3.5.0's (faffe5e's entry).
   If the TUI should show the codec: `{"ref": "<merge>", "rules": "3.5.0", "cycle": 199, "note": "codec:
   halcyon-xrpl-core 0.9.1 (rippled 3.5.0 definitions); MPT signature over the bytes"}`.
5. **The loop harness on m3060** (`loop/runner.sh:93` checks `$LOOP/XRPL Rust SDK/crates/xrpl-core/Cargo.toml`): the
   check no longer guards anything the build needs; the harness build needs crates.io as in item 2.

**The gate**

6. **RED.** gate198's RED checks out the cycle's changed `xrpl-ledger` files from the previous ref. On this branch those
   include the mechanical API change (`encode_transaction_json(x, false)`), which does not compile against 0.9, so RED
   would show compile errors, not red vectors. For this cycle either leave RED out (a dependency switch: no new vector it
   should fail) or use §7's red run (`canon_for_encode`'s old body alone put back, which fails the 45 vector tests of group 1 (campaign 18: 27, campaign 25: 9, escrow: 6, campaigns 20 and 23 and large330: 1 each), the 3 `uint64_tests` and `codec_corpus`'s object test (1,580 of 121,594 objects)).
7. GREEN, SUITES, PORT SUITES, NETTESTS, CLIPPY and the release `state_replay` as in gate198, with item 1's lock.
   Expected (this job's run, same toolchain): §7.

**Only the cycle can run** (they need m3060, .220 or .39's data; not run by this job):

8. **The windows**: HIST60 (`106644273`, 60 ledgers) and WIN98 (`106674388`, 98) with the gate's release
   `state_replay`, `XRPL_FLOW_ENGINE=port`, expected `TOTAL=60/98 MISMATCH=0 LAZYFAIL=0 TERMM=0` as at cycle 198. The
   windows run with `--no-census`; **once, run HIST60 without `--no-census`**: the census decodes every one of mainnet's
   ~19.8 million objects with the 0.9 codec, re-spells and encodes it again, and must report `decode-errors 0,
   census-mismatches 0`. It is the one check of the new codec over the whole of mainnet's state; this job's corpus is
   121,594 recorded objects.
9. **The FFI build and its tests**: the stage's `cargo build --release --features ffi --bin live_viewer`, and the
   `ffi`-gated tests and binaries (`overflow_differential`, `libxrpl_341_differential`, `libxrpl_large330_differential`,
   `arith_fuzz`, `differential_probe`, `parity_probe`) where libxrpl is built. Here they were type-checked only (`cargo
   check --features ffi --all-targets` against a dummy `libxrpl_shim.a`: 0 errors).
10. **The live node**: the warm restart's `[resume] OK` (`state.rocks` holds the ledger's binary objects, not codec JSON,
    so nothing the old codec wrote is read back), peers connecting (the handshake signature: §6, and the drill's
    handshake against xrpld 3.5.0), validations accepted by the network (byte-identical to `faffe5e`'s for the same
    inputs, §6a), the soak. In
    `live_viewer`'s feed, MPT issuances with a `MaximumAmount` should now show `sig=OK`, and `sig_fail` drop by their
    number.

**For the cold-start drill after this cycle.** What a cold start reads, and whether the codec is on that path:

| Step of a cold start | The codec on it? | What the drill should show with this branch |
|---|---|---|
| `peer_state_sync` fetching the state from mainnet peers (`peer_state`, `fast_cold`) | the leaves are binary, proven by hashes: **no codec**. But **every peer connection's handshake** signs and verifies through the switched curve functions (§2, §6) | peers accept the handshakes as before (the fetch ramps to its usual peer count) |
| `cold_start::convert` → `state.rocks`, the resume ticket | **no codec** (binary leaves, a hash rebuild) | as before |
| the warm start's root rebuild against the network's account hash | **no codec** (hashes of binary leaves) | `[resume] OK` |
| the warm start's **mirror build** (`native_shadow::build_mirror`): every object decoded to engine JSON, and with `XRPL_SHADOW_HYDRATE_AUDIT` (on by default) re-encoded through `canon_for_encode` | **yes, all ~19.8 M objects** through the 0.9 codec and the new canon | the `hydrate_audit` receipt: `reencode_bad 0`. It is the cold start's own full-state census; a non-zero count names objects the 0.9 codec does not round-trip |
| catching up from peers (`XRPL_LEDGER_SOURCE=peers`: `peer_ledgers` → `peer_source::assemble`) | **yes**: each transaction and its record decoded and required to encode back to their own bytes (`decode_exact`); a record's `TransactionResult` read by name (§3 group 3) | the catch-up's ledgers assembled with no "does not encode back to its own bytes" and no "no TransactionResult" refusal, and applied to `MATCH` |
| the engine applying each ledger after that | **yes**, as in any run (the canon on every object written) | the usual state-hash agreement |

## 9. Open items

- **`ConfidentialOutstandingAmount`** (§5): the SDK's radix differs from rippled's; fix in the SDK (0.9.2), then drop
  `CODEC_READS_HEX`. Nothing to do before ConfidentialTransfer reaches mainnet.
- **RPC `submit` and xrpld's other refusals**: a bad signature and an unknown field are answered as xrpld 3.5.0 does
  (`7c1319a`, §4); the rest of the mempool's refusals (a blob too small or large, "decode failed", "invalid
  SigningPubKey" for an empty key, the 10 XRP fee cap) are still `temMALFORMED`. xrpld answers those that it refuses
  `invalidTransaction` with its deserializer's words ("Transaction length invalid", …) or "fails local checks: Empty
  SigningPubKey."; the fee cap is the engine's own policy.
- **`main`'s mempool checks the signature only** (no preflight, no multi-signers): a transaction xrpld refuses in
  preflight (a `MaximumAmount` of 0, for one) is still `Valid` to it. The post-quantum branch's fuller mempool
  (`b9da35c1` and after) is not part of this change.
- **The windows' census** (§8 item 8) is the first run of the 0.9 codec over all of mainnet's state.
- **Lock pinning** depends on the cycle shipping this branch's `Cargo.lock` (§8 item 1): the repository does not track
  it.

## Commits

On `faffe5e`, in order (each with its full message; the first alone fails the regressions the next four fix):

| Commit | |
|---|---|
| `29853b3` | codec: build on the SDK's published core, halcyon-xrpl-core 0.9 (crates.io), not the forked path codec |
| `cd2385b` | canon: UInt64 fields pass through as rippled spells them; the 0.9 codec read the old hex re-spelling as other numbers |
| `acb1f23` | credential: no JSON-only Accepted key on a Credential: the 0.9 codec refuses a name that is no field, as rippled does |
| `aa7e1d5` | peer_source: a ledger record's TransactionResult by name, as the 0.9 codec decodes it (and rippled's JSON writes it) |
| `0e7b747` | native_apply: the tefTOO_BIG test's root holds no VL longer than rippled can write |
| `81e6158` | mempool: a transaction's signature over its own bytes; a field the engine cannot read refused as xrpld refuses it |
| `4824728` | tests: every recorded object and transaction through the 0.9 codec; the node's signatures byte for byte the old codec's |
| `d021e25` | docs: this file |
| `7c1319a` | rpc: submit answers a signature that does not verify as xrpld 3.5.0 does: invalidTransaction, "fails local checks: Invalid signature." |
| (this file's update) | docs: the RPC answer, the gate numbers, the signing path's byte-identical evidence |
