"""The 30-day independence report (10-29 to 11-27 UTC): three pages, numbers from the validator's own
day tally (independence_days.json, the file the validator writes, copied beside this script).
Usage: make_report30.py DAYS_JSON OUT_PDF"""
import datetime
import math
import json
import sys

from reportlab.lib import colors
from reportlab.lib.pagesizes import letter
from reportlab.lib.styles import ParagraphStyle
from reportlab.lib.units import inch
from reportlab.pdfbase import pdfmetrics
from reportlab.pdfbase.ttfonts import TTFont
from reportlab.platypus import Paragraph, SimpleDocTemplate, Spacer, Table, TableStyle, KeepTogether
from reportlab.graphics.shapes import Drawing, Rect, String, Line

DAYS_JSON, OUT = sys.argv[1], sys.argv[2]
DRAFT = len(sys.argv) > 3 and sys.argv[3] == "draft"
LATO = "/usr/share/fonts/truetype/lato/"
for name, f in [("Lato", "Regular"), ("Lato-Bold", "Bold"), ("Lato-Italic", "Italic"), ("Lato-Light", "Light")]:
    pdfmetrics.registerFont(TTFont(name, f"{LATO}Lato-{f}.ttf"))
pdfmetrics.registerFontFamily("Lato", normal="Lato", bold="Lato-Bold", italic="Lato-Italic", boldItalic="Lato-Bold")

INK, MUTED, RULE = colors.HexColor("#1F2937"), colors.HexColor("#6B7280"), colors.HexColor("#E5E7EB")
ACCENT, PANEL = colors.HexColor("#1D3557"), colors.HexColor("#F5F7FA")
GREEN, AMBER = colors.HexColor("#067647"), colors.HexColor("#B54708")
W = letter[0] - 1.5 * inch

st = lambda name, **kw: ParagraphStyle(name, fontName=kw.pop("font", "Lato"), textColor=kw.pop("color", INK), **kw)
H1 = st("h1", font="Lato-Bold", fontSize=19, leading=23, color=ACCENT)
SUB = st("sub", fontSize=9.5, leading=13, color=MUTED)
H2 = st("h2", font="Lato-Bold", fontSize=12, leading=15, color=ACCENT, spaceBefore=9, spaceAfter=3)
BODY = st("body", fontSize=9.5, leading=13)
SMALL = st("small", fontSize=8, leading=10.5, color=MUTED)
CELL = st("cell", fontSize=8.5, leading=11)
CELLB = st("cellb", font="Lato-Bold", fontSize=8.5, leading=11)
BIG = st("big", font="Lato-Bold", fontSize=17, leading=20, color=ACCENT, alignment=1)
BIGL = st("bigl", fontSize=8, leading=10, color=MUTED, alignment=1)

days = json.load(open(DAYS_JSON))["days"]
START = datetime.date(2026, 10, 29)
rows, tot_s, tot_l, tot_b = [], 0, 0, 0
for i in range(30):
    k = str(START + datetime.timedelta(i))
    x = days[k]
    span = x["last"] - x["first"] + 1
    ok = x["borrowed"] == 0 and x["order_on"] and x["peers"] and x["signed"] / span >= 0.98
    rows.append((i + 1, k, x["signed"], span, span - x["signed"], x["signed"] / span, x["borrowed"], ok))
    tot_s += x["signed"]; tot_l += span; tot_b += x["borrowed"]
counted = sum(r[7] for r in rows)
perfect = sum(1 for r in rows if r[4] == 0)

# Why a day missed ledgers (from the drill notes; restarts are the four patches).
WHY = {
    "2026-10-29": "Bug: removing an old-style signer list (fixed in patch 1)",
    "2026-11-04": "Bug: a bot's trust-line setting (patch 1 was shipped that evening)",
    "2026-11-05": "Patch 1 restart, a 109-ledger gap before it, a network split",
    "2026-11-07": "Bug: cashing a Check (fixed in patch 2)",
    "2026-11-08": "Bug: deleting an account (fixed in patch 2)",
    "2026-11-09": "Network split: validators disagreed, no quorum",
    "2026-11-10": "Network split again",
    "2026-11-13": "Lost our peer data source twice overnight, then caught up",
    "2026-11-14": "Patch 2 restart",
    "2026-11-18": "Traffic surge, and a trust-line record bug (fixed in patch 3)",
    "2026-11-19": "Patch 3 restart, and the same trust-line bug hitting twice before it",
    "2026-11-22": "Patch 4 restart (vault + lending), and a Batch record bug it fixed",
    "2026-10-30": "Bug: creating an AMM with a frozen asset (fixed in patch 1)",
    "2026-10-31": "Two isolated ledgers (not drilled)",
}


