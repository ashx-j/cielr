"""derive.py <root of a checkout> <out folder>: adds the functions that the sessions run and the list lacks, takes out those that are gone, and measures the binary it makes.
A quick stand-in for `layout.py record`: it leaves the groups of the tests and the constants as they are."""
import shutil, sys
from pathlib import Path
root, out = Path(sys.argv[1]).resolve(), Path(sys.argv[2]); sys.path.insert(0, str(root / "scripts/layout"))
import layout as L; sys.setrecursionlimit(20000)
program, _ = L.traceable(); known = L.names(program, program.functions); old = L.ORDER.read_text().splitlines()
ran = {p: L.called(program, p) for p in [*L.playable(), *L.TOOLS]}
new = [n for n in old if n.startswith("#") or n.startswith(".") or n in known]; where = {n: i for i, n in enumerate(new)}
print(f"{len(old) - len(new)} names are gone", flush=True)
after, seen = {}, set(new); added = 0
start, turns = new.index(L.START), new.index(L.TURNS)
for play, names in ran.items():
    last = L.START if play in L.STARTS else L.TURNS
    for n in names:
        if n not in seen: after.setdefault(last, []).append(n); seen.add(n); added += 1
        elif n in where and play not in L.STARTS and where[n] < turns: continue
        last = n
def walk(names):
    for n in names:
        yield n
        yield from walk(after.pop(n, []))
lines = list(walk(new)); assert not after, after
print(f"{added} names are new", flush=True); L.ORDER.write_text("\n".join(lines) + "\n"); shutil.copy(L.ORDER, out)
program, _ = L.traceable(); path = L.shipped(program); shutil.copy(path, out / "own"); L.TIMES = 9
shutil.copy(L.FOLDER / "traceable", out / "own.sym")
for state, size in L.held(path).items(): print(f"{state}: {size} MiB with a list of its own", flush=True)
