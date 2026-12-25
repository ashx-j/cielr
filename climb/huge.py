"""Prints what soak.py huge measured, for each binary: huge.py <FILE>..."""
import collections, json, statistics as st, sys
rows = collections.defaultdict(list)
for f in sys.argv[1:]:
    for l in open(f): j = json.loads(l); rows[j["count"], j["at"], j["label"]].append(j)
print("memory of 1 process in MiB: mean / median / most, and how many have a huge page")
for (count, at, label), r in sorted(rows.items(), key=lambda k: (k[0][0], ["empty", "1 turn", "10 turns", "idle", "large turn", "idle again"].index(k[0][1]))):
    print(f"{count:2} at once, {at:10} {label:8}", *(f"{k} {st.mean(j[k] for j in r):6.2f} /{st.median(j[k] for j in r):6.2f} /{max(j[k] for j in r):6.2f}  " for k in ("anon", "pss")), f"{sum(j['huge'] > 0 for j in r)} of {len(r)}")
held = collections.Counter((label, at, h) for (_, at, label), r in rows.items() for j in r for h in j["held"])
for (label, at, h), n in sorted(held.items()): print(n, label, at, h)
