"""sets.py <sym> <out.json>: which functions each session of the list runs, and those of the lab's threads."""
import json, sys
from pathlib import Path
sys.path[:0] = [str(Path(__file__).resolve().parents[2] / "scripts/layout"), str(Path(__file__).parent)]
from tracer import Program, trace
from session import CLAUDE, PLAYS, TOOLS
here = Path(__file__).parent; p = Program(sys.argv[1]); res = {}
def run(name, cmd):
    ran, code = trace(p, cmd, log=f"/tmp/{name}.log"); print(name, len(ran), "exit", code, flush=True)
    if not code: res[name] = ran
for play in ["at_empty", "at_first", "at_turn", "at_long", *(x for x in PLAYS if "claude" not in x), *TOOLS]: run(play, [sys.executable, "-B", here / "play.py", p.path, play])
for s in ("turn", "long", "turn --real"): run("lab " + s, [sys.executable, "-B", here.parent / "lab.py", p.path, *s.split()])
json.dump({"funcs": [[a, p.sizes[a], n] for a, n in sorted(p.functions.items())], "ran": res}, open(sys.argv[2], "w"))
