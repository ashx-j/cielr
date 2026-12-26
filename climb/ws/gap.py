"""gap.py <binary> <turns> <plays>: with a model that thinks 1.5 s, how long after an answer's end the server has the next whole request."""
import os, shutil, statistics as st, sys, time
from argparse import Namespace
from pathlib import Path
sys.path.insert(0, str(Path(__file__).parent))
import lab, slownet
b, turns, plays = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
a = Namespace(binary=b, real=True, far=0, disk=False, pace=False, socket=True, prof=None, strace=None, keep=False, seed="1", nopin=False)
l = lab.Lab(a); sys.setswitchinterval(0.0002); m = l.model; first, later, mb, new, cpu = [], [], [], [], []
try:
    x = l.start(); x.new()
    for i in range(turns): x.turn([[{"think": l.text(250)}, l.read()], [{"think": l.text(200)}, l.read(), l.grep()], [{"text": l.text(700)}]])
    x.end(); shutil.copytree(l.dir / "home/sessions", l.dir / "kept")
    for _ in range(plays):
        shutil.rmtree(l.dir / "home/sessions"); shutil.copytree(l.dir / "kept", l.dir / "home/sessions")
        y = l.start(); y.resume(x.sid); m.think = 1.5; s, f, _ = y.turn([[l.read()], [{"text": l.text(300)}]]); first.append((f - s) * 1e3)
        time.sleep(1.5); c = y.cpu(); n = len(m.reqs); y.turn([[l.read()] for _ in range(11)] + [[{"text": l.text(300)}]]); cpu.append(y.cpu() - c); m.think = 0; y.end()
        r, e = m.reqs[n:], m.ends[n:]; later += [(r[k + 1][0] - e[k]) * 1e3 for k in range(2, len(r) - 1)]; mb += [q[1] / 1e6 for q in r[3:]]
finally: [shutil.rmtree(d, ignore_errors=True) for d in (l.dir, l.disk) if d]
q = lambda v: f"{st.median(v):.1f} ({min(v):.1f} to {max(v):.1f})"
print(f"{Path(b).name:5} idle={os.environ.get('NET_IDLE', '1')} {os.environ['NET_MS']} ms, {turns} turns: first request {q(first)} ms after the prompt; a later one of {st.median(mb):.3f} MB {q(later)} ms after the answer before; CPU of the turn {st.median(cpu):.1f} ms", flush=True)
