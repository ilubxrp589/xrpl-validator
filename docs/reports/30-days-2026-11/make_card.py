import json, math, datetime, sys
from PIL import Image, ImageDraw, ImageFont
days = json.load(open(sys.argv[1]))["days"]
start = datetime.date(2026, 10, 29)
rows = []
for i in range(30):
    d = start + datetime.timedelta(days=i); r = days[d.isoformat()]
    led = r["last"] - r["first"] + 1
    rows.append((d, r["signed"], led, r["signed"] / led))
tot_s = sum(r[1] for r in rows); tot_l = sum(r[2] for r in rows)
assert tot_s == 646761 and tot_l == 647525
K = 2; W, H = 1600 * K, 900 * K
BG = (11, 15, 20); CARD = (20, 27, 35); LINE = (44, 55, 68); TXT = (236, 241, 245); MUTED = (140, 155, 170)
GREEN = (46, 204, 113); GREEN2 = (30, 120, 75); ACC = (95, 170, 255)
F = "/usr/share/fonts/truetype/lato/Lato-"
def f(w, s): return ImageFont.truetype(F + w + ".ttf", s * K)
im = Image.new("RGB", (W, H), BG); dr = ImageDraw.Draw(im)
X0 = 80 * K
dr.text((X0, 60 * K), "30 days of independence", font=f("Black", 64), fill=TXT)
dr.text((X0, 140 * K), "A Rust validator on XRPL mainnet  ·  29 Oct – 27 Nov 2026 (UTC)  ·  every signed hash computed by its own engine", font=f("Regular", 24), fill=MUTED)
tiles = [("30 / 30", "days that count"), ("646,761", "ledgers signed"), ("0", "borrowed signatures"), ("99.89%", "XRPScan 30-day agreement")]
tw = (W - 2 * X0 - 3 * 24 * K) // 4; ty = 200 * K; th = 150 * K
for i, (big, small) in enumerate(tiles):
    x = X0 + i * (tw + 24 * K)
    dr.rounded_rectangle([x, ty, x + tw, ty + th], radius=16 * K, fill=CARD, outline=LINE, width=K)
    col = GREEN if big == "0" else TXT
    dr.text((x + 30 * K, ty + 22 * K), big, font=f("Black", 54), fill=col)
    dr.text((x + 30 * K, ty + 98 * K), small, font=f("Regular", 22), fill=MUTED)
# chart
cx0, cx1 = X0 + 70 * K, W - X0; cy0, cy1 = 420 * K, 740 * K
lo, hi = 0.98, 1.0
def y(v): return cy1 - (v - lo) / (hi - lo) * (cy1 - cy0)
for v, lab in [(1.0, "100%"), (0.99, "99%"), (0.98, "98%")]:
    dr.line([cx0, y(v), cx1, y(v)], fill=LINE, width=K)
    dr.text((X0, y(v) - 13 * K), lab, font=f("Regular", 20), fill=MUTED)
n = 30; slot = (cx1 - cx0) / n; bw = slot * 0.68
patches = {datetime.date(2026, 11, 4): "patch 1", datetime.date(2026, 11, 14): "patch 2", datetime.date(2026, 11, 19): "patch 3", datetime.date(2026, 11, 22): "patch 4"}
for i, (d, s, l, sh) in enumerate(rows):
    xc = cx0 + slot * (i + 0.5)
    col = GREEN if s == l else GREEN2
    dr.rounded_rectangle([xc - bw / 2, y(sh), xc + bw / 2, cy1], radius=4 * K, fill=col)
    if i % 3 == 0 or i == 29:
        lab = d.strftime("%-d %b"); w = dr.textlength(lab, font=f("Regular", 18))
        dr.text((xc - w / 2, cy1 + 12 * K), lab, font=f("Regular", 18), fill=MUTED)
    if d in patches:
        dr.polygon([(xc - 9 * K, cy0 - 34 * K), (xc + 9 * K, cy0 - 34 * K), (xc, cy0 - 20 * K)], fill=ACC)
        lab = patches[d]; w = dr.textlength(lab, font=f("Bold", 17))
        dr.text((xc - w / 2, cy0 - 60 * K), lab, font=f("Bold", 17), fill=ACC)
# legend
ly = 800 * K
dr.rounded_rectangle([X0, ly, X0 + 22 * K, ly + 22 * K], radius=4 * K, fill=GREEN)
dr.text((X0 + 32 * K, ly - 1 * K), "every ledger signed (16 days)", font=f("Regular", 20), fill=MUTED)
lx = X0 + 380 * K
dr.rounded_rectangle([lx, ly, lx + 22 * K, ly + 22 * K], radius=4 * K, fill=GREEN2)
dr.text((lx + 32 * K, ly - 1 * K), "some ledgers unsigned (lowest 98.94%)", font=f("Regular", 20), fill=MUTED)
foot = "nHUZefPL…uYh5Sf  ·  halcyon-names.io  ·  github.com/ilubxrp589/xrpl-validator"
dr.line([X0, 845 * K, W - X0, 845 * K], fill=LINE, width=K)
dr.text((X0, 857 * K), foot, font=f("Regular", 20), fill=MUTED)
im.resize((1600, 900), Image.LANCZOS).save(sys.argv[2], optimize=True)
print("ok", tot_s, tot_l, sum(1 for r in rows if r[1] == r[2]), min(r[3] for r in rows))
