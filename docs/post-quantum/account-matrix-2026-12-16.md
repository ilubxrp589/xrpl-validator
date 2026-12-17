# Every place a key signs: XRPLF's matrix, mirrored (L11, 2026-12-16)

XRPLF updated its migration page on 16 December 2026 (23:52 UTC) with a matrix, "Every place a key signs". This
note mirrors that matrix. Here our SDK makes every signature and every proof. Our engine checks every row against
XRPLF's xrpld 5f17c29 on a private network.

- §1: what XRPLF published.
- §2: how it is mirrored.
- §3: the expected verdicts, committed before the drill's first submission.
- §4: the results.

## 1. What XRPLF published

The page has four rows, one cell for each of six key types (secp256k1, Ed25519, ML-DSA-44, Falcon-512, SHRINCS, UOV):

1. **Master key.** A new account of the type signs one Payment.
2. **Regular key.** SetRegularKey names a key of the type on a secp256k1 account. That key signs one Payment, and
   the address stays the same.
3. **Multi-signed.** Two signers of the type, on a signer list with a quorum of 2, sign one Payment.
4. **Payment channel claim.** The channel key is of the type. It signs a claim, the claim is paid, and the channel is
   closed.

XRPLF's results:
- Every cell is "pass" except UOV's channel: "refused by rule". A PaymentChannelCreate with a UOV channel key gave
  `temMALFORMED` at submit.
- One more row, Lether, has a record only for Falcon-512: "13 transactions on 11 December 2026: convert, send and
  convert back, each tesSUCCESS". The other five say "no record".
- Their SHRINCS signs "without the counter", a 5,777-byte signature.
- Their signer is xrpld's own `sign` command, with no network.

## 2. The mirror

- **Columns.** XRPLF's six, plus ML-DSA-65 and SLH-DSA-SHA2-128s, which AlphaNet also accepts.
- **Rows.** Their four. Then a Lether run (authorize, convert, merge, send, convert back) from a Falcon-512 account,
  and one from an ML-DSA-44 account. The ML-DSA-44 run fills one of XRPLF's "no record" cells.
- **Signer.** OUR SDK, through `pq_referee` built from its `pq/lattice` branch (2bb4ebe, unchanged) with every key type
  and the lattice prover. No SDK change was needed: `sign-as`, `uov-sign`, `multisign`, `channel-claim`,
  `uov-pqkeyset-a`/`-b` and `lattice-*` cover every cell.
  - SHRINCS signs statelessly, without the counter (5,777 bytes), as XRPLF's did.
  - UOV signs by its 21-byte F1 reference. The key is published first with PQKeySet:
    - for an account's own key, proof (a);
    - for a regular key, proof (b), from the secp256k1 account;
    - each costs base + 1 drop per key-form byte (46,603 drops).
