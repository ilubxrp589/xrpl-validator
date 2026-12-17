# Passkey signing in our SDK: P-256 keys and WebAuthn assertions, against xrpld and the engine (GAP C, 2026-12-17)

Until now our SDK could not sign with a P-256 key. The 12-14 passkey drill (`passkey-2026-12-14.md` §8) checked xrpld
and the engine with keys and assertions made by the lab's driver (python3 `cryptography`), not by the SDK. GAP C adds
P-256 signing to the SDK (branch `pq/lattice`): the plain form (a DER `TxnSignature`) and the WebAuthn assertion form (a
`PasskeySignature`), each with the low S xrpld requires. Then it drills SDK-signed transactions: a P-256 account's
master key, a P-256 regular key, a P-256 key in a `PasskeyList`, a P-256 multi-signer, BatchSigner and channel key.

- §1: what xrpld 5f17c29 needs from a P-256 signer, from its code.
- §2: what the SDK adds.
- §3: the drill.
- §4: the expected results, committed before the first submission.
- §5: the results.

Line numbers are those of XRPLF/rippled @5f17c293ab (`3.5.0-alphanet.3+5f17c29`). `SK` is
`src/libxrpl/protocol/SecretKey.cpp`, `T` is `src/libxrpl/tx/Transactor.cpp`.

## 1. What xrpld 5f17c29 needs from a P-256 signer

The rules for verifying are in `passkey-2026-12-14.md` §1-§5. In short:
- **The key** is 65 bytes, `F6 ‖ x ‖ y`. Its account is RIPEMD-160(SHA-256(the 65 bytes)), as for every key.
- **The plain form (R1):** `TxnSignature` is strict DER, S at most half the group order, ECDSA over SHA-256 of the
  signing data.
- **The passkey form (R2):** a `PasskeySignature` object (`PasskeyID`, `AuthenticatorData`, `ClientDataJSON`,
  `Signature`) and no `TxnSignature`. `ClientDataJSON` has `type` "webauthn.get" and a `challenge` whose base64url
  decodes to the whole signing data. `Signature` verifies under R1 over `AuthenticatorData ‖ SHA-256(ClientDataJSON)`.
- **Where:** a transaction's own signature takes either form. A multi-signer, a `BatchSigner` and a channel claim take
  the plain form only.

**How xrpld makes a P-256 key and signature** (its tests do; no RPC can):
- `keyTypeFromString` has no P-256 name: "P256 keys live in passkey authenticators, so no RPC key_type selects one"
  (`KeyType.h:20`). So `wallet_propose` cannot make one.
- `generateKeyPair(KeyType::P256, seed)` (`SK:1181-1184`) takes `generateSecretKey` (`SK:928-934`): the secp256k1 root
  key of the seed, `deriveDeterministicRootKey` (`SK:349-…`), the first SHA-512Half(seed ‖ n), n = 0 to 127, that is a
  valid secp256k1 secret.
