"""What threads of 1 process do to each other: beside.py <rounds> <label=binary>... [--real]
open: ms from opening the second to fifth thread to its first request, with the servers 20 ms away. In 1 process it has no start.
turn: ms of a small turn in a thread while the other one is idle, and while it greps 8 times through 400 MB. Nothing is pinned."""
import argparse, json, os, shutil, statistics, subprocess, sys, time
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from lab import Lab
def lab(binary, real, far, nopin): return Lab(argparse.Namespace(binary=binary, pace=None, prof=None, strace=None, smaps=None, keep=False, disk=False, socket=real, far=far, real=real, nopin=nopin, seed="1"))
def opened(binary, shared, real):
    l = lab(binary, real, 20, False); took = []
    try:
        xs = []
        for i in range(5):
            at = time.monotonic()
            if not i or not shared: xs.append(l.start())
            x = xs[-1]; x.new(); _, first, _ = x.turn([[{"text": "ok"}]]); took.append((first - at) * 1e3)
        [x.end() for x in xs]; return {"open": statistics.median(took[1:])}
    finally: shutil.rmtree(l.dir, ignore_errors=True)
def beside(binary, shared, real):
    l = lab(binary, False, 0, True); out = {}
    try:
        big = l.dir / "work/data"; big.mkdir(); part = (l.code(1 << 20) * 10)
        for i in range(40): (big / f"{i}.txt").write_text(part)
        a = l.start(); a.new(); sa = a.sid; b = a if shared else l.start(); b.new(); sb = b.sid
        def small(): b.sid = sb; s, _, e = b.turn([[l.read()], [{"text": "ok"}]]); return (e - s) * 1e3
        small(); out["idle"] = statistics.median(small() for _ in range(5))
        hog = [{"call": "grep", "args": {"pattern": f"nothing_{i} +[a-z]+[0-9]+x", "path": "data"}} for i in range(8)]
        a.sid = sa; l.model.script = [hog]; first = len(l.model.reqs); a.send("session/prompt", {"sessionId": sa, "prompt": [{"type": "text", "text": "go"}]}); of_a = a.id
        while len(l.model.reqs) == first: time.sleep(.001)
        time.sleep(.05); s = time.monotonic(); l.model.script += [[l.read()], [{"text": "ok"}], [{"text": "ok"}]]
        b.send("session/prompt", {"sessionId": sb, "prompt": [{"type": "text", "text": "go"}]}); of_b = b.id; ends = {}
        def until(x, want):
            while want - set(ends):
                j = json.loads(x.p.stdout.readline())
                if "method" not in j and j.get("id") in want: ends[j["id"]] = time.monotonic()
        if shared: until(a, {of_a, of_b}); done_b, done_a = ends[of_b], ends[of_a]
        else: until(b, {of_b}); done_b = ends[of_b]; ends.clear(); until(a, {of_a}); done_a = ends[of_a]
        out["beside greps"] = (done_b - s) * 1e3; out["greps"] = (done_a - s) * 1e3
        [x.end() for x in {a, b}]; return out
    finally: shutil.rmtree(l.dir, ignore_errors=True)
if sys.argv[1] == "one": what, b, shared, real = sys.argv[2:]; print(json.dumps({"open": opened, "turn": beside}[what](b, shared == "1", real == "1"))); raise SystemExit
real = "--real" in sys.argv; rounds, *bins = [v for v in sys.argv[1:] if v != "--real"]; seen = {}
for r in range(int(rounds)):
    for what in ("open", "turn"):
        for shared in "10":
            for b in bins:
                label, path = b.split("=", 1); g = subprocess.run([sys.executable, __file__, "one", what, path, shared, str(int(real))], capture_output=True, text=True)
                if g.returncode: print("failed", label, what, shared, g.stderr[-500:], flush=True); continue
                for k, v in json.loads(g.stdout.splitlines()[-1]).items(): seen.setdefault((k, label, shared), []).append(v)
for (k, label, shared), v in sorted(seen.items()): print(f"{k:14}{label:8}{'1 process' if shared == '1' else 'its own':11}{statistics.median(v):10.1f} ms  ({min(v):.1f} to {max(v):.1f}, {len(v)})")
