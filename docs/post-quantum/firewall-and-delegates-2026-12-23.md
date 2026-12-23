# What a firewall lets out, and what a delegate may do (2026-12-23)

Feature `pq`, AlphaNet's profile, behind the signing-authority switch. Read in XRPLF's public branches as AlphaNet's build
`c755b98` has them (our merge of them; its table of 141 transaction types is the one AlphaNet's server gives:
`server_definitions` `2E6A6538…`). Not on `main`, not in the live validator. It follows `second-signer-2026-12-23.md`, which
had the Firewall's second signature and left the rest of its rules out.

On AlphaNet on 2026-12-23 `Firewall` and `PermissionDelegationV1_1` are on, `FirewallLimits` is off.

## 1. What was missing

xrpld runs two checks around the signature that the engine did not have. `invokePreclaim`'s order: the sequence, the sponsor,
**`checkPermission`**, `checkSign`, **`checkFirewall`**, the fee, the type's own `preclaim`.
- The engine called every payment behind a firewall `Valid`, wherever it went.
- With a `Delegate` it decided nothing, the signature's authority included, and said so in a note.

## 2. The firewall (`mempool/authority/firewall.rs`)

An account with a `Firewall` entry (`tefFIREWALL_BLOCK` where refused):

1. **The fee.** Whoever pays it (the sponsor of the fee, else the `Delegate`, else the account) pays at most its own firewall's
   `MaxFee`. This runs for an account without a firewall too: its sponsor may have one.
2. **The type** (`firewall_action`, `alphanet_types.rs`; `.firewall` in `transactions.macro`): 48 are let through, 7 only to a
   destination, 86 are blocked, and so is any number the build does not have.
3. **Of those let through:** an AccountSet may not set asfDisableMaster or asfDefaultRipple; a SetRegularKey, a SignerListSet and a
   DelegateSet that grants something new need the counterparty's signature (`second-signer-2026-12-23.md`); a TrustSet with a
   limit above zero needs NoRipple on the account's side, set by it or already there; a PaymentChannelClaim with a `Balance`
   on the account's own channel asks about the channel's destination.
4. **To a destination** (Payment, EscrowCreate, PaymentChannelCreate, PaymentChannelFund, CheckCreate, NFTokenMint,
   NFTokenCreateOffer): one the account preauthorized with the same tag (no tag is tag 0). A Payment to itself, with `Paths`, or
   with a `SendMax` in another asset is blocked whatever its destination. For PaymentChannelFund it is the channel's. No
   destination: blocked.
5. **The limits,** once FirewallLimits is on (`tefFIREWALL_LIMIT`): what the transaction's own fields let out (`SendMax`, else
   `Amount`; a CheckCreate's `SendMax`; an NFT bid's `Amount`) and what the period has spent are at most the limit, summed as
   xrpld's `Number` rounds. A Payment to the backup account is not counted. The limit is on the account's root (XRP), on its
   side of the trust line, or on its MPToken; money the account issues has none. Without a limit the asset may leave, unless
   `UnlistedAssets` is 1. A new period starts a whole number of periods after `StartDate`, by the parent close time.

What really left is measured when the transaction is applied (`tecFIREWALL_LIMIT`). That takes the fee, so it is no refusal here.

**Its own types,** `preflight` and what of `preclaim` is not a `tec`: FirewallSet, WithdrawPreauth and FirewallLimitSet as in
their sources. A FirewallLimitSet nobody else signed may only tighten (`isLoosening`, else `temBAD_SIGNER`): a first limit
while other assets may leave, a lower amount, a longer period, or a limit deleted while unlisted assets are refused.

## 3. The delegate (`mempool/authority/delegate.rs`)

- **On which types** (`preflight1`, `temINVALID`): the 72 `.delegable` ones whose amendment is on, and AccountSet, of which only
  parts may be given.
- **What it may do** (`checkPermission`, `terNO_DELEGATE_PERMISSION`, held): the account's `Delegate` entry for it lists the type
  (its number plus one), or granular permissions of that type whose flags and fields, together, cover the transaction. Then a
  TrustSet must leave an existing line's limit as it is, and a Payment must be direct and either issue the account's own money to
  a holder that trusts it (`PaymentMint`) or give money back to its issuer, at most what the account holds (`PaymentBurn`,
  fixCleanup3_4_0).
