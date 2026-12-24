"""check.py <binary>: cancel in a stream, SIGTERM in a stream, a command and file jobs while a stream never pauses, and no thread or child left over."""
import os, signal, sys, tempfile, threading, time
from pathlib import Path
sys.argv, args = [sys.argv[0], "x"], sys.argv[1:]
exec((Path(__file__).parent / "bench.py").read_text().rstrip()[:-7], globals())
def lines_until(x, want):
    n = 0
    while want:
        l = x.line().decode(); assert l and not l.startswith("error"), l
        for w in [w for w in want if l.startswith(w)]: want.remove(w); print("  ", w, "after", n, "updates")
        n += 1
with tempfile.TemporaryDirectory(dir="/dev/shm") as t:
    m = Model(100_000, .002); x = App(args[0], m, t); x.p.stdin.write(b"turn\n"); x.p.stdin.flush(); [x.line() for _ in range(50)]
    x.p.stdin.write(b"cancel\n"); x.p.stdin.flush(); lines_until(x, ["cancelled"])
    m.events = 200_000; m.gap = 0; x.p.stdin.write(b"turn\ntool\njobs 400\n"); x.p.stdin.flush(); lines_until(x, ["tool 0 6", "jobs", "turn 1200000"])
    [x.ask("tool", "tool 0 6") for _ in range(20)]
    kids = [p for p in os.listdir("/proc") if p.isdigit() and Path(f"/proc/{p}/stat").exists() and Path(f"/proc/{p}/stat").read_text().rpartition(")")[2].split()[1] == str(x.pid)]
    print("   children left", len(kids), "| descriptors", len(os.listdir(f"/proc/{x.pid}/fd")))
    m.events, m.gap = 100_000, .002; x.p.stdin.write(b"turn\n"); x.p.stdin.flush(); [x.line() for _ in range(50)]; os.kill(x.pid, signal.SIGTERM); lines_until(x, ["stopped"]); print("   exit code", x.p.wait(5))
