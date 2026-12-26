"""const2.py <map> <data.json> <play> [pages.json]: the constants by whose they are: size, what a session reads of them, and what is in memory."""
import json, re, sys
from bisect import bisect_right
from collections import defaultdict
found = re.findall(r"^ *([0-9a-f]+) +[0-9a-f]+ +([0-9a-f]+) +(\d+) .*?([^/\s]*):\((\.\S+)\)$", open(sys.argv[1]).read(), re.M)
items = sorted((int(a, 16), int(n, 16), o, s) for a, n, _, o, s in found if s.startswith((".rodata", ".data.rel.ro")) and int(n, 16))
st = [i[0] for i in items]; read = defaultdict(set)
for k, a, n in json.load(open(sys.argv[2]))[sys.argv[3]]:
    i = bisect_right(st, a) - 1
    if i >= 0 and a < items[i][0] + items[i][1]: read[i].update(range(a, a + n))
pages = {int(k) for k, v in json.load(open(sys.argv[4])).items() if v == "file"} if len(sys.argv) > 4 else set()
def kind(o, s):
    base = ".data.rel.ro" if s.startswith(".data") else ".rodata"
    if m := re.search(r"\.Lanon\.([0-9a-f]+)\.", s): return base, "unnamed " + m[1][:6]
    if "Lswitch" in s: return base, "jump tables"
    if "_R" in s: return base, "named, Rust"
    return base, "C, ring, " + ("strings" if ".str" in s else "rest")
G = defaultdict(lambda: [0, 0, 0, 0, 0, set(), 0])
for i, (a, n, o, s) in enumerate(items):
    g = G[kind(o, s)]; g[0] += 1; g[1] += n
    if i in read: g[2] += 1; g[3] += len(read[i]); g[4] += n; g[5] |= {(a + x) >> 16 for x in (0, n - 1)}
    g[6] += sum(max(0, min(p + 4096, a + n) - max(p, a)) for p in range(a & ~4095, a + n, 4096) if p in pages)
for k, g in sorted(G.items(), key=lambda x: -x[1][1])[:40]: print(f"{k[0]:13}{k[1]:22} {g[0]:6} of {g[1]/1024:7.1f} KiB, read {g[2]:5} of {g[4]/1024:6.1f} KiB ({g[3]/1024:5.1f}) in {len(g[5]):2} groups, in memory {g[6]/1024:6.1f} KiB")