- **Its signature** is judged as any sender's, for the delegate's account. The account's own key does not do.
- **A sponsor** (`checkSponsor`) deals with the delegate, not with the account, and may not pay a reserve (`temINVALID`).
- **The firewall** asked is the account's; the fee cap is the delegate's own.
- `DelegateSet::preflight`: at most ten permissions, none twice, only what may be given, never to itself.

## 4. Pending transactions (`in_flight.rs`)

A refusal of a firewall is `Held`, naming the transaction, while one that changes what it reads is pending: any FirewallSet, a
FirewallDelete, a WithdrawPreauth for that destination and tag, a FirewallLimitSet on that asset, a TrustSet on that line, a
PaymentChannelCreate of that channel. Those inside a Batch count as well.

**Known difference.** The engine reads what the last validated ledger says is spent. A payment that fits it, sent right after
another that has not been validated yet, is `Valid` here with a note that names the first; xrpld's open ledger has counted the
first already and may say `tefFIREWALL_LIMIT`.

## 5. What XRPLF has published since, and AlphaNet does not run yet

Two public branches of 5 December. The engine has their rules behind a switch of their own (`set_firewall_next`,
`pq_mempool_check --firewall-next on`), **off by default**, so that it is ready when AlphaNet takes them and answers by AlphaNet's
rules until then.

`xrplf/firewall` (172270878b):
- **The counterparty's signature lifts the fee cap** (`firewallCounterpartyType`: FirewallSet, FirewallDelete, WithdrawPreauth,
  SetRegularKey, SignerListSet), once it is good, when the account pays its own fee. In the build AlphaNet runs, a cap below what
  a counterparty-signed transaction costs cannot be raised by one, and the firewall cannot be deleted by one; somebody else can
  still pay that fee (§7).
- **Nobody signs both sides** (`preflightCheckCounterpartySigners`, `temMALFORMED`): no account and no key may sign both the
  transaction and the counterparty's signature.

`xrplf/firewall-destination-limits` (c2f773ea82), once FirewallLimits is on, for a Payment, an EscrowCreate, a
PaymentChannelCreate or -Fund and a CheckCreate:
- a destination the account preauthorized is bound by its own `DestinationLimits` alone (on its WithdrawPreauth entry, at most
  eight, one for each asset; with some, an asset they do not name is refused: `tefFIREWALL_LIMIT`), no longer by the account's
  limit or by `UnlistedAssets`;
- any other destination gets at most what is left of the account's limit (else `tefFIREWALL_BLOCK`), so a first limit above
  nothing now loosens;
- a FirewallLimitSet with a `Destination`, and a WithdrawPreauth with a `LimitAmount` and a `Period`.

How the two will be put together is XRPLF's to say. Our merge leaves FirewallLimitSet and DelegateSet, which the first branch does
not know, under the cap.

## 6. Tests

`tests/mempool_firewall.rs` (new), `what_a_firewall_lets_out_in_flight` in `tests/mempool_in_flight.rs`, and
`the_types_as_alphanets_source_declares_them` in `alphanet_types.rs`: every type's firewall class, whether it may be delegated and
its amendment, against `tests/vectors/alphanet_types_c755b98.json`, which a script reads out of XRPLF's `transactions.macro`. All
failed before the change. The three `next_…` tests judge the same rows with the switch off and on.

## 7. Live

The lab's drill `privnet/firewall_drill.py` (`privnet/firewall-and-delegates-2026-12-23.md` there): private networks of our merge, eight
kinds of key.

| Network | Rows | xrpld | The engine before (eb3f2c60) | The engine now |
|---|---|---|---|---|
| FA: the firewall, AlphaNet's amendments | 103 | 103 | 37 | 103 |
| FB: with FirewallLimits | 87 | 87 | 51 | 87 |
| DG: delegates | 95 | 95 | 38 | 95 |
| FN: the two branches of §5 merged in, the switch on | 83 | 83 | | 83 |

Of the 156 transactions xrpld refused in the first three, the engine before called 152 `Valid`; it refused none that xrpld applied. After
102 of the blocked rows the drill read the account back: its XRP and its sequence had not changed.

**A cap can lock a firewall on the build AlphaNet runs** (rows M3 to M7): with `MaxFee` at 15 drops, a FirewallSet and a FirewallDelete that
the counterparty signed, which cost 20, are `tefFIREWALL_BLOCK`. With a `Sponsor` for the fee, whose own firewall counts instead, the
same FirewallSet applies.
