"""lines_report.py <lines.json> <order.txt or ->: what the code that does not run is, by inlined function, by crate of the innermost one, and by line of the largest functions."""
import json, re, subprocess, sys
from collections import defaultdict
d = json.load(open(sys.argv[1])); fn, rows = d["funcs"], d["rows"]
names = sorted({f for *_, q in rows for f, _ in q} | set(fn))
dem = dict(zip(names, subprocess.run(["c++filt"], input="\n".join(names), capture_output=True, text=True).stdout.splitlines()))
clean = lambda s: re.sub(r"\[[0-9a-f]{8,}\]", "", dem.get(s, s)).replace("cielr::auth::route::RouteCredentials", "RC").replace("cielr::acp::session::TurnSink", "TS")
def bare(s):
    s = clean(s); k = 0; out = []
    s = re.sub(r"^<(.*) as (.*?)>::", lambda m: f"<_ as {m[2]}>::", s)
    for ch in s:
        if ch == "<": k += 1
        if not k: out.append(ch)
        if ch == ">" : k = max(0, k - 1)
    m = re.match(r"<(_ as [^<>]*|[^<>]*)", s)
    return ((m[1] if s.startswith("<") and m else "") + "".join(out))[:120]
inc, first, run = defaultdict(int), defaultdict(int), defaultdict(int); per = defaultdict(lambda: defaultdict(int)); size = defaultdict(int)
for x, n, r, i, q in rows:
    if r: run[i] += n
    else:
        size[i] += n
        for f in {bare(f) for f, _ in q}: inc[f] += n
        if q: first[bare(q[0][0])] += n; per[i][q[-1][1].split("/src/")[-1].split(" (")[0]] += n
print("not run", sum(size.values()) // 1024, "KiB; run", sum(run.values()) // 1024)
print("== inlined functions, with all they hold"); [print(f"{v:8} {k}") for k, v in sorted(inc.items(), key=lambda x: -x[1])[:130]]
print("== innermost functions"); [print(f"{v:8} {k}") for k, v in sorted(first.items(), key=lambda x: -x[1])[:80]]
print("== lines of the largest functions")
for i in sorted(size, key=lambda i: -size[i])[:60]:
    print(f"{size[i]:7} not run, {run[i]:6} run  {clean(fn[i])[:200]}")
    print("       " + "  ".join(f"{l}={v}" for l, v in sorted(per[i].items(), key=lambda x: -x[1])[:16]))
