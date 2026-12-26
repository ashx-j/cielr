"""blocks.py <sym binary> <out.json> <play>...: which basic blocks of the program each session runs, with a breakpoint at each."""
import json, re, subprocess, sys, time
from bisect import bisect_right
from pathlib import Path
R = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(R / "scripts/layout"))
from tracer import Program, trace, INT3
class Blocks(Program):
    def __init__(self, path):
        super().__init__(path)
        starts, after = set(self.functions), False
        self.ends = []
        for l in subprocess.Popen(["objdump", "-d", "-w", "--no-show-raw-insn", str(self.path)], stdout=subprocess.PIPE, text=True).stdout:
            m = re.match(r"\s*([0-9a-f]+):\s+(\S+)\s*(.*)", l)
            if not m: continue
            at, op = int(m[1], 16), m[2]
            if after and op not in ("int3", "nop", "nopw", "nopl", "xchg", "cs", "data16", "(bad)"): starts.add(at); after = False
            if op[0] == "j" or op in ("ret", "repz", "notrack", "bnd", "ud2", "hlt", "loop", "xbegin"):
                after = True
                if t := re.match(r"([0-9a-f]+)\b", m[3]): starts.add(int(t[1], 16))
        self.starts = sorted(starts)
        self.code = []
        for line in self.readelf("-S"):
            if f := re.match(r"\s*\[\s*\d+\] \.text\S*\s+\S+\s+(\w+)\s+(\w+)\s+(\w+)", line):
                a, o, z = (int(t, 16) for t in f.groups()); plain = self.image[o:o + z]; marked = bytearray(plain)
                for s in self.starts:
                    if a <= s < a + z: marked[s - a] = INT3
                self.code.append((a, plain, bytes(marked)))
    def runs_in(self, pid):
        # A session asks for the version first, which no thread does.
        with open(f"/proc/{pid}/cmdline", "rb") as f: return b"--version" not in f.read() and super().runs_in(pid)
if __name__ == "__main__":
    b, out, *plays = sys.argv[1:]
    p = Blocks(b); print(len(p.functions), "functions", len(p.starts), "blocks", flush=True); res = {}
    for play in plays:
        t = time.time(); ran, code = trace(p, [sys.executable, "-B", R / "climb/lab.py", p.path, play[4:]] if play.startswith("lab:") else [sys.executable, "-B", Path(__file__).parent / "play.py", p.path, play], log=f"{out}.{play.replace(chr(58), chr(45))}.log")
        print(play, len(ran), "blocks", "exit", code, f"{time.time()-t:.0f} s", flush=True); res[play] = ran
    funcs = sorted((a, p.sizes[a], n[0]) for a, n in p.functions.items() if p.sizes[a])
    json.dump({"starts": p.starts, "funcs": funcs, "ran": res}, open(out, "w"))
