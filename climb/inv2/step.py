"""step.py <rounds> label=binary ...: own memory, faults and CPU of 1 thread in 4 states, binaries in turns, medians. Each thread is a process of its own."""
import argparse, collections, json, os, re, shutil, statistics as st, sys, time
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import lab
rounds, *bins = sys.argv[1:]; bins = [b.split("=", 1) for b in bins]; got = collections.defaultdict(list)
STATES = {"small": (False, False), "coding": (False, False), "mcp": (True, False), "mcp+socket": (True, True), "after": (False, False), "rules": (False, False), "long": (False, False)}
def faults(x): return int(Path(f"/proc/{x.pid}/stat").read_text().rpartition(")")[2].split()[7])
def play(b, state, seed):
    real, socket = STATES[state]
    a = argparse.Namespace(binary=os.path.abspath(b), scenario="turn", real=real, socket=socket, far=0, disk=False, keep=False, pace=None, prof=None, strace=None, smaps=None, nopin=False, seed=str(seed), turns=1)
    l = lab.Lab(a); out = {}
    try:
        if state == "rules": (l.dir / "work/AGENTS.md").write_text("# Rules\n" + l.code(60000))
        x = l.start(); x.new(); time.sleep(.3); c, f = x.cpu(), faults(x)
        if state in ("coding", "rules"): x.turn(lab.coding(l))
        elif state == "long": lab.build_long(l, x, 120)
        else:
            x.turn([[l.read()], [l.bash()], *l.tools(), [{"text": l.text(300)}]]); x.turn(lab.small(l))
            if state == "after": [x.turn(lab.small(l)) for _ in range(20)]
        time.sleep(.5); out = {"own": x.mem()["anon"] * 1024, "faults": faults(x) - f, "cpu": x.cpu() - c}; x.end()
        if state in ("rules", "long"):
            sid = x.sid; x = l.start(); time.sleep(.2); c = x.cpu(); s, at = x.resume(sid); out["resume ms"] = (at - s) * 1e3; out["resume cpu"] = x.cpu() - c
            time.sleep(.3); out["resumed own"] = x.mem()["anon"] * 1024; c = x.cpu(); x.turn(lab.small(l)); time.sleep(.3); out["turn cpu"] = x.cpu() - c; out["then own"] = x.mem()["anon"] * 1024; x.end()
    finally: [shutil.rmtree(d, ignore_errors=True) for d in (l.dir, l.disk) if d]
    return out
for state in os.environ.get("STATES", " ".join(STATES)).split():
    for r in range(int(rounds)):
        for label, b in bins if r % 2 == 0 else bins[::-1]:
            out, into = os.pipe(); pid = os.fork()
            if not pid:
                try: os.write(into, json.dumps(play(b, state, r + 1)).encode())
                finally: os._exit(0)
            os.close(into); text = os.fdopen(out).read(); os.waitpid(pid, 0)
            if text: got[state, label].append(json.loads(text))
    print(f"\n{state}")
    for label, _ in bins:
        rows = got[state, label]; base = got[state, bins[0][0]]
        print(f"  {label:10} n {len(rows):2} " + "".join(f"{k} {st.median(q[k] for q in rows):7.1f} ({min(q[k] for q in rows):.0f}-{max(q[k] for q in rows):.0f}) pairs {st.median(q[k] - p[k] for q, p in zip(rows, base)):+6.2f}   " for k in rows[0]), flush=True)
