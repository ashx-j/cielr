"""count.py <rounds> "<scenario>[+option] ..." <label>=<binary>...: hardware counters of lab.py's scenarios, in turns, on a Boat sandbox.

Counts cielR with its commands, user and kernel apart. The change is against the first binary, with a 90% bootstrap range.
Cycles say what the instructions cost. Runs lab.py from the same checkout.
"""
import collections, math, os, random, shutil, statistics as st, subprocess, sys, tempfile
from pathlib import Path

LAB = Path(__file__).resolve().parent.parent / "lab.py"
# Each set gets a play of its own, because the processor counts only a few events at once and perf estimates the rest.
SETS = [["instructions:u", "instructions:k", "cycles:u", "cycles:k", "page-faults", "context-switches"],
        ["iTLB-load-misses:u", "iTLB-load-misses:k", "L1-icache-load-misses:u", "L1-icache-load-misses:k"]]
EVENTS = sum(SETS, [])
PERF = shutil.which("perf")  # lab.py gives cielR a PATH that leads to Ubuntu's wrapper instead.

def play(binary, scenario, options, events):
    with tempfile.TemporaryDirectory() as d:
        wrapper, out = Path(d, "cielr"), Path(d, "count")
        wrapper.write_text(f"#!/bin/sh\nexec {PERF} stat -x, --append -o {out} -e {','.join(events)} -- {binary} \"$@\"\n")
        wrapper.chmod(0o755)
        p = subprocess.run([sys.executable, LAB, wrapper, scenario, *(f"--{o}" for o in options)], capture_output=True, text=True)
        if p.returncode: sys.exit(p.stderr[-1500:])
        counts = collections.Counter()
        for line in out.read_text().splitlines():
            value, _, event, _, share, *_ = line.split(",") + [""] * 5
            if event not in events: continue
            if float(share or 100) < 99: sys.exit(f"{event} was counted {share}% of the time only")
            counts[event] += float(value)
        return counts

rounds, scenarios, *binaries = sys.argv[1:]
names = [b.split("=", 1) for b in binaries]
for s in scenarios.split():
    scenario, *options = s.split("+")
    runs = collections.defaultdict(list)
    for r in range(int(rounds)):
        for name, binary in names if r % 2 == 0 else names[::-1]:
            runs[name].append(sum((play(os.path.abspath(binary), scenario, options, s) for s in SETS), collections.Counter()))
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