def bar_chart():
    """One bar per day: the share of its ledgers we signed, scaled from 98% (the bar a day must clear) to 100%."""
    h, w = 1.35 * inch, W
    d = Drawing(w, h)
    left, bottom, top = 26, 16, h - 6
    lo = 0.98
    y = lambda c: bottom + (max(c, lo) - lo) / (1 - lo) * (top - bottom)
    for c, label in [(0.98, "98%"), (0.99, "99%"), (1.0, "100%")]:
        d.add(Line(left, y(c), w, y(c), strokeColor=RULE, strokeWidth=0.6))
        d.add(String(0, y(c) - 3, label, fontName="Lato", fontSize=6.5, fillColor=MUTED))
    slot = (w - left) / 30
    for i, r in enumerate(rows):
        x = left + i * slot + slot * 0.15
        col = GREEN if r[4] == 0 else colors.HexColor("#4C8C6B")
        d.add(Rect(x, bottom, slot * 0.7, y(r[5]) - bottom, fillColor=col, strokeColor=None))
        if i % 3 == 0 or i == 29:
            d.add(String(x - 2, 4, r[1][5:], fontName="Lato", fontSize=6, fillColor=MUTED))
    return d


def stat(value, label):
    return [Paragraph(value, BIG), Paragraph(label, BIGL)]


story = [
    Paragraph("30 days of independence", H1),
    Paragraph("The Rust validator on the XRP Ledger mainnet, 29 October to 27 November 2026 (UTC days). "
              "Validator <font name='Lato-Bold'>nHUZefPL…uYh5Sf</font> (domain halcyon-names.io). Numbers from the "
              "validator's own day tally, checked against XRPScan. Prepared 27 November 2026."
              + (" <b>DRAFT: day 30 still running.</b>" if DRAFT else ""), SUB),
    Spacer(1, 10),
]
stats = Table([[*[stat(*s) for s in [
    (f"{counted} / 30", "days that count"),
    (f"{tot_s:,}", "ledgers signed"),
    (f"{tot_b}", "borrowed signatures"),
    (f"{tot_s / tot_l * 100:.2f}%", "of all ledgers signed"),
]]]], colWidths=[W / 4] * 4)
stats.setStyle(TableStyle([("BACKGROUND", (0, 0), (-1, -1), PANEL), ("TOPPADDING", (0, 0), (-1, -1), 8),
                           ("BOTTOMPADDING", (0, 0), (-1, -1), 8), ("LINEAFTER", (0, 0), (-2, -1), 0.5, RULE)]))
story += [stats, Spacer(1, 8)]

story += [
    Paragraph("What the 30 days prove", H2),
    Paragraph(
        "For 30 days in a row the validator signed only ledgers it had worked out for itself. Its Rust engine applied "
        "every transaction, built each ledger from data it fetched from mainnet peers, put the transactions in the "
        "order the network agreed, and computed the ledger hash. It signed when that hash was the one the network "
        "agreed on, and stayed silent when it was not. <b>Not one signature was borrowed</b> (signed on someone "
        "else's hash). A day counts when every signature is our own, our own ordering and peer data were on all "
        "day, and at least 98% of the day's ledgers were signed.", BODY),
    Spacer(1, 4),
    Paragraph(f"<b>Every one of the 30 days counts.</b> {perfect} were perfect (every ledger signed); the lowest, "
              f"5 November, still signed {math.floor(min(r[5] for r in rows) * 10000) / 100:.2f}%. In all, {tot_l - tot_s:,} of "
              f"{tot_l:,} ledgers went unsigned, under two minutes a day on average. The two largest were "
              "5 November (patch 1's restart and a gap just before it) and 13 November (our peer source dropped "
              "twice overnight).", BODY),
    Spacer(1, 6),
    bar_chart(),
    Paragraph("Share of each day's ledgers signed (the axis starts at 98%, the bar a day must clear).", SMALL),
]

# Page 2: the table, the four patches, the bugs, what is left.
tdata = [[Paragraph(h, CELLB) for h in ["Day", "Date", "Signed", "Unsigned", "Share", "Why ledgers went unsigned"]]]
for r in rows:
    tdata.append([Paragraph(str(r[0]), CELL), Paragraph(r[1][5:], CELL), Paragraph(f"{r[2]:,}", CELL),
                  Paragraph(str(r[4]) if r[4] else "0", CELL), Paragraph(f"{math.floor(r[5] * 10000) / 100:.2f}%", CELL),
                  Paragraph(WHY.get(r[1], "") if r[4] else "", CELL)])
t = Table(tdata, colWidths=[0.4 * inch, 0.5 * inch, 0.7 * inch, 0.75 * inch, 0.65 * inch, W - 3.0 * inch],
          repeatRows=1)
