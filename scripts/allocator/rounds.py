"""rounds.py <rounds> <out.jsonl> <scenario,..> <binary>...: interleaved runs"""
import json, subprocess, sys
from pathlib import Path
S = Path(__file__).parent
rounds, out, scenarios, *binaries = sys.argv[1:]
loop = subprocess.Popen(["setpriv", "--pdeathsig", "KILL", "chrt", "--idle", "0", "sh", "-c", "while :; do :; done"])
order = list(binaries)
with open(out, "a") as f:
    for r in range(int(rounds)):
        for s in scenarios.split(","):
            for b in order:
                p = subprocess.run([sys.executable, S / "bench.py", b, s, f"seed{r}"], capture_output=True, text=True)
                if p.returncode: print("FAIL", b, s, r, p.stderr[-1500:], flush=True); continue
                f.write(json.dumps({"binary": Path(b).name, "scenario": s, "round": r, **json.loads(p.stdout)}) + "\n"); f.flush()
        order.append(order.pop(0)); print("round", r + 1, flush=True)
loop.kill()
