"""trace.py <binary> <scenario> <prefix...>: one bench run with cielR started under a tool"""
import sys, subprocess, pathlib
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import run
prefix = sys.argv[3:]; real = subprocess.Popen
class P(real):
    def __init__(self, args, **k): super().__init__([*prefix, *args] if "acp" in map(str, args) else args, **k)
subprocess.Popen = P
sys.argv = ["bench.py", sys.argv[1], sys.argv[2], "seed0"]
exec(open(pathlib.Path(__file__).parent / "bench.py").read())
