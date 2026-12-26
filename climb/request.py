"""request.py <traced binary> <turns> <images 0|1> [far] [plays]: what a request of a thread of that size costs, by step. Needs lab.rs in the binary."""
import json, os, statistics as st, sys, time
from argparse import Namespace
from pathlib import Path
sys.path.insert(0, str(Path(__file__).parent))
import lab
if 'NET_MS' in os.environ: import slownet
PARTS = "read move sum seal socket base64".split()
def play(binary, turns, images, far, plays):
    a = Namespace(binary=binary, real=True, far=far, disk=False, pace=False, socket=True, prof=os.environ.get("PROF"), strace=None, keep=False, seed="1", nopin=False)
    l = lab.Lab(a); sys.setswitchinterval(0.0002); out = []; think, perf = float(os.environ.get("THINK", 0)), os.environ.get("PERF")
    try:
        b = l.start(); b.new()
        for i in range(turns): b.turn([[{"think": l.text(250)}, l.read()], [{"think": l.text(200)}, l.read(), l.grep()], [{"text": l.text(700)}]], images=1 if images and i in (3, 11) else 0)
        b.end(); import shutil; shutil.copytree(l.dir / 'home/sessions', l.dir / 'kept'); trace = l.dir / "trace"; os.environ["CIELR_TRACE"] = str(trace); start = lab.Lab.start
        for _ in range(plays):
            shutil.rmtree(l.dir / 'home/sessions'); shutil.copytree(l.dir / 'kept', l.dir / 'home/sessions'); trace.unlink(missing_ok=True); env = dict(os.environ)
            # `start` makes its own environment, so the path goes in through a wrapper.
            wrap = l.dir / "run"; wrap.write_text(f"#!/bin/sh\nCIELR_TRACE={trace} exec {l.dir}/cielr \"$@\"\n"); wrap.chmod(0o755); keep, l.bin = l.bin, wrap
            x = l.start(); l.bin = keep; n = len(l.model.reqs); x.resume(b.sid); l.model.think = think; time.sleep(think)
            s, first, _ = x.turn([[l.read()], [{"text": l.text(300)}]]); c0 = x.cpu()
            if perf:
                import subprocess
                p = subprocess.Popen(["perf", "record", "-q", "-e", "cpu-clock", "-F", "9000", "-g", "-o", perf, "-p", str(x.pid)]); time.sleep(1); w = {"call": "bash", "args": {"command": "true"}}
                small = {"call": "read", "args": {"path": "AGENTS.md"}}; [x.turn([[small] for _ in range(40)] + [[{"text": "ok"}]]) for _ in range(5)]
                p.send_signal(2); p.wait(); x.end(); return []
            x.turn([[l.read()] for _ in range(11)] + [[{"text": l.text(300)}]]); c = x.cpu() - c0; x.end()
            l.model.think = 0
            rows = [json.loads(r) for r in trace.read_text().splitlines()]; hz = (rows[-1]["tsc"] - rows[0]["tsc"]) / (rows[-1]["mono"] - rows[0]["mono"])
            reqs = l.model.reqs[n:]; assert len(rows) == len(reqs), (len(rows), len(reqs))
            for k, (r, q) in enumerate(zip(rows, reqs)):
                m = [(w, t / 1e6, u / 1e6) for w, t, u in r["marks"]]; p = {w: v / hz / 1e6 for w, v in zip(PARTS, r["parts"])}
                steps = {f"{v[0]} > {w[0]}": (w[1] - v[1], w[2] - v[2]) for v, w in zip(m, m[1:])}
                body = {w: (t, u) for w, t, u in m}; up = body["body over"][0] - body["connected"][0]; cpu = body["body over"][1] - body["connected"][1]
                out.append({"k": k, "mb": q[1] / 1e6, "steps": steps, "parts": p, "upload": up, "upload_cpu": cpu, "server_has_it": q[0] * 1e3 - body["body over"][0], "before": body["connected"][0] - (m[0][1]), "from_prompt": q[0] * 1e3 - s * 1e3 if k == 0 else None, "prompt_seen": m[0][1] - s * 1e3 if k == 0 else None, "counts": r["parts"][6:9], "turn_cpu": c})
    finally:
        import shutil; [shutil.rmtree(d, ignore_errors=True) for d in (l.dir, l.disk) if d]
    return out
if __name__ == "__main__":
    b, t, i = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]); far = float(sys.argv[4]) if len(sys.argv) > 4 else 0; plays = int(sys.argv[5]) if len(sys.argv) > 5 else 6
    rows = play(b, t, i, far, plays)
    if not rows: sys.exit()
    if 'RAW' in os.environ: open(os.environ['RAW'], 'a').write(json.dumps({'args': sys.argv[2:], 'ms': os.environ.get('NET_MS'), 'think': os.environ.get('THINK'), 'rows': rows}) + '\n')
    med = lambda k, f: st.median(f(r) for r in rows if k(r))
    for name, k in (("first request after a resume", lambda r: r["k"] == 0), ("later requests of a turn", lambda r: r["k"] >= 4)):
        g = lambda f: round(med(k, f), 3)
        print(f"== {name}: {g(lambda r: r['mb'])} MB, {g(lambda r: r['counts'][2])} reads, {g(lambda r: r['counts'][1])} writes; upload {g(lambda r: r['upload'])} ms wall, {g(lambda r: r['upload_cpu'])} ms CPU; server has it {g(lambda r: r['server_has_it'])} ms after")
        print("   parts:", {w: g(lambda r: r["parts"][w]) for w in PARTS}, "rest of upload CPU", g(lambda r: r["upload_cpu"] - sum(r["parts"].values())))
        one = next(r for r in rows if k(r)); print("   steps (wall, CPU):"); [print(f"     {s:36} {g(lambda r: r['steps'].get(s, (0, 0))[0]):8} {g(lambda r: r['steps'].get(s, (0, 0))[1]):8}") for s in one["steps"]]
        if name[0] == "f": print("   prompt sent > seen", g(lambda r: r["prompt_seen"]), " prompt sent > server has the request", g(lambda r: r["from_prompt"]))
    print("CPU of a turn with 12 requests", round(st.median(r["turn_cpu"] for r in rows), 2))
