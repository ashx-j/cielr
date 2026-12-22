import json, sys
sys.path.insert(0, sys.argv[2]); import judge
a, b = json.load(open(sys.argv[1]))
print("failed:", a["failed"], b["failed"])
for r in (a, b): r["hold"] = [r["hold"]] if r["hold"] else []
ref = judge.read_reference() if False else json.loads(judge.REFERENCE.read_text())
A, B = judge.medians(a), judge.medians(b)
for n in ref["allowed"]:
    if n not in A or n.endswith(("_bytes", "_tokens", "switches")): continue
    g = judge.growth(n, a, b); print(f"{n:28} {A[n]:9.3f} -> {B[n]:9.3f}  {g:+7.2f}  allowed {ref['allowed'][n]:+7.2f}  noise {ref['noise'][n]:6.2f} {'OVER' if g > ref['allowed'][n] else ''}")
