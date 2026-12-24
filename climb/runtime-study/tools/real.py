"""real.py <lab.py> <cielr with symbols> <step> <out folder>: which code pages the real cielR touches, by phase.

Phase 0 is start and `session/new`, 1 two turns that warm up, 2 a turn with 20 pieces of text and 3 one with 60.
Also writes `resident`, the pages of the program an empty thread holds in a normal run.
"""
import argparse, os, signal, struct, sys, time
from pathlib import Path
lab_file, binary, step, out = sys.argv[1:]
src = Path(lab_file).read_text(); assert src.rstrip().endswith("\nmain()")
lab = {"__file__": lab_file, "__name__": "lab"}; exec(compile(src.rstrip()[:-7], lab_file, "exec"), lab)

def fresh():
    a = argparse.Namespace(binary=binary, seed="1", pace=False, prof=None, strace=None, nopin=False)
    return lab["Lab"](a)

l = fresh(); x = l.start(); x.new(); time.sleep(.3)
print("empty thread", x.mem())
with open(f"/proc/{x.pid}/pagemap", "rb") as pm, open(f"{out}/resident", "w") as f:
    for line in Path(f"/proc/{x.pid}/maps").read_text().splitlines():
        if "cielr" not in line: continue
        a, b = (int(v, 16) for v in line.split()[0].split("-")); off = int(line.split()[2], 16)
        pm.seek(a // 4096 * 8); d = struct.unpack(f"<{(b - a) // 4096}Q", pm.read((b - a) // 4096 * 8))
        for i, e in enumerate(d):
            if e >> 63: f.write(f"{a + i * 4096:x} {off + i * 4096:x} {line.split()[1]} {'file' if e >> 61 & 1 else 'own'}\n")
x.end()

l = fresh(); real = lab["subprocess"].Popen
def stepped(cmd, **k): return real([step, f"{out}/steps", *cmd], **k)
lab["subprocess"].Popen = stepped
x = l.start(); n = 0
def dump():
    global n
    os.kill(x.pid, signal.SIGUSR1)
    while not Path(f"{out}/steps.{n}").exists(): time.sleep(.05)
    n += 1; print("phase", n - 1, "done", flush=True)
x.new(); time.sleep(1); dump()
x.turn([[{"text": l.text(600)}]]); x.turn([[{"text": l.text(600)}]]); time.sleep(1); dump()
pid = Path(f"{out}/steps.pid").read_text()
class Paced:
    """The lab's `time`, with a `sleep` that ends once cielR executed nothing for 40 ms. A fixed wait is
    shorter than what the tracer needs for a piece, and pieces that pile up share their wakes."""
    def __getattr__(self, name): return getattr(time, name)
    def sleep(self, _):
        ran = lambda: sum(int(Path(f"/proc/{pid}/task/{t}/schedstat").read_text().split()[0]) for t in os.listdir(f"/proc/{pid}/task"))
        was = ran()
        while True:
            time.sleep(.04); now = ran()
            if now == was: return
            was = now
lab["time"] = Paced(); l.model.piece = 1
x.turn([[{"text": l.text(120)}]]); time.sleep(1); dump()
x.turn([[{"text": l.text(360)}]]); time.sleep(1); dump()
lab["subprocess"].Popen = real; x.p.stdin.close(); x.p.wait(60)
