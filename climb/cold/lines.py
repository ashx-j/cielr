"""lines.py <debug.sym> <blocks.json> <play> <out.json>: the inlined source functions of each piece of the code that does not run, in functions that do."""
import json, re, subprocess, sys
from bisect import bisect_right
sys.path.insert(0, __file__.rsplit("/", 1)[0]); from cov import *
b, bj, play, out = sys.argv[1:]
d, fs, cover = load(bj); c = cover(play); ran = set(d["ran"][play]); st = d["starts"]; fa = [f[0] for f in fs]
# Each block of the functions that ran, cut into pieces of at most 16 bytes, since a block can hold several inlined functions.
want = []
for i in c:
    a, n, _ = fs[i]; k = bisect_right(st, a) - 1
    while k < len(st) and st[k] < a + n:
        e = min(st[k + 1] if k + 1 < len(st) else a + n, a + n)
        for x in range(st[k], e, 16): want.append((x, min(16, e - x), st[k] in ran, i))
        k += 1
p = subprocess.run(["addr2line", "-e", b, "-f", "-i", "-a"], input="\n".join(f"{x:x}" for x, _, _, _ in want), capture_output=True, text=True).stdout.splitlines()
res = []; it = iter(p); cur = None
for l in p:
    if l.startswith("0x") and " " not in l: cur = []; res.append(cur)
    else: cur.append(l)
rows = [(x, n, r, i, [(q[j], q[j + 1]) for j in range(0, len(q) - 1, 2)]) for (x, n, r, i), q in zip(want, res)]
json.dump({"funcs": [f[2] for f in fs], "rows": rows}, open(out, "w")); print(len(rows), "pieces")
