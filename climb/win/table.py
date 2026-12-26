"""table.py [--all] results.jsonl...: each binary against main, with main's own noise.

A number counts as worse or better when at least 3 things hold: a sign test over the pairs of 1 round gives less than 1 in 1000, the
median change is beyond twice the largest median change of a control (main2, the same file, and code-layout, the same code in
another order), and it is beyond the number's own step."""
import collections, json, math, statistics as st, sys
from fnmatch import fnmatchcase
STEP = {"*MiB": (0.05, 0.01), "*switches/piece": (0.1, 0.02), "*switches": (2, 0.02), "* us*": (3, 0.03), "*user ms": (1e9, 0), "*kernel ms": (1e9, 0), "*handles": (0.5, 0), "*threads": (0.5, 0), "*processes": (0.5, 0), "*calls": (1, 0.01), "*faults": (20, 0.02), "*": (0.2, 0.02)}
CONTROLS = ("main2", "code-layout")
def chance(more, less):
    n = more + less; k = max(more, less); return min(1, 2 * sum(math.comb(n, i) for i in range(k, n + 1)) / 2**n) if n else 1
def main():
    every = "--all" in sys.argv; files = [a for a in sys.argv[1:] if not a.startswith("--")]
    v, names, keys = collections.defaultdict(dict), [], []
    for f in files:
        for line in open(f):
            x = json.loads(line); n = x["binary"]
            if n not in names: names.append(n)
            if isinstance(x["result"], str): print("FAILED", f, n, x["round"], x["part"], x["result"][:200]); continue
            for k, val in x["result"].items():
                if k not in keys: keys.append(k)
                v[k, n][f, x["round"]] = val
    def diffs(k, n): a, b = v[k, "main"], v[k, n]; return [b[p] - a[p] for p in a if p in b]
    names = [n for n in names if n != "main"]
    noise = {k: max([abs(st.median(d)) for c in CONTROLS if (d := diffs(k, c))] or [0]) for k in keys}
    for n in names:
        rows = []
        for k in keys:
            d = diffs(k, n)
            if not d: continue
            m = st.median(v[k, "main"].values()); c = st.median(d); s = sorted(d); q = len(s) // 10
            p = chance(sum(x > 0 for x in d), sum(x < 0 for x in d)); a, r = next(STEP[g] for g in STEP if fnmatchcase(k, g))
            real = p < 1e-3 and abs(c) > max(a, r * abs(m)) and abs(c) > 2 * (noise[k] if n not in CONTROLS else 0)
            says = ("WORSE" if c > 0 else "better") if real else ("open" if c > max(a, r * abs(m)) and p < 0.05 else "")
            rows.append((says, f"  {k:36}{m:12.3f}{m + c:12.3f}{c:+11.3f}{(f'{100 * c / m:+8.1f}%' if m else ''):>10}{f'{s[q]:+.2f} to {s[-1 - q]:+.2f}':>24}  noise {noise[k]:.3f}  {says}"))
        print(f"\n== {n}: {max(len(diffs(k, n)) for k in keys)} pairs, " + ", ".join(f"{sum(r[0] == t for r in rows)} {t}" for t in ("WORSE", "open", "better")))
        print(*[r for s, r in rows if every or s], sep="\n")
    print("\n== user and kernel time in ms, means over all rounds, as ticks of 15.6 ms")
    for k in [k for k in keys if k.endswith("user ms")]:
        mean = lambda k, n: st.mean(v[k, n].values()) if v[k, n] else float("nan"); kernel = k[:-7] + "kernel ms"
        print(f"  {k[:-8]:16}" + "".join(f"{n}: {mean(k, n):.1f} + {mean(kernel, n):.1f}    " for n in ["main", *names]))
main()
