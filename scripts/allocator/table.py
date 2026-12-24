import json, sys
from collections import defaultdict
from statistics import median
d = defaultdict(lambda: defaultdict(list)); bs = []
for line in open(sys.argv[1]):
    r = json.loads(line); b, s = r.pop("binary"), r.pop("scenario"); r.pop("round"); r.pop("anon_series", 0)
    if b not in bs: bs.append(b)
    for k, v in r.items(): d[s, k][b].append(v)
for (s, k), v in d.items():
    print(f"{s:6} {k:20}", *(f"{b}: {median(v[b]):8.2f} [{min(v[b]):.2f}-{max(v[b]):.2f}] n={len(v[b])}" for b in bs if v[b]), sep="  ")