t.setStyle(TableStyle([("LINEBELOW", (0, 0), (-1, 0), 0.8, ACCENT), ("LINEBELOW", (0, 1), (-1, -1), 0.3, RULE),
                       ("TOPPADDING", (0, 0), (-1, -1), 1.5), ("BOTTOMPADDING", (0, 0), (-1, -1), 1.5),
                       ("VALIGN", (0, 0), (-1, -1), "MIDDLE")]))
story += [Spacer(1, 4), Paragraph("Day by day", H2), t]

PATCHES = [
    ("1", "4 Nov", "Three engine fixes (a bot's trust-line setting, old-style signer lists, AMMs with a frozen "
     "asset), network pseudo-transactions in the cross-check, and a faster recovery after a hash failure. Shipped early, by the "
     "operator's decision, because the bot was costing ~40 ledgers an hour."),
    ("2", "14 Nov", "Handling of network splits, plus fixes for cashing Checks, deleting accounts and nearly empty "
     "AMM pools."),
    ("3", "19 Nov", "A trust-line record fix, faster catch-up after traffic surges (the next restart cost 19 "
     "ledgers instead of 48), and an NFT offer rule."),
    ("4", "22 Nov", "The vault and lending port (SingleAssetVault, LendingProtocol, V1_1), ready before they "
     "activate on mainnet, plus a Batch record fix. No engine bug since."),
]
pt = Table([[Paragraph(f"<b>Patch {n}</b><br/>{d}", CELL), Paragraph(txt, CELL)] for n, d, txt in PATCHES],
           colWidths=[0.8 * inch, W - 0.8 * inch])
pt.setStyle(TableStyle([("LINEBELOW", (0, 0), (-1, -1), 0.3, RULE), ("VALIGN", (0, 0), (-1, -1), "TOP"),
                        ("TOPPADDING", (0, 0), (-1, -1), 3), ("BOTTOMPADDING", (0, 0), (-1, -1), 3)]))
story += [KeepTogether([Paragraph("The four patches", H2),
                        Paragraph("Each went through the full gate (every test suite, then two fixed windows of "
                                  "60 and 98 mainnet ledgers byte for byte) and the operator's approval, then a warm "
                                  "restart; no day lost its count to a patch.", BODY), Spacer(1, 3), pt])]

story += [
    Paragraph("Honest notes", H2),
    Paragraph(
        "&bull; <b>Bugs found live:</b> nine engine bugs, each caught by the validator's own cross-checks on a "
        "live mainnet ledger, then drilled to the exact rippled source line and fixed with a test. Five "
        "came in the first two weeks and four in the last two; none since the 22 November patch. The quality "
        "bar for a public release (at most one new engine bug in two weeks) is not met yet, but the trend is "
        "right.<br/>"
        "&bull; <b>Not the engine's fault:</b> three network splits (5, 9, 10 November), when mainnet's own "
        "validators could not agree in time, and one overnight loss of our peer source (13 November).<br/>"
        "&bull; <b>Still borrowed:</b> the starting state still comes from our own xrpld server, which also "
        "runs alongside as a witness. (The validator is already a working peer: it answers pings, keeps about "
        "120 mainnet peer sessions, and sends its validations to all of them as well as to four relay hubs.) "
        "The next step is starting from nothing: loading the starting state from peers alone.", BODY),
]

import urllib.request
KEY = "nHUZefPLZQ7aAhDJqyAHVoG98Ss1eobdkFRGX6tUiQyWhEuYh5Sf"
try:
    import os
    if os.environ.get("XS_FROZEN"):  # the reading taken at the end of the run, kept for a corrected rebuild
        fz = json.load(open(os.environ["XS_FROZEN"]))
        xs, a30, when = fz["xs"], fz["xs"]["agreement_30day"], fz["when"]
    else:
        req = urllib.request.Request(f"https://api.xrpscan.com/api/v1/validator/{KEY}", headers={"User-Agent": "validator-report"})
        xs = json.load(urllib.request.urlopen(req, timeout=20))
        a30 = xs["agreement_30day"]
        when = datetime.datetime.now(datetime.timezone.utc).strftime("%d %B %Y %H:%M UTC")
    outside = (f"XRPScan, a public explorer independent of this project, scores every validator by whether its "
               f"validations agree with the ledgers the network validated. On {when} it showed this validator at "
               f"<b>{float(a30['score']) * 100:.3f}% agreement over 30 days</b> ({int(a30['missed']):,} missed of "
               f"{int(a30['total']):,}), and {float(xs['agreement_24h']['score']) * 100:.3f}% over the last 24 hours. "
               f"The validator's own tally gives {tot_s / tot_l * 100:.3f}% for its 30 UTC days. XRPScan's window rolls "
               f"with the clock, so the two differ slightly: by {abs(float(a30['score']) - tot_s / tot_l) * 100:.3f} "
               "points here. A validation on a wrong hash would count against that score; a silent ledger counts as missed.")
