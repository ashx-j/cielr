"""dup.py <blocks.json> <play> [n]: generic functions that exist several times among those that run, their types left out."""
import sys, re
from collections import defaultdict
sys.path.insert(0, __file__.rsplit("/",1)[0]); from cov import *
d, fs, cover = load(sys.argv[1]); c = cover(sys.argv[2]); n = int(sys.argv[3]) if len(sys.argv)>3 else 40
idx = list(c); names = demangle([fs[i][2] for i in idx]); G = defaultdict(list)
def strip(s):
    s = re.sub(r"\[[0-9a-f]{6,}\]", "", s)
    s = re.sub(r"::<.*?$", "", s) if "::<" in s else s
    out = ""; depth = 0; k = 0
    # Keep the head of <T as Trait>, drop generic arguments.
    m = re.match(r"<(.*) as ([^<>]*?(?:<.*>)?)>::(\w+)", s)
    if m: return "<_ as " + re.sub(r"<.*>", "", m[2]) + ">::" + m[3]
    m = re.match(r"<([\w:]+)<.*>>::(.*)", s)
    return f"<{m[1]}>::{m[2]}" if m else s
for i, nm in zip(idx, names): G[strip(nm)].append((fs[i][1], c[i], nm))
def show(items):
    for k, v in items: print(f"{len(v):4} x {sum(x[0] for x in v):7} bytes, run {sum(x[1] for x in v):6}  {k[:130]}")
many = {k: v for k, v in G.items() if len(v) > 1}
print("functions that exist more than once:", sum(len(v) for v in many.values()), "KiB", sum(x[0] for v in many.values() for x in v)//1024)
show(sorted(many.items(), key=lambda kv: -sum(x[0] for x in kv[1]))[:n])
