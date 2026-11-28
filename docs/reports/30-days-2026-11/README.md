# 30 days of independence (29 October – 27 November 2026)

For 30 UTC days in a row, this Rust validator signed only XRPL mainnet ledgers it had worked out for itself. Its engine applied every transaction, built each ledger from data fetched from mainnet peers, put the transactions in the order the network agreed, and computed the ledger hash. It signed when that hash equalled the one the network's trusted validators agreed on, and stayed silent when it did not.

![30 days of independence](30-days-summary.png)

| | |
|---|---|
| Days that count | **30 / 30** |
| Ledgers signed | **646,761** of 647,525 (99.88%) |
| Borrowed signatures | **0** |
| Perfect days (every ledger signed) | 16; lowest day 5 November at 98.94% |
| XRPScan 30-day agreement at the end of the run | **99.891%** (694 missed of 634,984); 100.000% over 24 hours |

Validator `nHUZefPLZQ7aAhDJqyAHVoG98Ss1eobdkFRGX6tUiQyWhEuYh5Sf`, domain `halcyon-names.io`. Its live score is on [XRPScan](https://xrpscan.com/validator/nHUZefPLZQ7aAhDJqyAHVoG98Ss1eobdkFRGX6tUiQyWhEuYh5Sf).

The full report: [30-days-of-independence.pdf](30-days-of-independence.pdf) (3 pages).

## How a day is counted

Every validation is tallied by its UTC day (`crates/xrpl-node/src/independence_days.rs`). A signature is **own** when the ledger hash it signs was computed by this validator's Rust engine, from peer data with its own transaction order, and equals the hash the trusted validators agreed on; otherwise the validator does not sign. A signature made without that check would be **borrowed**. A day counts when it has no borrowed signature, own ordering and peer data were on all day, and the signatures cover at least 98% of the ledgers between the day's first and last.

## Check the numbers yourself

`independence_days.json` is the tally exactly as the validator wrote it, copied after the last day closed. It also holds days before and after the window (the tally started on 20 October; 28 November is partial).

```
sha256  5659b03645912480332bc50375a74a49ceecf81ddcafffe4f04f1b82dfb5b64f  independence_days.json
```

Recompute the totals:

```sh
python3 - <<'EOF'
import json, datetime
d = json.load(open("independence_days.json"))["days"]
days = [(datetime.date(2026, 10, 29) + datetime.timedelta(i)).isoformat() for i in range(30)]
s = sum(d[k]["signed"] for k in days); l = sum(d[k]["last"] - d[k]["first"] + 1 for k in days)
b = sum(d[k]["borrowed"] for k in days)
ok = sum(1 for k in days if d[k]["borrowed"] == 0 and d[k]["order_on"] and d[k]["peers"]
         and d[k]["signed"] / (d[k]["last"] - d[k]["first"] + 1) >= 0.98)
print(f"{ok}/30 days count, {s:,} signed of {l:,} ({s/l:.4%}), {b} borrowed")
EOF
```

The first and last ledger of each day can be checked against any public ledger explorer.

To rebuild the PDF and the picture (needs `reportlab`, `Pillow` and the Lato fonts):

```sh
XS_FROZEN=xrpscan_end_of_run.json python3 make_report30.py independence_days.json report.pdf
python3 make_card.py independence_days.json summary.png
```

`xrpscan_end_of_run.json` keeps the XRPScan reading taken when the run ended (28 November 2026 00:11 UTC); without `XS_FROZEN` the script reads XRPScan live.

## The nine engine bugs found during the run

Each was exposed by a real mainnet ledger on which the validator's own result differed from the network's. Each was traced to the matching rule in rippled 3.4.1, reproduced in a failing test, fixed, and shipped in the patch shown. Because the validator signs only a hash it computed itself that matches the network's, a bug costs missed ledgers, never a wrong signature.

| Date | Ledger | What was wrong | Fix | Patch |
|---|---|---|---|---|
| 10-29 | 107,989,363 | SignerListSet: removing an old-style signer list gave back 1 owner count, not 2 + entries | b57328d | 1 |
| 10-30 | 108,008,726 | AMMCreate: checked funds before a frozen asset, so the result code differed | cccdec7 | 1 |
| 11-04 | 108,119,206 | TrustSet: a QualityIn of exactly 1.0 must be stored (only QualityOut is folded to 0) | b33685d | 1 |
| 11-07 | 108,167,573 | CheckCash: an expired Check is refused in preclaim | 33158ff | 2 |
| 11-08 | 108,199,014 | AccountDelete: AccountTxnID is stamped before the account root is erased | 8ffed72 | 2 |
| 11-14 | 108,321,532 | AMM: the pool's offer on a nearly empty pool | f21fe6d | 2 |
| 11-18 | 108,404,061 | Trust-line metadata: a currency code and its ISO spelling are one currency | 3e3c652 | 3 |
| 11-19 | 108,425,329 | NFTokenCreateOffer: a stranger's offer for a non-transferable token is a tef | 9437ab3 | 3 |
| 11-22 | 108,499,447 | Batch: a directory page erased and made again is a fresh object in the metadata | ff5072b | 4 |

Five came in the first two weeks and four in the last two; none since the 22 November patch.

## The four patches

Each passed every test suite and two replays of 60 and 98 mainnet ledgers byte for byte, then went live by warm restart. No day lost its count to a patch.

- **4 November:** the first three fixes above, network pseudo-transactions in the cross-check, and faster recovery after a hash failure.
- **14 November:** handling of network splits, and the Check, account-delete and AMM fixes.
- **19 November:** the trust-line record fix, faster catch-up after traffic surges, and the NFT offer rule.
- **22 November:** the vault and lending port (SingleAssetVault, LendingProtocol, LendingProtocolV1_1), ready before they activate on mainnet, and the Batch fix.

## Honest notes

- **Not the engine's fault:** three network splits (5, 9 and 10 November), when mainnet's own validators could not agree in time, and one overnight loss of the peer data source (13 November).
- **Still borrowed:** the starting state came from our own xrpld server, which also runs alongside as a witness. While running, every ledger comes from mainnet peers, and the validator sends its validations to about 120 peers as well as to four relay hubs.
- **Patched during the run:** the four patches above went in while the count was running.

## Next

The next 30-day run starts on 1 January 2027 with **frozen code** (no patches for 30 days) and **no xrpld at all**: the starting state loaded from mainnet peers alone.