- That 32-byte number is loaded as the P-256 scalar as it stands (`p256PrivateKey`, `SK:491-505`; no reduction, no
  check against P-256's order). The public key is `F6 ‖ x ‖ y` of scalar × G (`SK:1056-1085`).
- `sign` (`SK:678-704`): ECDSA over SHA-256 of the message with OpenSSL's random nonce, then `normalizeLowS`
  (`SK:507-537`): S above half the order becomes n − S. The result is DER.

**Who may sign** (`checkSingleSign`, `T:1656-1721`), in order:
1. The account's regular key.
2. Its master key, unless disabled. A disabled master gives `tefMASTER_DISABLED`.
3. The beneficiary (not used here).
4. A key in the account's `PasskeyList`, matched on the signer's account (`calcAccountID` of each listed key against
   the `SigningPubKey`'s account). The form of the signature does not matter: a listed key signs in the plain form
   too.
5. Otherwise `tefBAD_AUTH`.

A multi-signer's key is its own master or regular key only (`checkMultiSign` does not read the list).

## 2. What the SDK adds

All of it is behind a new feature, `passkey`, off by default. The default build does not change.

**A key type.**
- `KeyType::P256`, named "p256" (xrpld's `to_string`).
- A seed with that type derives xrpld's key: the secp256k1 root key, used as the P-256 scalar.
- A root key at or above P-256's order is refused (about one seed in 2^32). xrpld loads such a number into OpenSSL
  unreduced; the SDK does not guess what OpenSSL then does.
- `Keypair::from_private_key(KeyType::P256, …)` takes a 32-byte scalar.

**The plain form.**
- A P-256 key signs with ECDSA over SHA-256 of the signing data. The nonce is RFC 6979's (deterministic), where
  xrpld's is random. Both verify the same way.
- S is made low; the signature is DER.
- Every path that takes a `SigningKey` therefore takes a P-256 key: `sign_transaction`, `sign_for_multisigning`,
  BatchSigners and channel claims. A P-256 `SigningKey` of your own (a hardware key) gets its S made low too, as a
  secp256k1 one does.

**The passkey form** (module `transaction::passkey`).
- `challenge`: the transaction with its `SigningPubKey`, the signing data, and its base64url (no padding), the
  WebAuthn challenge a wallet gives `navigator.credentials.get`.
- `with_assertion`: the transaction with a `PasskeySignature`, built from what the authenticator returns (credential
  ID, authenticatorData, clientDataJSON, signature).
  - S is made low. An authenticator does not do this, so about half its signatures have a high S, which xrpld refuses
    (`passkey-2026-12-14.md` §7).
  - Any `TxnSignature` is removed.
  - It refuses an assertion xrpld would refuse: a type other than "webauthn.get", a challenge that is not this
    transaction's signing data, a signature not by the key.
- `sign_with_passkey`: the SDK as a software authenticator (relying-party ID, origin, counter, credential ID) for a
  P-256 `Keypair`.
- `verify_transaction` verifies a passkey-signed transaction as xrpld does (R2, R3).
  - It reads `ClientDataJSON` more strictly than xrpld's reader: strict JSON, no key twice, no `\u0000`, no number,
    nesting at most 25. Whatever it accepts, xrpld accepts.
  - xrpld also accepts comments, text after the object and a type cut at `\u0000` (rows J1, J2 and J4 of the 12-14
    drill). A browser writes none of these. The SDK's `verify_transaction` says `false` to them.
  - A `PasskeySignature` beside a `TxnSignature`, on a key that is not P-256, in a multi-signed transaction, or inside
    a `Signer` or `BatchSigner`, is `false` (xrpld: `temMALFORMED` or `invalidTransaction`).

**Commands** (`pq_referee`, built with `pq,passkey`).
- The existing ones take the key type `p256`: `keys-as`, `sign-as`, `multisign`, `batch-signers`, `channel-claim`.
- New:
  - `passkey-sign <seed> '<tx json>' [<rp id> <origin> <credential id hex>]`: the SDK as the authenticator.
  - `passkey-challenge <public key hex> '<tx json>'`: the challenge for an outside authenticator.
  - `passkey-assemble '<tx json>' <credential id hex> <authenticator data hex> <client data json hex> <signature hex>`:
    the transaction with that authenticator's assertion, and whether S had to be made low.

## 3. The drill

**The network.** The lab's `privnet/three.sh pk-on`: three xrpld 5f17c29 validators with classic secp256k1 keys, on
localhost, network ID 24199, with Passkey and BatchV1_1 enabled at genesis.

**The driver.** The lab's `three_drill.py run --mode ps-on` ("passkey, signed by the SDK").
- Every P-256 signature is made by our SDK: `pq_referee` built with `pq,passkey` from the SDK's green commit, told the
  network with `--profile alphanet --network-id 24199`.
- There are two exceptions, both on purpose:
  - P3 and F3 use an outside authenticator. The driver holds PA's key (derived from the same seed with python3
    `cryptography`) and signs the SDK's challenge with a high S, as a browser's authenticator may. P3 goes through the
    SDK's `passkey-assemble`; F3 is the same assertion put in by the driver unchanged.
  - The forgeries F1, F2 and C3 are SDK signatures that the driver then changed.
- **A key check before the first row.** For each P-256 key, the driver derives the public key from the seed itself,
  with xrpld's construction of §1 in python3 `cryptography` (OpenSSL), and compares it with the SDK's. The seeds stay
  in the driver's memory.

**The check.** The engine's checker is `pq_mempool_check` from the L10b build (`bin/pq_mempool_check_l10`, sha256
`a1556cb6…`), run with `--signing-authority on`. The mempool code has not changed since that build (ae1a1663). Each
row also records the SDK's own `verify` of the blob, and `claim-verify` for the claim signature on C rows.

**The keys.**
- SA and SB are funded secp256k1 accounts.
- PA is a funded P-256 account (its master key P-256).
- PR is a P-256 key with no account. It becomes SA's regular key.
- Q is a P-256 key with no account. It goes into SB's `PasskeyList`.

**Each row** goes to the engine first, then to xrpld. A forgery goes in before the genuine transaction it copies, at
the same sequence. Each transaction waits for its final result before the next.

## 4. The expected results (committed before the first submission)

The columns are xrpld's preliminary result → its final result, the engine's verdict on the validated ledger, and the
SDK's `verify` (on C rows, `claim-verify` of the claim signature). The three fundings (A1-A3: SA, SB, PA, 1,000 XRP
each from genesis) are expected `tesSUCCESS` / `Valid` / `true`. B1's two inner transactions are recorded as rows too,
expected `tesSUCCESS`.

