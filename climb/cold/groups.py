"""groups.py <sym> <blocks.json> <data.json> <play>: the 64 KiB pieces of the file that a session touches, those with the least use first."""
import json, re, subprocess, sys
from bisect import bisect_right
from collections import defaultdict
sys.path.insert(0, __file__.rsplit("/", 1)[0]); from cov import *
b, bj, dj, play = sys.argv[1:5]; secs, segs = [], []
for l in subprocess.run(["readelf", "-SW", b], capture_output=True, text=True).stdout.splitlines():
    m = re.match(r"\s*\[\s*\d+\]\s+(\S+)\s+\S+\s+(\w+)\s+(\w+)\s+(\w+)\s+\w+\s+(\S*A\S*)", l)
    if m and m[1] != ".tbss": secs.append((int(m[2], 16), int(m[4], 16), m[1]))
sec = lambda a: next((n for s, z, n in secs if s <= a < s + z), "?")
d, fs, cover = load(bj); G = defaultdict(lambda: [0, 0, defaultdict(int)]); st = d["starts"]; fa = [f[0] for f in fs]; ran = set(d["ran"][play])
for a in ran:
    i = bisect_right(fa, a) - 1; j = bisect_right(st, a); e = st[j] if j < len(st) else a + 1; g = G[(a >> 16, sec(a))]; g[0] += e - a
    if i >= 0 and a < fs[i][0] + max(1, fs[i][1]): g[2][fs[i][2]] += e - a
sy = sorted({(int(f[1], 16), int(f[2], 0), f[7]) for f in (l.split(None, 7) for l in subprocess.run(["readelf", "-sW", b], capture_output=True, text=True).stdout.splitlines()) if len(f) > 7 and f[3] == "OBJECT" and f[6].isdigit() and f[2] != "0"}); sa = [s[0] for s in sy]; seen = defaultdict(set)
for k, a, n in json.load(open(dj))[play]:
    i = bisect_right(sa, a) - 1; nm = sy[i][2] if i >= 0 and a < sy[i][0] + sy[i][1] else f"const {a & ~63:x}"
    seen[(a >> 16, sec(a))] |= set(range(a, a + n)); G[(a >> 16, sec(a))][2][nm] += n
for k, v in seen.items(): G[k][1] = len(v)
tot = defaultdict(lambda: [0, 0])
for (p, s), g in G.items(): tot[s][0] += 1; tot[s][1] += g[0] + g[1]
print(play, "pieces", len({p for p, _ in G}), {s: (v[0], f"{v[1]/1024:.0f} KiB") for s, v in tot.items()})
for (p, s), g in sorted(G.items(), key=lambda x: x[1][0] + x[1][1])[:45]:
    top = sorted(g[2].items(), key=lambda x: -x[1])[:5]; print(f"{p<<16:9x} {s:14} run {g[0]:6} read {g[1]:6} from {len(g[2]):4}: " + "; ".join(f"{re.sub(r'\[[0-9a-f]{8,}\]', '', n)[-70:]}={v}" for (_, v), n in zip(top, demangle([t[0] for t in top]))))
