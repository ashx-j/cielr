"""cov.py <blocks.json> <play> [n]: the functions a session runs, how many of their bytes run, and the sums."""
import json, re, subprocess, sys
from bisect import bisect_right
from collections import defaultdict
def load(path):
    d = json.load(open(path)); fs = [tuple(f) for f in d["funcs"]]; fa = [f[0] for f in fs]; st = d["starts"]
    def of(a):
        i = bisect_right(fa, a) - 1
        return i if i >= 0 and a < fs[i][0] + max(fs[i][1], 1) else None
    def cover(play):
        c = defaultdict(int)
        for a in d["ran"][play]:
            i = of(a)
            if i is None: continue
            j = bisect_right(st, a); end = min(st[j] if j < len(st) else a, fs[i][0] + fs[i][1]); c[i] += end - a
        return c
    return d, fs, cover
def demangle(names): return subprocess.run(["c++filt", "-s", "auto"] if False else ["c++filt"], input="\n".join(names), capture_output=True, text=True).stdout.splitlines()
if __name__ == "__main__":
    d, fs, cover = load(sys.argv[1]); n = int(sys.argv[3]) if len(sys.argv) > 3 else 40
    for play in d["ran"]:
        c = cover(play); print(f"{play:10} functions {len(c):5}  their bytes {sum(fs[i][1] for i in c)/1024:7.0f} KiB  run {sum(c.values())/1024:7.0f} KiB  pages of 4 KiB with run code {len({a>>12 for a in d['ran'][play]})}")
    c = cover(sys.argv[2]); top = sorted(c, key=lambda i: c[i] - fs[i][1])[:n]
    for i, nm in zip(top, demangle([fs[i][2] for i in top])): print(f"{fs[i][1]:7} {c[i]:7} {100*c[i]//fs[i][1]:3}% {nm[:170]}")