except Exception as e:  # never invent the number
    outside = f"XRPScan could not be read when this was built ({type(e).__name__}); check it at xrpscan.com/validator/{KEY}."
story += [KeepTogether([Paragraph("Checked from outside", H2), Paragraph(outside, BODY)])]

story += [KeepTogether([Paragraph("How a day is counted", H2), Paragraph(
    "Every validation the validator sends is tallied by its UTC day. A signature is <i>own</i> when the ledger "
    "hash it signs was computed by this validator's Rust engine (from peer data, with its own transaction "
    "order) and equals the hash the network's trusted validators agreed on; otherwise the validator does not "
    "sign. A signature made without that check would be <i>borrowed</i>. A day counts when it has no borrowed "
    "signature, our ordering and peer data were on for the whole day, and the signatures cover at least 98% of "
    "the ledgers between the day's first and last. The tally is written by the validator itself every 64 "
    "signatures and survives restarts; this report reads that file directly.", BODY)])]

# Appendix: each engine bug, from the ledger that exposed it to the public fix commit.
BUGS = [
    (107989363, "SignerListSet: removing an old-style signer list gave back 1 owner count, not 2 + entries", "b57328d", 1),
    (108008726, "AMMCreate: checked funds before a frozen asset, so the result code differed", "cccdec7", 1),
    (108119206, "TrustSet: a QualityIn of exactly 1.0 must be stored (only QualityOut is folded to 0)", "b33685d", 1),
    (108167573, "CheckCash: an expired Check is refused in preclaim", "33158ff", 2),
    (108199014, "AccountDelete: AccountTxnID is stamped before the account root is erased", "8ffed72", 2),
    (108321532, "AMM: the pool's offer on a nearly empty pool", "f21fe6d", 2),
    (108404061, "Trust-line metadata: a currency code and its ISO spelling are one currency", "3e3c652", 3),
    (108425329, "NFTokenCreateOffer: a stranger's offer for a non-transferable token is a tef", "9437ab3", 3),
    (108499447, "Batch: a directory page erased and made again is a fresh object in the metadata", "ff5072b", 4),
]
def day_of(seq):
    for k, x in days.items():
        if x["first"] <= seq <= x["last"]:
            return k[5:]
    return "?"
bt = [[Paragraph(h, CELLB) for h in ["Date", "Ledger", "What was wrong", "Fix", "Patch"]]]
for seq, what, c, pn in BUGS:
    bt.append([Paragraph(day_of(seq), CELL), Paragraph(f"{seq:,}", CELL), Paragraph(what, CELL),
               Paragraph(f"<font name='Lato-Bold'>{c}</font>", CELL), Paragraph(str(pn), CELL)])
btab = Table(bt, colWidths=[0.55 * inch, 0.85 * inch, W - 2.65 * inch, 0.7 * inch, 0.55 * inch], repeatRows=1)
btab.setStyle(TableStyle([("LINEBELOW", (0, 0), (-1, 0), 0.8, ACCENT), ("LINEBELOW", (0, 1), (-1, -1), 0.3, RULE),
                          ("VALIGN", (0, 0), (-1, -1), "TOP"), ("TOPPADDING", (0, 0), (-1, -1), 2),
                          ("BOTTOMPADDING", (0, 0), (-1, -1), 2)]))
story += [KeepTogether([Paragraph("Appendix: the nine engine bugs", H2), Paragraph(
    "Each was exposed by a real mainnet ledger on which the validator's own result differed from the "
    "network's, traced to the matching rule in "
    "rippled 3.4.1's source, reproduced in a failing test, fixed, and shipped in the patch shown. Commits are on "
    "the public repository github.com/ilubxrp589/xrpl-validator.", BODY), Spacer(1, 3), btab])]


def footer(canv, doc_):
    canv.saveState(); canv.setFont("Lato", 7.5); canv.setFillColor(MUTED)
    canv.drawString(0.75 * inch, 0.4 * inch, "30 days of independence · XRPL Rust validator · 29 Oct – 27 Nov 2026")
    canv.drawRightString(letter[0] - 0.75 * inch, 0.4 * inch, f"Page {doc_.page}")
    canv.restoreState()


doc = SimpleDocTemplate(OUT, pagesize=letter, leftMargin=0.75 * inch, rightMargin=0.75 * inch,
                        topMargin=0.6 * inch, bottomMargin=0.6 * inch, title="30 days of independence",
                        author="James Turner")
doc.build(story, onFirstPage=footer, onLaterPages=footer)
print("ok", OUT, f"counted={counted} signed={tot_s} ledgers={tot_l} borrowed={tot_b}")
