"""study_steps.py <folder of binaries> <step> <out folder>: instructions per event and touched pages of each study program."""
import os, signal, sys, tempfile, time
from pathlib import Path
sys.argv, args = [sys.argv[0], "x"], sys.argv[1:]
src = (Path(__file__).parent / "bench.py").read_text(); exec(src.rstrip()[:-7], globals())
folder, step, out = args
def quiet(pid):
    """Returns once the program executed nothing for 40 ms."""
    ran = lambda: sum(int(Path(f"/proc/{pid}/task/{t}/schedstat").read_text().split()[0]) for t in os.listdir(f"/proc/{pid}/task"))
    was = ran()
    while True:
        time.sleep(.04); now = ran()
        if now == was: return
        was = now
for name in ("today", "tuned", "own", "smol"):
    with tempfile.TemporaryDirectory(dir="/dev/shm") as t:
        m = Model(20, 0); x = App(f"{folder}/{name}", m, t, (step, f"{out}/{name}")); n = 0; got = []
        def dump():
            global n
            f = Path(f"{out}/{name}.{n}"); f.unlink(missing_ok=True); os.kill(x.pid, signal.SIGUSR1)
            while not f.exists(): time.sleep(.05)
            n += 1; rows = f.read_text().splitlines(); got.append((int(rows[0].split()[3]), {int(r.split()[0], 16) for r in rows[1:]}))
        time.sleep(1); dump(); x.ask("turn", "turn"); x.ask("turn", "turn"); time.sleep(1); dump(); 
        pid = Path(f"{out}/{name}.pid").read_text()
        def before(i):
            # In step with the program, or events pile up behind the slow tracer and share their wakes.
            while x.lines < i: time.sleep(.002)
            quiet(pid)
        m.before = before
        x.ask("turn", "turn"); time.sleep(1); dump(); m.events = 60; x.ask("turn", "turn"); time.sleep(1); dump()
        x.end()
        code = lambda s: f"{len({a // 4096 for a in s}) * 4} KiB in 4 KiB pages, {len({a // 65536 for a in s}) * 64} KiB in 64 KiB groups"
        print(name, "start:", got[0][0], "instructions,", code(got[0][1])); print("   per event:", (got[3][0] - got[2][0]) / 40, "| all touched:", code(set().union(*(g[1] for g in got))), flush=True)
