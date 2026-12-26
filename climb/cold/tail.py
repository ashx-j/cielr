"""tail.py <blocks.json> <play>: where the code that does not run lies: by the size of its function, by crate, and what the not-run blocks end in."""
import sys, re
from collections import defaultdict
sys.path.insert(0, __file__.rsplit("/",1)[0]); from cov import *
d, fs, cover = load(sys.argv[1]); c = cover(sys.argv[2]); G = defaultdict(lambda: [0,0,0])
def crate(n):
    x = re.findall(r"C[s][0-9A-Za-z]*_(\d+)([A-Za-z_0-9]+)", n); x = [b[:int(a)] for a, b in x]
    if not x: return "ring or C"
    if "cielr" in x: return "cielr"
    o = [y for y in x if y not in ("core", "alloc", "std")]; return o[0] if o else "std"
for i, r in c.items():
    for k in (("size", next(s for s in (256, 1024, 4096, 16384, 1<<30) if fs[i][1] <= s)), ("crate", crate(fs[i][2]))): g = G[k]; g[0] += 1; g[1] += fs[i][1]; g[2] += r
for k, g in sorted(G.items(), key=lambda x: (x[0][0], x[0][1] if x[0][0] == "size" else x[1][2] - x[1][1])):
    if g[1] > 8000: print(f"{k[0]:6}{str(k[1]):14} functions {g[0]:5}  KiB {g[1]/1024:6.0f}  run {g[2]/1024:6.0f}  not run {(g[1]-g[2])/1024:6.0f}")
