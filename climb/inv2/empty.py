"""empty.py <rounds> label=binary ...: what 1 thread without a prompt holds, KiB, medians. With the machine's certificates and with only our own."""
import argparse, collections, json, os, re, shutil, statistics as st, sys, time
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import lab
rounds, *bins = sys.argv[1:]; bins = [b.split("=", 1) for b in bins]; got = collections.defaultdict(list)
def held(x):
    out = collections.Counter(); kind = None
    for line in Path(f"/proc/{x.pid}/smaps").read_text().splitlines():
        m = re.match(r"[0-9a-f]+-[0-9a-f]+ (\S+) \S+ \S+ (\d+)\s*(.*)", line)
        if m: kind = {"r--p": "constants", "r-xp": "code"}.get(m[1], "written") if m[2] != "0" else "own"
        elif line.startswith("Pss:"): out[kind] += int(line.split()[1]); out["pss"] += int(line.split()[1])
        elif line.startswith("Anonymous:"): out["anon"] += int(line.split()[1])
    return out
init = lab.Acp.__init__
def acp(self, l, cmd, env):
    if l.only_ours: env["SSL_CERT_FILE"] = str(Path(env["SSL_CERT_FILE"]).parent / "ca.pem")
    init(self, l, cmd, env)
lab.Acp.__init__ = acp
for mode in "exam", "exam, our own root only", "real":
    for r in range(int(rounds)):
        for label, b in bins if r % 2 == 0 else bins[::-1]:
            # A process of its own, because the lab enters namespaces for the real network.
            out, into = os.pipe(); pid = os.fork()
            if not pid:
                a = argparse.Namespace(binary=os.path.abspath(b), scenario="turn", real=mode == "real", socket=mode == "real", far=0, disk=False, keep=False, pace=None, prof=None, strace=None, smaps=None, nopin=False, seed=str(r + 1), turns=1)
                l = lab.Lab(a); l.only_ours = "only" in mode
                try:
                    x = l.start(); time.sleep(.4); ready = held(x); x.new(); time.sleep(.5); os.write(into, json.dumps([ready, held(x)]).encode()); x.end()
                finally: [shutil.rmtree(d, ignore_errors=True) for d in (l.dir, l.disk) if d]; os._exit(0)
            os.close(into); text = os.fdopen(out).read(); os.waitpid(pid, 0)
            for state, row in zip(("ready", "empty"), json.loads(text) if text else ()): got[mode, state, label].append(collections.Counter(row))
    for state in "ready", "empty":
        print(f"\n{mode}, {state}")
        for label, _ in bins:
            rows = got[mode, state, label]; print(f"  {label:10}" + "".join(f"{k} {st.median(q[k] for q in rows):6.0f} ({min(q[k] for q in rows)}-{max(q[k] for q in rows)})  " for k in ("pss", "anon", "constants", "code", "written")), flush=True)
