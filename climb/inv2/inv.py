"""Plays 5 open threads as the lab's fleet does and copies what each process holds.
inv.py <binary> <out folder> [--real] [--log] [--mem] [--states "fleet one empty"]"""
import argparse, json, os, shutil, struct, sys, time
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from lab import Lab, Acp, small
p = argparse.ArgumentParser(); p.add_argument("binary"); p.add_argument("out"); p.add_argument("--states", default="empty fleet"); p.add_argument("--log", action="store_true"); p.add_argument("--mem", action="store_true"); p.add_argument("--real", action="store_true"); p.add_argument("--nopin", action="store_true"); p.add_argument("--seed", default="1")
a = p.parse_args(); a.pace = a.prof = a.strace = a.smaps = None; a.keep = a.disk = False; a.socket = a.real; a.far = 0
out = Path(a.out).resolve(); out.mkdir(parents=True, exist_ok=True)
name_next = None
init = Acp.__init__
def acp(self, lab, cmd, env):
    if a.log: env["CIELR_HEAPLOG"] = f"{out}/{name_next}.heaplog"
    init(self, lab, cmd, env)
Acp.__init__ = acp
def start(l, name):
    global name_next; name_next = name; return l.start()
def snap(x, name):
    d = out / name; shutil.rmtree(d, ignore_errors=True); d.mkdir()
    for f in ("smaps", "smaps_rollup", "status", "maps"): (d / f).write_text(Path(f"/proc/{x.pid}/{f}").read_text())
    (d / "threads").write_text("".join(f"{t.name} {(t/'comm').read_text().strip()} {(t/'syscall').read_text() if os.access(t/'syscall', os.R_OK) else ''}\n" for t in Path(f"/proc/{x.pid}/task").iterdir()))
    (d / "fds").write_text("".join(f"{f.name} {os.readlink(f)}\n" for f in Path(f"/proc/{x.pid}/fd").iterdir()))
    pm = open(f"/proc/{x.pid}/pagemap", "rb", 0); mem = open(f"/proc/{x.pid}/mem", "rb", 0); pages = {}
    with open(d / "mem", "wb") as m:
        for line in (d / "maps").read_text().splitlines():
            r, prot = line.split()[:2]; s, e = (int(v, 16) for v in r.split("-"))
            if s >= 1 << 47 or "heaplog" in line: continue
            pm.seek(s // 4096 * 8); raw = pm.read((e - s) // 4096 * 8)
            for i, (v,) in enumerate(struct.iter_unpack("<Q", raw)):
                if v >> 63 or v >> 62 & 1:
                    at = s + i * 4096; anon = not (v >> 61 & 1); pages[at] = "anon" if anon else "file"
                    if anon and a.mem: mem.seek(at); m.write(struct.pack("<Q", at) + mem.read(4096))
    (d / "pages.json").write_text(json.dumps(pages))
    if a.log:
        f = open(out / f"{name}.heaplog", "rb"); n = 0
        while (w := f.read(344)) and w[0]: n += 1
        (d / "logged").write_text(str(n))
    print(name, json.dumps(x.mem()), "connections", x.lab.model.opened, flush=True)
l = Lab(a)
try:
    if "empty" in a.states: x = start(l, "empty"); x.new(); time.sleep(.4); snap(x, "empty"); x.end()
    xs = []
    for i in range(5):
        x = start(l, f"fleet{i}"); x.new(); x.turn([[l.read()], [l.bash()], *l.tools(), [{"text": l.text(300)}]]); x.turn(small(l)); xs.append(x)
    time.sleep(.5)
    for i, x in enumerate(xs): snap(x, f"fleet{i}")
    [x.end() for x in xs]
finally: shutil.rmtree(l.dir, ignore_errors=True)
