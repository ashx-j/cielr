"""const.py <sym> <data.json> <play>: the constants a session reads: bytes, 4 KiB pages and 64 KiB groups by section, and the largest."""
import json, re, subprocess, sys
from bisect import bisect_right
from collections import defaultdict
b, dj, play = sys.argv[1:4]; secs = []
for l in subprocess.run(["readelf", "-SW", b], capture_output=True, text=True).stdout.splitlines():
    m = re.match(r"\s*\[\s*\d+\]\s+(\S+)\s+\S+\s+(\w+)\s+(\w+)\s+(\w+)\s+\w+\s+(\S*A\S*)", l)
    if m and m[1] != ".tbss": secs.append((int(m[2], 16), int(m[4], 16), m[1]))
sy = sorted({(int(f[1], 16), int(f[2], 0), f[7]) for f in (l.split(None, 7) for l in subprocess.run(["readelf", "-sWC", b], capture_output=True, text=True).stdout.splitlines()) if len(f) > 7 and f[3] in ("OBJECT", "NOTYPE") and f[6].isdigit() and f[2] != "0"})
st = [s[0] for s in sy]; by = defaultdict(set); who = defaultdict(lambda: defaultdict(set))
for k, a, n in json.load(open(dj))[play]:
    s = next((nm for x, z, nm in secs if x <= a < x + z), None)
    if not s: continue
    for q in range(a, a + n): by[s].add(q)
    i = bisect_right(st, a) - 1; who[s][re.sub(r"\[[0-9a-f]{8,}\]", "", sy[i][2])[:110] + f"  ({sy[i][1]})" if i >= 0 and a < sy[i][0] + sy[i][1] else "no name"].update(range(a, a + n))
for x, z, nm in secs:
    v = by.get(nm)
    if v: print(f"{nm:18} size {z/1024:6.0f} KiB  read {len(v)/1024:6.1f} KiB in {len({q>>12 for q in v}):4} pages, {len({q>>16 for q in v}):3} groups of 64 KiB")
for s in (".rodata", ".rodata.cold", ".data.rel.ro"):
    print("--", s)
    for k, v in sorted(who[s].items(), key=lambda x: -len(x[1]))[:14]: print(f"   {len(v):6} bytes in {len({q>>12 for q in v}):3} pages  {k}")