- **Checker.** The engine's `pq_mempool_check` from L10 (unchanged), run with `--signing-authority on --in-flight
  overlay`.
- **xrpld.** XRPLF's 5f17c29 (AlphaNet's build, built here), three classic validators on localhost.
- **Amendments.** AlphaNet's enabled amendments, read from its public RPC on 16 December: 80. 78 are on at genesis.
  - The other two, XChainBridge and fixXChainRewardRounding, are `VoteBehavior::Obsolete` in 5f17c29. The server
    vetoes an obsolete amendment, so no genesis vote enables it. Neither touches a row here.
  - The 13 that 5f17c29's `features.macro` marks `Supported::No` report "supported" in this build, as AlphaNet's
    must. They are on.
  - Correction, before the first submission: this note first said 68. That count left out those 12 as unsupported,
    and the drill's first start stopped at its amendment check, before any transaction, because the two obsolete ones
    were not on.
- **Accounts, per column:**
  - A, the column's account, whose master key is of that type;
  - K, a key of the type with no account (the regular key, and the second multi-signer);
  - G and W, secp256k1 accounts for the regular-key and multi-signed rows.
  - DD (secp256k1) is every Payment's destination and the channels' destination. SI (secp256k1) is the Lether issuer.
  - The two multi-signers are A and K. The channel is A's, with A's key as the channel key. DD claims 2 XRP with A's
    claim signature, then closes the channel with `tfClose`; the destination closes it at once.
- **Records** (lab, not committed): `privnet/drill-{transactions,ledgers}-2026-12-16-account-matrix.json`, mode `am`.
  Seeds and lattice keys stay in the drill's memory. The lattice keys reach the referee on standard input.

## 3. Expected verdicts (written before the first submission)

The 26 fundings come first, back to back from the genesis account: `tesSUCCESS`, the engine `Valid`. Then:

| Row | Column | What | xrpld | engine | predicted | XRPLF's cell |
|---|---|---|---|---|---|---|
| S1 | secp256k1 | Payment (1 XRP) by a new secp256k1 account, signed with its master key | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| S2a | secp256k1 | SetRegularKey on a secp256k1 account: a secp256k1 key with no account of its own | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| S2b | secp256k1 | Payment (1 XRP) from that account, signed by the secp256k1 regular key; the address the same | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| S3a | secp256k1 | SignerListSet on a secp256k1 account: two secp256k1 signers (the row-1 account and the row-2 key), weight 1 each, quorum 2 | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| S3b | secp256k1 | Payment (1 XRP) multi-signed by the two secp256k1 signers | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| S4a | secp256k1 | PaymentChannelCreate (10 XRP) by the secp256k1 account, its secp256k1 key as the channel key | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| S4b | secp256k1 | PaymentChannelClaim (2 XRP) by the destination with a claim signed by the secp256k1 channel key: paid | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| S4c | secp256k1 | PaymentChannelClaim tfClose by the destination: the channel closed | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| E1 | Ed25519 | Payment (1 XRP) by a new Ed25519 account, signed with its master key | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| E2a | Ed25519 | SetRegularKey on a secp256k1 account: a Ed25519 key with no account of its own | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| E2b | Ed25519 | Payment (1 XRP) from that account, signed by the Ed25519 regular key; the address the same | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| E3a | Ed25519 | SignerListSet on a secp256k1 account: two Ed25519 signers (the row-1 account and the row-2 key), weight 1 each, quorum 2 | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| E3b | Ed25519 | Payment (1 XRP) multi-signed by the two Ed25519 signers | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| E4a | Ed25519 | PaymentChannelCreate (10 XRP) by the Ed25519 account, its Ed25519 key as the channel key | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| E4b | Ed25519 | PaymentChannelClaim (2 XRP) by the destination with a claim signed by the Ed25519 channel key: paid | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| E4c | Ed25519 | PaymentChannelClaim tfClose by the destination: the channel closed | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| D1 | ML-DSA-44 | Payment (1 XRP) by a new ML-DSA-44 account, signed with its master key | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| D2a | ML-DSA-44 | SetRegularKey on a secp256k1 account: a ML-DSA-44 key with no account of its own | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| D2b | ML-DSA-44 | Payment (1 XRP) from that account, signed by the ML-DSA-44 regular key; the address the same | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| D3a | ML-DSA-44 | SignerListSet on a secp256k1 account: two ML-DSA-44 signers (the row-1 account and the row-2 key), weight 1 each, quorum 2 | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| D3b | ML-DSA-44 | Payment (1 XRP) multi-signed by the two ML-DSA-44 signers | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| D4a | ML-DSA-44 | PaymentChannelCreate (10 XRP) by the ML-DSA-44 account, its ML-DSA-44 key as the channel key | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| D4b | ML-DSA-44 | PaymentChannelClaim (2 XRP) by the destination with a claim signed by the ML-DSA-44 channel key: paid | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| D4c | ML-DSA-44 | PaymentChannelClaim tfClose by the destination: the channel closed | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| F1 | Falcon-512 | Payment (1 XRP) by a new Falcon-512 account, signed with its master key | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| F2a | Falcon-512 | SetRegularKey on a secp256k1 account: a Falcon-512 key with no account of its own | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| F2b | Falcon-512 | Payment (1 XRP) from that account, signed by the Falcon-512 regular key; the address the same | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| F3a | Falcon-512 | SignerListSet on a secp256k1 account: two Falcon-512 signers (the row-1 account and the row-2 key), weight 1 each, quorum 2 | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| F3b | Falcon-512 | Payment (1 XRP) multi-signed by the two Falcon-512 signers | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| F4a | Falcon-512 | PaymentChannelCreate (10 XRP) by the Falcon-512 account, its Falcon-512 key as the channel key | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| F4b | Falcon-512 | PaymentChannelClaim (2 XRP) by the destination with a claim signed by the Falcon-512 channel key: paid | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| F4c | Falcon-512 | PaymentChannelClaim tfClose by the destination: the channel closed | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| H1 | SHRINCS | Payment (1 XRP) by a new SHRINCS account, signed with its master key | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| H2a | SHRINCS | SetRegularKey on a secp256k1 account: a SHRINCS key with no account of its own | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| H2b | SHRINCS | Payment (1 XRP) from that account, signed by the SHRINCS regular key; the address the same | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| H3a | SHRINCS | SignerListSet on a secp256k1 account: two SHRINCS signers (the row-1 account and the row-2 key), weight 1 each, quorum 2 | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| H3b | SHRINCS | Payment (1 XRP) multi-signed by the two SHRINCS signers | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| H4a | SHRINCS | PaymentChannelCreate (10 XRP) by the SHRINCS account, its SHRINCS key as the channel key | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| H4b | SHRINCS | PaymentChannelClaim (2 XRP) by the destination with a claim signed by the SHRINCS channel key: paid | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| H4c | SHRINCS | PaymentChannelClaim tfClose by the destination: the channel closed | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| U0 | UOV | PQKeySet proof (a): the new UOV account publishes its key (base + 1 drop per key-form byte) | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| U1 | UOV | Payment (1 XRP) by a new UOV account, signed with its master key | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| U2p | UOV | PQKeySet proof (b): the secp256k1 account publishes the UOV key it then names, with a 135-byte PQKeySignature | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| U2a | UOV | SetRegularKey on a secp256k1 account: a UOV key with no account of its own | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| U2b | UOV | Payment (1 XRP) from that account, signed by the UOV regular key; the address the same | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| U3a | UOV | SignerListSet on a secp256k1 account: two UOV signers (the row-1 account and the row-2 key), weight 1 each, quorum 2 | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| U3b | UOV | Payment (1 XRP) multi-signed by the two UOV signers | tesSUCCESS → tesSUCCESS | `Valid` | — | pass |
| U4a | UOV | PaymentChannelCreate by the UOV account, its 21-byte F1 reference as the channel key: refused by rule (a channel takes no UOV key) | temMALFORMED | `Invalid:temMALFORMED` | — | refused by rule |
| M1 | ML-DSA-65 | Payment (1 XRP) by a new ML-DSA-65 account, signed with its master key | tesSUCCESS → tesSUCCESS | `Valid` | — | not in their table |
| M2a | ML-DSA-65 | SetRegularKey on a secp256k1 account: a ML-DSA-65 key with no account of its own | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| M2b | ML-DSA-65 | Payment (1 XRP) from that account, signed by the ML-DSA-65 regular key; the address the same | tesSUCCESS → tesSUCCESS | `Valid` | — | not in their table |
| M3a | ML-DSA-65 | SignerListSet on a secp256k1 account: two ML-DSA-65 signers (the row-1 account and the row-2 key), weight 1 each, quorum 2 | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| M3b | ML-DSA-65 | Payment (1 XRP) multi-signed by the two ML-DSA-65 signers | tesSUCCESS → tesSUCCESS | `Valid` | — | not in their table |
| M4a | ML-DSA-65 | PaymentChannelCreate (10 XRP) by the ML-DSA-65 account, its ML-DSA-65 key as the channel key | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| M4b | ML-DSA-65 | PaymentChannelClaim (2 XRP) by the destination with a claim signed by the ML-DSA-65 channel key: paid | tesSUCCESS → tesSUCCESS | `Valid` | — | not in their table |
| M4c | ML-DSA-65 | PaymentChannelClaim tfClose by the destination: the channel closed | tesSUCCESS → tesSUCCESS | `Valid` | — | not in their table |
| P1 | SLH-DSA-SHA2-128s | Payment (1 XRP) by a new SLH-DSA-SHA2-128s account, signed with its master key | tesSUCCESS → tesSUCCESS | `Valid` | — | not in their table |
| P2a | SLH-DSA-SHA2-128s | SetRegularKey on a secp256k1 account: a SLH-DSA-SHA2-128s key with no account of its own | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| P2b | SLH-DSA-SHA2-128s | Payment (1 XRP) from that account, signed by the SLH-DSA-SHA2-128s regular key; the address the same | tesSUCCESS → tesSUCCESS | `Valid` | — | not in their table |
| P3a | SLH-DSA-SHA2-128s | SignerListSet on a secp256k1 account: two SLH-DSA-SHA2-128s signers (the row-1 account and the row-2 key), weight 1 each, quorum 2 | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| P3b | SLH-DSA-SHA2-128s | Payment (1 XRP) multi-signed by the two SLH-DSA-SHA2-128s signers | tesSUCCESS → tesSUCCESS | `Valid` | — | not in their table |
| P4a | SLH-DSA-SHA2-128s | PaymentChannelCreate (10 XRP) by the SLH-DSA-SHA2-128s account, its SLH-DSA-SHA2-128s key as the channel key | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| P4b | SLH-DSA-SHA2-128s | PaymentChannelClaim (2 XRP) by the destination with a claim signed by the SLH-DSA-SHA2-128s channel key: paid | tesSUCCESS → tesSUCCESS | `Valid` | — | not in their table |
| P4c | SLH-DSA-SHA2-128s | PaymentChannelClaim tfClose by the destination: the channel closed | tesSUCCESS → tesSUCCESS | `Valid` | — | not in their table |
| X1 | issuer | MPTokenIssuanceCreate by the issuer (secp256k1): CanLock, CanTransfer, CanClawback, CanHoldConfidentialBalance | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| XF1 | Falcon-512 | MPTokenAuthorize by the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | — | ran |
| XD1 | ML-DSA-44 | MPTokenAuthorize by the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | — | no record |
| XF2 | Falcon-512 | Payment of 1,000 of the MPT from the issuer to the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| XD2 | ML-DSA-44 | Payment of 1,000 of the MPT from the issuer to the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| X2 | issuer | MPTokenIssuanceSet: the issuer's lattice key and its register proof (our prover) | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | (setup) |
| XF3 | Falcon-512 | ConfidentialMPTConvert 500 by the Falcon-512 account, with its lattice key and register proof | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | ran |
| XD3 | ML-DSA-44 | ConfidentialMPTConvert 500 by the ML-DSA-44 account, with its lattice key and register proof | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | no record |
| XF4 | Falcon-512 | ConfidentialMPTMergeInbox by the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | ran |
| XD4 | ML-DSA-44 | ConfidentialMPTMergeInbox by the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | no record |
| XF5 | Falcon-512 | ConfidentialMPTSend 100 from the Falcon-512 account to the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | ran |
| XD5 | ML-DSA-44 | ConfidentialMPTSend 50 from the ML-DSA-44 account to the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | no record |
| XF6 | Falcon-512 | ConfidentialMPTConvertBack 200 by the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | ran |
| XD6 | ML-DSA-44 | ConfidentialMPTConvertBack 200 by the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | no record |

78 rows, after the fundings.

**Expected tally.**
- 104 rows: 26 fundings and 78 above. 104 of 104 as expected. xrpld and the engine agree on every row, the UOV
  channel included (both refuse it with `temMALFORMED`).
- **Cells.** 32 for rows 1-4: 31 pass, and UOV's channel refused by rule. Lether passes for both accounts.
- **Against XRPLF.**
  - Their 24 published cells: the same answer in each.
  - Their Lether record (Falcon-512): the same.
  - Ten of our cells have nothing of theirs to compare with: the ML-DSA-44 Lether run ("no record" there), and the
    eight cells of the ML-DSA-65 and SLH-DSA columns (not in their table).

## 4. Results (2026-12-17, 03:14-03:20 UTC)

xrpld `0.0.0-dev+5f17c29`, three classic validators. The drill checked that 78 amendments were on.
- Referee: `pq_referee` from the SDK's `pq/lattice` (2bb4ebe) with every key type and the lattice prover, sha256
  `e83ca984…`.
- Checker: L10's `pq_mempool_check`, run with `--signing-authority on --in-flight overlay`.
- The expected verdicts (§3) and their amendment correction were committed before the first submission.
- The first start (03:12 UTC) stopped at its amendment check, before any transaction: 66 of the 68 it asked for were
  on (§2). It is not counted as a run.

**Tally.**
- 104 rows: 26 fundings and 78 others. **102 of 104 as the table expects.**
- xrpld against the engine: **104 agree**. None documented, no mismatch.
- The two others (XF5, XD5) are the table's error, not the engine's. Both are confidential Sends between the two Lether
  accounts. xrpld applied them with `tecNO_PERMISSION`: in 5f17c29 a confidential Send's destination needs
  DepositAuth. L9's setup set it (S6-S8); this table forgot. The engine predicted exactly that code, "a lattice
  destination needs DepositAuth". A `tec` is applied only after `checkSign` passes, so each Falcon-512 and ML-DSA-44
  signature on those Sends was accepted. Not re-run.
- No row but the fundings carries an in-flight note (the 25 fundings after the first, back to back from genesis, as in
  L9).

**The matrix against XRPLF's.**

| Row | secp256k1 | Ed25519 | ML-DSA-44 | Falcon-512 | SHRINCS | UOV | ML-DSA-65 | SLH-DSA-SHA2-128s |
|---|---|---|---|---|---|---|---|---|
| 1 master key | pass (= XRPLF) | pass (=) | pass (=) | pass (=) | pass (=) | pass (=) | pass (new) | pass (new) |
| 2 regular key | pass (=) | pass (=) | pass (=) | pass (=) | pass (=) | pass (=) | pass (new) | pass (new) |
| 3 multi-signed | pass (=) | pass (=) | pass (=) | pass (=) | pass (=) | pass (=) | pass (new) | pass (new) |
| 4 channel claim | pass (=) | pass (=) | pass (=) | pass (=) | pass (=) | refused by rule (=) | pass (new) | pass (new) |
| Lether | — | — | **differs** (XRPLF: no record) | **differs** from XRPLF's "ran" | — | — | — | — |

- **Rows 1-4: all 24 of XRPLF's published cells give the same answer.** Each pass is every row of the cell applied
  with `tesSUCCESS` and judged `Valid` by the engine.
  - Row 4 includes the claim paid and the channel gone from the validated ledger after `tfClose`.
  - UOV's channel is refused by rule as XRPLF found: `temMALFORMED` at submit, never in a ledger. The engine says
    `Invalid temMALFORMED`.
  - The eight cells of the ML-DSA-65 and SLH-DSA columns, not in XRPLF's table, pass.
- **Lether, plainly:** our cell differs from XRPLF's Falcon-512 record, and the cause is our setup, not the key type.
  - XRPLF's 13 transactions (convert, send, convert back) were each `tesSUCCESS`.
  - Ours, from the Falcon-512 account and from the ML-DSA-44 account: MPTokenAuthorize, Convert (with the register
    proof), MergeInbox and ConvertBack were each `tesSUCCESS`, and the engine predicted `tesSUCCESS` for each lattice
    one.
  - The Send was `tecNO_PERMISSION`: the destination had no DepositAuth (above). So no confidential amount moved
    between the two accounts.

**Sizes (bytes).** A Payment signed with each master key:
- secp256k1 193, Ed25519 187, ML-DSA-44 3,824, Falcon-512 1,655, SHRINCS 5,917 (stateless), UOV 246 (21-byte
  reference);
- ML-DSA-65 5,353, SLH-DSA 7,980.

XRPLF's are 5 bytes smaller in each of their six (189 … 241); ours carry a `LastLedgerSequence`.
- Multi-signed: 7,616 for ML-DSA-44, 11,802 for SHRINCS and 15,928 for SLH-DSA.
- Lether:
  - Sends: 52,740 from Falcon-512 and 54,903 from ML-DSA-44.
  - Our prover: register proofs 25.4 KB (62-69 ms), Send proofs 40.1 KB (105-110 ms), convert-back proofs 30.9 KB
    (67-167 ms).

**Records** (lab, not committed): `privnet/drill-{transactions,ledgers}-2026-12-16-account-matrix.json`. Seeds stayed in
the drill's memory, and the lattice keys went to the referee on standard input. The records hold no seed or secret:
the checks found none, and every 64-hex field in them is a hash, a ledger or entry key, or a public id.

## 5. Lether again, with DepositAuth: expected verdicts (written before its first submission)

The Lether rows run again as a second, separate record. The first record stays as it is, with its table error noted
in §4. This run uses a fresh private network with the same build, the same 78 amendments, the same checker and the same
referee. Mode `am-lether`; records `privnet/drill-{transactions,ledgers}-2026-12-16-account-matrix-lether.json`.

The difference from the first run: each Send's destination sets asfDepositAuth and preauthorizes its sender. It does
this after the issuer's MPT payments, which DepositAuth would otherwise refuse. In 5f17c29 a confidential Send applies
only to a destination with DepositAuth, and only from a preauthorized sender (or one carrying credentials). Otherwise
it is `tecNO_PERMISSION`; the engine's reason is "a lattice destination needs DepositAuth".

**The drill now does this by default.** Four tables forgot it: L8 D2, L9 K1b/K3b/M1b, L10, and §3 here. The lab
driver's Lether rows (`lether_rows` in `three_drill.py`) now work as follows:
- every Send's destination gets an AccountSet asfDepositAuth row and a DepositPreauth row for its sender;
- a table that expects a Send to apply without both rows before it fails an assertion when it is built;
- before each Send, the drill checks the validated ledger (`account_info` flags and `deposit_authorized`). It stops
  before submitting if the table expects `tesSUCCESS` and the ledger would refuse.

The 3 fundings (AF Falcon-512, AD ML-DSA-44, SI secp256k1) come first, each `tesSUCCESS`, the engine `Valid`. Then:

| Row | Column | What | xrpld | engine | predicted | XRPLF's cell |
|---|---|---|---|---|---|---|
| X1 | issuer | MPTokenIssuanceCreate by the issuer (secp256k1): CanLock, CanTransfer, CanClawback, CanHoldConfidentialBalance | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| XF1 | Falcon-512 | MPTokenAuthorize by the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | — | ran |
| XD1 | ML-DSA-44 | MPTokenAuthorize by the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | — | no record |
| XF2 | Falcon-512 | Payment of 1,000 of the MPT from the issuer to the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| XD2 | ML-DSA-44 | Payment of 1,000 of the MPT from the issuer to the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | — | (setup) |
| XFd | Falcon-512 | AccountSet asfDepositAuth by the Falcon-512 account (a confidential Send's destination needs it) | tesSUCCESS → tesSUCCESS | `Valid` | — | ran |
| XDd | ML-DSA-44 | AccountSet asfDepositAuth by the ML-DSA-44 account (a confidential Send's destination needs it) | tesSUCCESS → tesSUCCESS | `Valid` | — | no record |
| XDpF | ML-DSA-44 | DepositPreauth by the ML-DSA-44 account: it authorizes the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | — | no record |
| XFpD | Falcon-512 | DepositPreauth by the Falcon-512 account: it authorizes the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | — | ran |
| X2 | issuer | MPTokenIssuanceSet: the issuer's lattice key and its register proof (our prover) | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | (setup) |
| XF3 | Falcon-512 | ConfidentialMPTConvert 500 by the Falcon-512 account, with its lattice key and register proof | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | ran |
| XD3 | ML-DSA-44 | ConfidentialMPTConvert 500 by the ML-DSA-44 account, with its lattice key and register proof | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | no record |
| XF4 | Falcon-512 | ConfidentialMPTMergeInbox by the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | ran |
| XD4 | ML-DSA-44 | ConfidentialMPTMergeInbox by the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | no record |
| XF5 | Falcon-512 | ConfidentialMPTSend 100 from the Falcon-512 account to the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | ran |
| XD5 | ML-DSA-44 | ConfidentialMPTSend 50 from the ML-DSA-44 account to the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | no record |
| XF6 | Falcon-512 | ConfidentialMPTConvertBack 200 by the Falcon-512 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | ran |
| XD6 | ML-DSA-44 | ConfidentialMPTConvertBack 200 by the ML-DSA-44 account | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | no record |

18 rows, after the fundings.

**Expected tally:**
- 21 rows (3 fundings and 18 above): 21 of 21 as expected, xrpld and the engine agreeing on every one.
- The Lether cell passes for both accounts. The Falcon-512 cell then gives the same answer as XRPLF's record: convert,
  send and convert back, each `tesSUCCESS`. The ML-DSA-44 cell is new (XRPLF: no record).

## 6. Lether again, with DepositAuth: results (2026-12-17, 03:23-03:26 UTC)

Fresh private network, the same build, 78 amendments, checker and referee. §5 was committed before the first
submission.

- **21 of 21 as expected.** xrpld against the engine: **21 agree**, no mismatch.
- **Both Sends apply with `tesSUCCESS`.** One goes Falcon-512 → ML-DSA-44 (100), the other ML-DSA-44 → Falcon-512
  (50). The engine predicted `tesSUCCESS` for each, as it did for each Convert, MergeInbox, ConvertBack and the issuer
  key.
- **The Lether cell passes for both accounts.**
  - Falcon-512: authorize, convert, merge, send and convert back, each `tesSUCCESS`, the same answer as XRPLF's record.
  - ML-DSA-44: the same, a cell XRPLF has no record for.
- Our prover's proofs:
  - register 25.4 KB (58-72 ms);
  - Send 40.1 KB (114-281 ms);
  - convert-back 30.8-30.9 KB (123-148 ms).
- The Sends are 52,723 bytes (Falcon-512) and 54,904 bytes (ML-DSA-44).
- Only the two fundings after the first carry an in-flight note, back to back from genesis.

**The matrix, both records together.** XRPLF's 24 published cells for rows 1-4 and its Lether record (Falcon-512)
all give the same answer as ours. Our nine cells with nothing of theirs to compare are new, and all pass: the eight
ML-DSA-65 and SLH-DSA cells, and the ML-DSA-44 Lether run.

**Records** (lab, not committed): `privnet/drill-{transactions,ledgers}-2026-12-16-account-matrix-lether.json`. The
checks found no seed or secret.
