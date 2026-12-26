"""plays.py <rounds> "<scenario>[+real] ..." label=binary ...: lab.py's numbers, binaries in turns, medians."""
import json, os, statistics as st, subprocess, sys, collections
rounds, scenarios, *bins = sys.argv[1:]; bins = [b.split("=", 1) for b in bins]
lab = os.path.join(os.path.dirname(os.path.abspath(__file__)), "lab.py")
def flat(d, at=""):
    for k, v in d.items():
        if isinstance(v, dict): yield from flat(v, at + k + ".")
        elif isinstance(v, (int, float)): yield at + k, v
for s in scenarios.split():
    name, *opts = s.split("+"); got = collections.defaultdict(lambda: collections.defaultdict(list))
    for r in range(int(rounds)):
        for label, b in bins if r % 2 == 0 else bins[::-1]:
            p = subprocess.run([sys.executable, lab, os.path.abspath(b), name, *(f"--{o}" for o in opts), "--seed", str(r + 1)], capture_output=True, text=True)
            if p.returncode: print(label, r, p.stderr[-400:], flush=True); continue
            for k, v in flat(json.loads(p.stdout.splitlines()[-1])): got[label][k].append(v)
    print(f"\n{s:22}" + "".join(f"{l:>24}" for l, _ in bins), flush=True)
    bins_ = bins; bins = [b for b in bins if got[b[0]]]; keys = list(got[bins[0][0]])
    for k in keys: print(f"{k:22}" + "".join(f"{st.median(got[l][k]):10.3f} ({min(got[l][k]):.2f}-{max(got[l][k]):.2f})".rjust(24) for l, _ in bins), flush=True)
    bins = bins_
