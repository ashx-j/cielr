"""diff.py <jsonl> <base>: change against the base, paired by round: median and middle half"""
import json, sys
from collections import defaultdict
from statistics import median, quantiles
d = defaultdict(dict)
for l in open(sys.argv[1]):
    r = json.loads(l); d[r["scenario"], r["round"]][r["binary"]] = r
base = sys.argv[2]
bs = sorted({b for v in d.values() for b in v} - {base})
for s in dict.fromkeys(k[0] for k in d):
    for m in "cpu_ms initialize_ms first_request_ms resume_ms idle_Pss_Anon idle_Pss peak_anon peak_rss".split():
        out = []
        for b in bs:
            x = [(v[b][m] - v[base][m], v[base][m]) for k, v in d.items() if k[0] == s and b in v and base in v and m in v[b]]
            if len(x) > 2:
                q = quantiles([a for a, _ in x]); out.append(f"{b}: {q[1]:+.2f} [{q[0]:+.2f} {q[2]:+.2f}] = {100 * q[1] / median(c for _, c in x):+.1f}%")
        if out: print(f"{s:6} {m:17}", " | ".join(out))
