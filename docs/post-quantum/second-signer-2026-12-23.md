# AlphaNet's other types, and who must sign second (2026-12-23)

Feature `pq`, AlphaNet's profile. Read in XRPLF's public branches as AlphaNet's build `c755b98` numbers them (our merge of
them: `server_definitions` `2E6A6538…`). Not on `main`, not in the live validator.

## 1. What was wrong

The mempool check promises never to refuse what xrpld accepts. On AlphaNet's rules it broke that promise twice:

1. **53 transaction types were refused by their number** (`invalidTransaction: Invalid transaction type 211`): `type_feature`
   listed the types rippled 3.5.0 and the post-quantum branches have, not the rest of AlphaNet's: contracts, the Firewall,
   repos, coupons, token issuance, options, perpetual futures, managed vaults, subscriptions, `LoanTransfer`,
   `BeneficiarySet`. 52 of them belong to amendments that were on on AlphaNet on 2026-12-16 (all but `FirewallLimitSet`).
2. **A `CounterpartySignature` was refused on every type but LoanSet.** AlphaNet's templates have it on nine:

| Type | | The second signer |
|---|---|---|
| LoanSet | optional | the `Counterparty`, or the loan broker's owner (ported earlier the same day) |
| LoanTransfer (243) | optional | the `Counterparty`, or the owner of the broker the sender does not own |
| SetRegularKey, SignerListSet | optional | the firewall's counterparty; required behind a firewall |
| DelegateSet | optional | the same, when it grants a permission the delegate does not have (FirewallLimits) |
| FirewallSet (211) | optional | the firewall's counterparty; none on the one that creates it |
| FirewallDelete (212), WithdrawPreauth (213) | required | the firewall's counterparty |
| FirewallLimitSet (241) | optional | the same, when it loosens a limit |

On mainnet's rules (rippled 3.5.0) both answers were right and stay as they are: it has none of these types, and only LoanSet
takes that signature. `xrplf/quantum`'s profile stays as it is too.

## 2. What it checks now

`mempool/alphanet_types.rs`, for the 53 types: the amendment (`temDISABLED`), the universal flag mask where the type uses
it, the signatures, the sequence, the fee floor and who may sign. **Their own rules are not ported**: such a transaction may be
`Valid` here and refused by xrpld (the Firewall's four are, since later the same day).

The fee: each signer of the second signature adds a base fee, on every type that takes one (`calculateCounterpartyFee`), for
SetRegularKey's free key too. AMMBinCreate and OptionPairCreate cost an owner reserve; ContractCreate and ContractModify that
much more, and 500 drops for each byte of code. ContractCall's gas is not counted.

`mempool/authority/second.rs`, for the second signature, judged as a sender's is (the key, the regular key, the signer list)
for the account the rule names:

| Where xrpld checks it | Types | Before it |
|---|---|---|
| `checkSign`, after the sender's | LoanTransfer | |
| `checkFirewall`, after `checkSign`, before the fee | SetRegularKey, SignerListSet, DelegateSet | nobody signed second: `tefFIREWALL_BLOCK` |
| the type's `preclaim`, after the fee | FirewallSet, FirewallDelete, WithdrawPreauth, FirewallLimitSet | what answers with a `tec` (no such firewall, another account's, a duplicate, no such destination or line): the fee is taken, so the engine says `Valid` |

Three points that are easy to get wrong:
- The Firewall's signer is the counterparty **the ledger's entry names**. A FirewallSet that names a new counterparty is signed
  by the old one.
- Without a firewall nobody has to sign second, and then nobody checks **who** did: xrpld applies a SetRegularKey that a
  stranger signed second. The signature itself must still be good.
- The owner alone may set `UnlistedAssets` to 1, and nothing else with it, once FirewallLimits is on.

**Pending transactions** (`in_flight.rs`): a FirewallSet with a `Counterparty`, a FirewallDelete, a DelegateSet and a
LoanTransfer change whose signature a later transaction needs. A refusal that reads what one of them changes is `Held`, naming
it. A loan or a broker that is not in the validated ledger is `Held` as well (`temBAD_SIGNER`; for LoanSet too, which was
`Invalid`): it may be in the open ledger already.

**Since later the same day** (`firewall-and-delegates-2026-12-23.md`): whether a FirewallLimitSet nobody else signed loosens a limit
(`temBAD_SIGNER`), and the rest of `checkFirewall` (the types a firewall blocks, its `MaxFee`, its preauthorized destinations, its
limits). `checkFirewall` is `mempool/authority/firewall.rs` now.

Found on the way: the token an `Issue` names was read with its sequence bytes in the wrong order (`ledger_overlay.rs`). It
changed no answer: every type with such a field is one whose writes the record calls unclear.

## 3. Tests

`tests/mempool_authority.rs`: `alphanets_own_types_are_not_refused_for_their_number` (each type, its amendment on and off, and
`xrplf/quantum`'s rules), `where_a_counterparty_signature_may_stand`, `loan_transfer_signing_authority`,
`firewall_counterparty_signing_authority`, `key_changes_behind_a_firewall`, `what_a_second_signature_costs`,
`the_firewalls_types_inside_a_batch`. `tests/mempool_in_flight.rs`: `whose_second_signature_in_flight`. All failed before the
change.

`tests/pq_alphanet_mempool.rs`: the 194 real AlphaNet transactions of the soak of 9 December. 45 are of these types, one of
each, and were recorded, not judged; AlphaNet applied every one. The engine now says `Valid` to all 45, and to all 194.

## 4. Live

The lab's drill `privnet/second_signer_drill.py` (`privnet/second-signer-2026-12-23.md` there): three private networks of our merge,
eight kinds of key, 238 transactions. xrpld as expected on all of them. The engine before this change (da4d456f): 17 of 238; it
refused 138 that xrpld applied and called 16 `Valid` that xrpld refused. With it: 238 of 238.
