"""N open threads in 1 process and in N processes: many.py <rounds> <counts> <label=binary>... [--real]
Each thread does the turns of the lab's fleet. All numbers are MiB of all processes together, but the CPU and the times in ms."""
import argparse, json, os, shutil, statistics, subprocess, sys, time
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from lab import Lab, small
def children(pid): return len(subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, text=True).stdout.split())
def add(ms): return {k: round(sum(m[k] for m in ms), 3) for k in ms[0]}
def together(l, xs, sids, shared):
    """Every thread streams an answer at a model's pace at the same time. Returns the CPU of a thread, and how long the slowest
    one took more than the pace alone."""
    n, m = len(sids), l.model; text = l.text(1200); m.piece = 0.004; m.script = [[{"text": text}] for _ in range(n)]
    c = sum(x.cpu() for x in xs); sent = {}; at = time.monotonic()
    for i, sid in enumerate(sids):
        x = xs[0 if shared else i]; x.sid = sid; x.send("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "go"}]}); sent.setdefault(x, set()).add(x.id)
    for x, ids in sent.items():
        while ids:
            j = json.loads(x.p.stdout.readline())
            if j.get("id") in ids and "method" not in j: assert "result" in j, j; ids.remove(j["id"])
    took = time.monotonic() - at; m.piece = 0
    return (sum(x.cpu() for x in xs) - c) / n, took * 1e3
def play(binary, n, shared, real):
    a = argparse.Namespace(binary=binary, pace=None, prof=None, strace=None, smaps=None, keep=False, disk=False, socket=real, far=0, real=real, nopin=False, seed="1")
    l = Lab(a)
    try:
        xs, sids = [], []
        for i in range(n):
            if not i or not shared: xs.append(l.start())
            x = xs[-1]; x.new(); sids.append(x.sid)
            x.turn([[l.read()], [l.bash()], *l.tools(), [{"text": l.text(300)}]]); x.turn(small(l))
        time.sleep(.5); out = add([x.mem() for x in xs]); out["children"] = sum(children(x.pid) for x in xs); out["cpu"] = sum(x.cpu() for x in xs); out["connections"] = l.model.opened
        # A turn in each thread again, in the order they opened.
        c = sum(x.cpu() for x in xs)
        for i, sid in enumerate(sids): x = xs[0 if shared else i]; x.sid = sid; x.turn(small(l))
        out["turn_cpu"] = (sum(x.cpu() for x in xs) - c) / n
        time.sleep(.5); m = add([x.mem() for x in xs]); out |= {"again_pss": m["pss"], "again_anon": m["anon"]}
        out["together_cpu"], out["together_ms"] = together(l, xs, sids, shared)
        time.sleep(.5); m = add([x.mem() for x in xs]); out |= {"then_pss": m["pss"], "then_anon": m["anon"]}
        # All but the first thread close, as Ciel does after 2 idle minutes.
        for i, sid in enumerate(sids[1:], 1): (xs[0].call("session/close", {"sessionId": sid}) if shared else xs[i].end())
        time.sleep(.5); m = xs[0].mem(); out |= {"left_pss": m["pss"], "left_anon": m["anon"]}
        xs[0].end(); return out
    finally: shutil.rmtree(l.dir, ignore_errors=True)
if __name__ == "__main__":
    if sys.argv[1] == "one": b, n, shared, real = sys.argv[2:]; print(json.dumps(play(b, int(n), shared == "1", real == "1"))); raise SystemExit
    real = "--real" in sys.argv; rounds, counts, *bins = [v for v in sys.argv[1:] if v != "--real"]; seen = {}
    for r in range(int(rounds)):
        for n in counts.split(","):
            for shared in "10":
                for b in bins:
                    label, path = b.split("=", 1); got = subprocess.run([sys.executable, __file__, "one", path, n, shared, str(int(real))], capture_output=True, text=True)
                    if got.returncode: print("failed", label, n, shared, got.stderr[-600:], flush=True); continue
                    seen.setdefault((label, int(n), shared), []).append(json.loads(got.stdout.splitlines()[-1]))
    print("as Ciel starts them" if real else "as the exam does")
    keys = ["pss", "anon", "rss", "children", "connections", "cpu", "turn_cpu", "again_pss", "again_anon", "together_cpu", "together_ms", "then_pss", "then_anon", "left_pss", "left_anon"]
    print(f"{'':24}" + "".join(f"{k:>13}" for k in keys))
    for (label, n, shared), rs in sorted(seen.items()): print(f"{label:8}{n:3} in {'1 process ' if shared == '1' else f'{n} processes':11}" + "".join(f"{statistics.median(r[k] for r in rs):13.3f}" for k in keys) + f"  ({len(rs)})")
