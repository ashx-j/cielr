"""prog.py <sym binary> <out> <state> [touched out] [runs.json]: program pages in memory by section, and how much of them is used."""
import json, re, subprocess, sys
from collections import defaultdict
from pathlib import Path
b, out, st, *r = sys.argv[1:]
secs = []
for l in subprocess.run(["readelf", "-SW", b], capture_output=True, text=True).stdout.splitlines():
    m = re.match(r"\s*\[\s*\d+\]\s+(\S+)\s+\S+\s+(\w+)\s+(\w+)\s+(\w+)\s+\w+\s+(\S*A\S*)", l)
    if m and m[1] != ".tbss": secs.append((int(m[2], 16), int(m[4], 16), m[1]))
def pages(o, s): return {int(k) for k, v in json.loads(Path(f"{o}/{s}/pages.json").read_text()).items() if v == "file" and int(k) < 1 << 40}
def split(ps):
    c = defaultdict(float)
    for p in ps:
        for a, n, name in secs:
            ov = min(p + 4096, a + n) - max(p, a)
            if ov > 0: c[name] += ov / 1024
    return c
res = pages(out, st); A = split(res); T = split(pages(r[0], st)) if r and r[0] != "-" else {}
F = defaultdict(float)
if len(r) > 1:
    for a, n in json.load(open(r[1])).get(st, {}).items():
        a = int(a); F[next(nm for s, z, nm in secs if s <= a < s + z)] += n / 1024
print(f"== {st}: {len(res)*4} KiB of the file in memory in {len({p>>16 for p in res})} groups of 64 KiB" + (f", {sum(1 for _ in pages(r[0], st))*4 if T else '?'} KiB used"))
for a, n, nm in secs:
    if A.get(nm) or T.get(nm): print(f"  {nm:18} size {n/1024:7.0f}  in memory {A.get(nm,0):7.0f}  used pages {T.get(nm,0):7.0f}  functions that ran {F.get(nm,0):7.0f}")