| Row | What | xrpld | engine | SDK verify |
|---|---|---|---|---|
| F1 | forgery of P1: its S made high (n − S) by the driver | invalidTransaction | `Invalid` | false |
| P1 | PA pays SB 5 XRP: plain P-256 `TxnSignature`, SDK `sign-as … p256` | tesSUCCESS → tesSUCCESS | `Valid` | true |
| F2 | forgery of P2: one byte of the `PasskeySignature`'s `Signature` flipped | invalidTransaction | `Invalid` | false |
| P2 | PA pays SB 5 XRP: passkey form, SDK `passkey-sign` (the SDK as authenticator) | tesSUCCESS → tesSUCCESS | `Valid` | true |
| F3 | P3's outside assertion, its high S as the authenticator gave it, put in by the driver | invalidTransaction | `Invalid` | false |
| P3 | PA pays SB 1 XRP: an outside authenticator signed the SDK's `passkey-challenge` with a high S; SDK `passkey-assemble` made it low | tesSUCCESS → tesSUCCESS | `Valid` | true |
| M1 | SignerListSet on SA: PA (P-256) and SB, quorum 2 (SDK `sign-as`, secp256k1) | tesSUCCESS → tesSUCCESS | `Valid` | true |
| M2 | SA pays SB 2 XRP, multi-signed by PA (P-256) and SB, SDK `multisign` | tesSUCCESS → tesSUCCESS | `Valid` | true |
| B1 | Batch by SB (all or nothing): SB pays PA 1 XRP, PA pays SB 1 XRP; PA's BatchSigner P-256, SDK `batch-signers` | tesSUCCESS → tesSUCCESS | `Valid` | true |
| C1 | PaymentChannelCreate SA → SB, 10 XRP, channel key PA's P-256 key | tesSUCCESS → tesSUCCESS | `Valid` | true |
| C3 | claim of C2 with the claim signature's S made high by the driver | temBAD_SIGNATURE | `Invalid:temBAD_SIGNATURE` | false |
| C2 | PaymentChannelClaim by SB of 1 XRP on C1's channel, the claim signed by PA's key, SDK `channel-claim … p256` | tesSUCCESS → tesSUCCESS | `Valid` | true |
| R1 | SetRegularKey: SA sets PR (a P-256 key with no account) | tesSUCCESS → tesSUCCESS | `Valid` | true |
| R2 | SA pays SB 1 XRP signed by PR, plain form (SA's regular key) | tesSUCCESS → tesSUCCESS | `Valid` | true |
| R3 | SA pays SB 1 XRP signed by PR, passkey form | tesSUCCESS → tesSUCCESS | `Valid` | true |
| R4 | SB pays SA 1 XRP signed by PR, passkey form (nothing to SB) | tefBAD_AUTH | `Invalid:tefBAD_AUTH` | true |
| L1 | PasskeyListSet on SB (secp256k1): Q's key | tesSUCCESS → tesSUCCESS | `Valid` | true |
| L2 | SB pays SA 1 XRP signed by Q, passkey form (SB's list holds Q) | tesSUCCESS → tesSUCCESS | `Valid` | true |
| L3 | SB pays SA 1 XRP signed by Q, plain form (a listed key, any form) | tesSUCCESS → tesSUCCESS | `Valid` | true |
| L4 | SA pays SB 1 XRP signed by Q, passkey form (SA has no list) | tefBAD_AUTH | `Invalid:tefBAD_AUTH` | true |
| D1 | SetRegularKey: PA sets SB's account, signed by PA's master key, passkey form | tesSUCCESS → tesSUCCESS | `Valid` | true |
| D2 | AccountSet asfDisableMaster on PA, signed by PA's master key, plain form | tesSUCCESS → tesSUCCESS | `Valid` | true |
| D3 | PA pays SB 1 XRP signed by PA's master key, passkey form (disabled) | tefMASTER_DISABLED | `Invalid:tefMASTER_DISABLED` | true |
| D4 | PA pays SB 1 XRP signed by SB's secp256k1 key (PA's regular key) | tesSUCCESS → tesSUCCESS | `Valid` | true |

**Pass:**
- every row as above, xrpld and the engine agreeing on each;
- the SDK's `verify` as above;
- the key check equal for PA, PR and Q.

A tef refusal is the signature's owner having no authority: the signature itself is genuine, so the SDK's `verify`
(which checks signatures, not authority) says `true` there.

## 5. Results (2026-12-17, after §4 was committed)

**The SDK.** Red (60c7aed) added seven `pq_referee` tests, and all seven failed. Green (0cce091) made them pass. The
suites ran on the build machine on the green tree:

| Suite | Result |
|---|---|
| `pq_referee`, features `pq,passkey` | 14 passed, 0 failed (7 new) |
| `halcyon-xrpl-core`, feature `passkey` | 1,048 passed, 0 failed |
| workspace, default features | 1,710 passed, 0 failed, 2 ignored (unchanged) |
| workspace, all features, release | 2,145 passed, 0 failed, 4 ignored |
| clippy (all targets, all features, `-D warnings`), rustfmt | clean |

Two things changed on the way to green:
- With `passkey` on, the error for an unknown key type also names "p256". It is named last, so the existing order
  stays. One test pinned the old wording, and its feature list now includes `passkey`.
- clippy refused a three-part tuple as too complex, so a small struct replaced it.

**The run.**
- The network was the lab's `three.sh ps-on`, which is pk-on's network: xrpld 0.0.0-dev+5f17c29, three classic
  validators, Passkey and BatchV1_1 on at genesis.
- The checker was `pq_mempool_check` from the L10b build (sha256 `a1556cb6…`), run with `--signing-authority on`.
- The referee was built with `pq,passkey` from the green commit (sha256 `91f9842f…`).
- An offline smoke test of every SDK command the rows use passed first.

**The key check.** For PA, PR and Q, the driver derived the public key from the seed itself (python3 `cryptography`,
xrpld's construction of §1). All three were equal to the SDK's keys. Each seed stayed in the driver's memory.

**The tally.** There were 29 rows: the 3 fundings, the 24 rows of §4, and B1's two inner transactions.
- **29 of 29 came out as §4 expected.**
- **The engine agreed with xrpld on all 27 rows it checked** (the two inner transactions have no signature of their
  own). Every refusal had the same code.
- **The SDK's `verify` was as §4 expected on all 24 rows of §4.**

| | Rows | xrpld | The engine | SDK `verify` |
|---|---|---|---|---|
| signed by the SDK, applied | P1, P2, M2, B1, C2, R2, R3, L2, L3, D1, D2 | `tesSUCCESS` | `Valid` | true |
| outside authenticator, S made low by the SDK | P3 | `tesSUCCESS` | `Valid` | true |
| secp256k1: the setup, and D4 (SB's key as PA's regular key) | the fundings, M1, C1, R1, L1, D4 | `tesSUCCESS` | `Valid` | true (fundings: not run) |
| forgeries | F1, F2, F3 | `invalidTransaction` | `Invalid` | false |
| claim with S high | C3 | `temBAD_SIGNATURE` | `Invalid` `temBAD_SIGNATURE` | false (`claim-verify`) |
| genuine signature, no authority | R4, L4 | `tefBAD_AUTH` | `Invalid` `tefBAD_AUTH` | true |
| | D3 | `tefMASTER_DISABLED` | `Invalid` `tefMASTER_DISABLED` | true |

**What the run shows.**
- **Every place xrpld takes a P-256 signature now takes one signed by our SDK.** That covers the plain form, the
  passkey form, a multi-signer, a BatchSigner, a channel claim, a regular key, a `PasskeyList` key (both forms) and a
  master key before and after it is disabled.
- **An outside authenticator's high S.** F3 is the authenticator's assertion exactly as it gave it, and xrpld refuses
  it. P3 is the same assertion after `passkey-assemble` made S low (`s_was_high` true, the same r), and xrpld applies
  it. This is the step a wallet needs between `navigator.credentials.get` and `submit`.
- **The SDK's checks agree with OpenSSL.** Before each submission the driver checked the SDK's signatures with
  OpenSSL:
  - each plain signature over `STX\0` and the fields;
  - each passkey signature's challenge (the base64url of the whole signing data), and its signature over
    authenticatorData and SHA-256 of clientDataJSON;
  - PA's `Signer` over `SMT\0`, its `BatchSigner` over `BCH\0`, and its claim over `CLM\0`.
- **Authority is not a signature question.** R4, L4 and D3 carry genuine signatures, so the SDK's `verify` says
  `true`. xrpld refuses them for who signed, and the engine (signing authority on) refuses them with xrpld's codes.
- **The fundings' SDK `verify` was not run.** §4 listed `true` for A1-A3, but the fundings go through the lab's shared
  funding helper, which does not call `verify`. They are secp256k1 transactions signed by the SDK's `sign-as`, and
  xrpld and the engine both applied them.

**The records.** The lab holds `privnet/drill-{transactions,ledgers}-2026-12-17-passkey-sdk.json`. They contain no
seed and no secret. The checks found only public keys, transaction and ledger hashes, and the engine's ledger keys.
