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
