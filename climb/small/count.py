"""count.py <folder of binaries> <seeds> <scenario>[+option]...: user instructions of lab.py's plays under callgrind, and of the functions named below."""
import json, os, re, statistics as st, subprocess, sys, tempfile
from pathlib import Path
from concurrent.futures import ThreadPoolExecutor
bins, seeds, *scenarios = sys.argv[1:]
names = ["base", "rust", "heap", "place", "utf8", "url", "event", "box"]
names = [n for n in names if Path(bins, n).exists()]
FUNCTIONS = {}
def play(name, scenario, seed):
    what, *options = scenario.split("+")
    with tempfile.TemporaryDirectory() as d:
        w = Path(d, "cielr")
        w.write_text(f'#!/bin/sh\n[ "$1" = --version ] && exec {os.path.abspath(bins)}/{name} "$@"\nexec valgrind -q --tool=callgrind --callgrind-out-file={d}/out.%p {os.path.abspath(bins)}/{name} "$@"\n'); w.chmod(0o755)
        p = subprocess.run([sys.executable, Path(__file__).parent / "../lab.py", w, what, "--nopin", "--seed", str(seed), *(f"--{o}" for o in options)], capture_output=True, text=True)
        if p.returncode: print("FAILED", name, scenario, seed, p.stderr[-600:]); return None
        out = max(Path(d).glob("out.*"), key=lambda f: f.stat().st_size)
        said = subprocess.run(["callgrind_annotate", "--threshold=100", out], capture_output=True, text=True).stdout
        total, parts = 0, dict.fromkeys(FUNCTIONS, 0)
        for line in said.splitlines():
            if m := re.match(r"\s*([\d,]+) .*PROGRAM TOTALS", line): total = int(m[1].replace(",", ""))
            elif m := re.match(r"\s*([\d,]+) \([^)]*\)\s+\S*?:(.*?)( \[.*)?$", line):
                for part, pattern in FUNCTIONS.items():
                    if re.search(pattern, m[2]): parts[part] += int(m[1].replace(",", ""))
        if name in ("base", names[-1]) and seed == 1: Path(f"top-{name}-{scenario}.txt").write_text("\n".join(said.splitlines()[:90]))
        return {"total": total, **parts}
subprocess.run([sys.executable, "-c", f"import sys; sys.path.insert(0, {str(Path(__file__).parent.parent)!r}); import lab; lab.certs()"], check=True)
jobs = [(n, s, seed) for s in scenarios for seed in range(1, int(seeds) + 1) for n in names]
with ThreadPoolExecutor(os.cpu_count()) as pool: done = dict(zip(jobs, pool.map(lambda j: play(*j), jobs)))
for s in scenarios:
    print(f"\n{s}, thousands of instructions, medians of {seeds} seeds, and the median change of a seed against the binary before\n{'':8}" + "".join(f"{k:>12}" for k in ["total", *FUNCTIONS]) + "      change")
    for i, n in enumerate(names):
        rows = [done[n, s, k] for k in range(1, int(seeds) + 1) if done[n, s, k]]
        changes = [100 * (done[n, s, k]["total"] / done[names[i - 1], s, k]["total"] - 1) for k in range(1, int(seeds) + 1) if i and done[n, s, k] and done[names[i - 1], s, k]]
        if rows: print(f"{n:8}" + "".join(f"{st.median(r[k] for r in rows) / 1e3:12,.0f}" for k in rows[0]) + (f"   {st.median(changes):+.2f}% ({min(changes):+.2f} to {max(changes):+.2f})" if changes else ""))
