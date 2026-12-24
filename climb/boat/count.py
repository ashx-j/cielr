"""count.py <rounds> "<scenario>[+option] ..." <label>=<binary>...: hardware counters of lab.py's scenarios, in turns, on a Boat sandbox.

Counts cielR with its commands, user and kernel apart. The change is against the first binary, with a 90% bootstrap range.
Instructions hardly vary, so 5 rounds show 0.5%. Cycles say what they cost. Runs lab.py from the same checkout.
"""
import collections, math, os, random, statistics as st, subprocess, sys, tempfile
from pathlib import Path

LAB = Path(__file__).resolve().parent.parent / "lab.py"
EVENTS = [f"{e}:{m}" for e in ("instructions", "cycles", "iTLB-load-misses", "L1-icache-load-misses") for m in "uk"] + ["page-faults", "context-switches"]

def play(binary, scenario, options):
    with tempfile.TemporaryDirectory() as d:
        wrapper, out = Path(d, "cielr"), Path(d, "count")
        wrapper.write_text(f"#!/bin/sh\nexec perf stat -x, --append -o {out} -e {','.join(EVENTS)} -- {binary} \"$@\"\n")
        wrapper.chmod(0o755)
        p = subprocess.run([sys.executable, LAB, wrapper, scenario, *(f"--{o}" for o in options)], capture_output=True, text=True)
        if p.returncode: sys.exit(p.stderr[-1500:])
        counts = collections.Counter()
        for line in out.read_text().splitlines():
            value, _, event, *_ = line.split(",") + ["", "", ""]
            if event in EVENTS: counts[event] += float(value)
        return counts

rounds, scenarios, *binaries = sys.argv[1:]
names = [b.split("=", 1) for b in binaries]
for s in scenarios.split():
    scenario, *options = s.split("+")
    runs = collections.defaultdict(list)
    for r in range(int(rounds)):
        for name, binary in names if r % 2 == 0 else names[::-1]:
            runs[name].append(play(os.path.abspath(binary), scenario, options))
    print(f"\n{s:26}" + "".join(f"{n:>14}" for n, _ in names) + "".join(f"{n + ' change':>28}" for n, _ in names[1:]))
    for e in EVENTS:
        values = {n: [c[e] for c in runs[n]] for n, _ in names}
        row = f"{e:26}" + "".join(f"{st.median(values[n]):14,.0f}" for n, _ in names)
        for n, _ in names[1:]:
            d = [math.log((a + 1) / (b + 1)) for a, b in zip(values[n], values[names[0][0]])]
            b = sorted(st.median(random.choices(d, k=len(d))) for _ in range(1000))
            pct = lambda x: f"{100 * (math.exp(x) - 1):+.1f}"
            row += f"{pct(st.median(d))}% ({pct(b[50])} to {pct(b[950])})".rjust(28)
        print(row)
