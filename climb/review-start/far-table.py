"""The medians of far.py's files, and what the 2nd binary changes against the 1st, with a 95% range from 2,000 draws."""
import json, random, statistics as st, sys
rows = {}
for f in sys.argv[1:]:
    for l in open(f): q = json.loads(l); rows.setdefault((q["rtt"], str(q["mcp"]), q["row"]), {}).setdefault(q["bin"], []).append(q)
rng = random.Random(1); O = ["first", "second, kept", "2 minutes later, closed", "resume", "resume, long", "second, kept, long"]
def gain(a, b): d = sorted(st.median(rng.choices(b, k=len(b))) - st.median(rng.choices(a, k=len(a))) for _ in range(2000)); return f"{st.median(b) - st.median(a):+7.2f} [{d[50]:+.2f} {d[1949]:+.2f}]"
for k in sorted(rows, key=lambda k: (k[0], k[1] == "None" and -1 or float(k[1]), O.index(k[2]))):
    r = rows[k]; v = lambda b, w: [q[w] for q in r[b]]
    print(f"{k[0]:.0f} mcp {k[1]:5} {k[2]:24}", *(f"{w} {st.median(v('release', w)):7.2f} l3 {st.median(v('l3', w)):7.2f} {gain(v('release', w), v('l3', w))} nowait {gain(v('release', w), v('nowait', w)) if 'nowait' in r else ''} |" for w in (("request", "text", "all") if r["release"][0]["all"] else ("request", "text"))), {b: (len(x), round(st.median(q["bytes"] for q in x)), {q["opened"] for q in x}) for b, x in r.items()})
