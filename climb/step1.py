"""step1.py <rounds> <label>=<binary>...: CPU, wakeups and system calls of 1 paced `write` call, and of paced text next to it."""
import argparse, collections, json, os, re, statistics as st, subprocess, sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent))
import lab
def switches(pid):
    n = 0
    for t in os.listdir(f"/proc/{pid}/task"):
        n += int(re.search(r"^voluntary_ctxt_switches:\s+(\d+)", Path(f"/proc/{pid}/task/{t}/status").read_text(), re.M)[1])
    return n
def play(binary, seed, strace=None):
    binary, _, ms = binary.partition("@"); os.environ["QUIET_MS"] = ms or "0"
    a = argparse.Namespace(binary=binary, pace=True, prof=None, strace=strace, keep=False, seed=seed, nopin=False, socket=False, smaps=None)
    l = lab.Lab(a); x = l.start(); x.new(); x.turn([[{"text": "hi"}]])
    l.model.piece = 0.004; out = {}
    w = l.write(); k = len(lab.cut(json.dumps(w["args"])))
    if not strace:
        c, s = x.cpu(), switches(x.pid)
        t0, _, t1 = x.turn([[w], [{"text": "ok"}]]); out |= {"write_ms": x.cpu() - c, "write_wakes": switches(x.pid) - s, "pieces": k, "took": t1 - t0}
        g = l.read(); c, s = x.cpu(), switches(x.pid); x.turn([[g], [{"text": "ok"}]]); out |= {"read_ms": x.cpu() - c, "read_wakes": switches(x.pid) - s}
    else: x.turn([[w], [{"text": "ok"}]])
    x.end(); subprocess.run(["rm", "-rf", str(l.dir)]); return out
if __name__ == "__main__":
    names = [b.split("=", 1) for b in sys.argv[2:]]; runs = collections.defaultdict(list)
    for r in range(int(sys.argv[1])):
        for n, b in names if r % 2 == 0 else names[::-1]: runs[n].append(play(b, str(r)))
    for k in runs[names[0][0]][0]: print(f"{k:12}" + "".join(f"{n:>8} {st.median(o[k] for o in runs[n]):10.2f}" for n, _ in names))
