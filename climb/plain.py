"""plain.py [rounds]: turns without tools on an open connection, with every binary in bin/ in turns: ms from the prompt to its request.
Then 1 play under strace that names the looks at files between a prompt and its request, with the time of each."""
import collections, re, statistics as st, subprocess, sys, time
from pathlib import Path
from types import SimpleNamespace
sys.path.insert(0, str(Path(__file__).parent)); import lab
def play(name, strace=None, turns=15):
    a = SimpleNamespace(**{**vars(ARGS), "binary": f"bin/{name}", "strace": strace}); l = lab.Lab(a); rs = []
    try:
        x = l.start(); x.new(); x.turn([[{"text": "warm"}]])
        for _ in range(turns):
            time.sleep(.02); c = x.cpu(); s, r, e = x.turn([[{"text": l.text(600)}]], text=l.text(250)); rs.append(((r - s) * 1e3, x.cpu() - c))
        x.end()
    finally: lab.shutil.rmtree(l.dir, ignore_errors=True)
    return rs
real = lab.argparse.ArgumentParser.parse_args; kept = {}
def grab(self, *_): kept["a"] = real(self, ["bin/x", "start"]); raise SystemExit
lab.argparse.ArgumentParser.parse_args = grab
try: lab.main()
except SystemExit: pass
ARGS = kept["a"]; lab.argparse.ArgumentParser.parse_args = real; sys.setswitchinterval(0.0002)
names = sorted((p.name for p in Path("bin").iterdir()), key=lambda n: (n != "main", n)); got = collections.defaultdict(list)
for r in range(int(sys.argv[1]) if len(sys.argv) > 1 else 10):
    for n in names if r % 2 == 0 else names[::-1]: rs = play(n); got[n].append((st.median(x[0] for x in rs), st.median(x[1] for x in rs)))
print("| | to request ms | cpu ms |\n| --- | --- | --- |")
for n in names: print(f"| {n} |", " | ".join("%.3f (%.3f to %.3f)" % (st.median(v), min(v), max(v)) for v in zip(*got[n])), "|")
for n in names:
    play(n, str(Path(f"{n}.trace").resolve()), 6); by = collections.defaultdict(list)
    for line in Path(f"{n}.trace").read_text(errors="replace").splitlines():
        if m := re.search(r"(statx|newfstatat|fstat|stat)\(.*<([\d.]+)>$", line):
            at = re.search(r'"([^"]*)"', line); by[m[1], Path(at[1]).name if at else "open file"].append(float(m[2]) * 1e6)
    print(n, "under strace, 7 turns:", "; ".join(f"{k[0]} {k[1]} {len(v)}x {st.median(v):.0f} us" for k, v in sorted(by.items(), key=lambda kv: -len(kv[1])) if len(v) >= 5))
