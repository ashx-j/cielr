"""threads.py <binary> <folder>... [--rounds 9] [--threads 1,2,3,4] [--base <binary>]: what `grep` and `find` cost in large folders with
CIELR_TRIAL_THREADS threads, a trial on the branch climb/search-threads that no released binary has. climb/folders.sh makes the folders. Each number of threads has its own process, and they take turns.
Elapsed is from the end of the answer to the next request, and `peak` and `after` are the most memory of its own during the calls and
0.3 s after them, in MiB. It stops when any output differs from that of 1 thread, or of `--base`."""
import argparse, json, re, shutil, statistics as st, subprocess, time, types
from pathlib import Path
import lab as L, search
KINDS = {"grep none": ("grep", {"pattern": "needle_zz"}), "grep regex none": ("grep", {"pattern": r"needle_\w+zz"}), "grep cut at 100": ("grep", {"pattern": "return"}), "grep late hits": ("grep", {"pattern": "unwinding|backtrace", "limit": 100000, "context": 1}),
         "grep cut at 50 KB": ("grep", {"pattern": "import", "limit": 100000}), "find none": ("find", {"pattern": "*.zz"}), "find all": ("find", {"pattern": "*", "limit": 1000000}), "find cut": ("find", {"pattern": "*.[jr]s"}), "ls": ("ls", {}), "4 greps in 1 answer": [("grep", {"pattern": f"needle_{i}zz"}) for i in range(4)]}

class Lab(L.Lab):
    more = {}
    def start(self):
        env = {"HOME": str(self.dir / "user"), "CIELR_HOME": str(self.dir / "home"), "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "HTTPS_PROXY": f"http://127.0.0.1:{self.model.port}", "SSL_CERT_FILE": str(L.CERTS / "bundle.pem"), **self.more}
        return L.Acp(self, [str(self.bin), "acp", "--route", "chatgpt"], env)

def anon(pid, peak=False):
    t = Path(f"/proc/{pid}/status").read_text(); g = lambda k: int(re.search(rf"^{k}:\s+(\d+)", t, re.M)[1]) / 1024
    return g("VmHWM") - g("RssFile") - g("RssShmem") if peak else g("RssAnon")

def main():
    p = argparse.ArgumentParser(description=__doc__); p.add_argument("binary"); p.add_argument("folders", nargs="+"); p.add_argument("--rounds", type=int, default=9); p.add_argument("--threads", default="1,2,3,4"); p.add_argument("--base"); p.add_argument("--split"); a = p.parse_args()
    for folder in a.folders:
        folder = str(Path(folder).resolve()); runs = {}
        for n in ([0] if a.base else []) + [int(n) for n in a.threads.split(",")]:
            l = Lab(types.SimpleNamespace(binary=a.binary if n else a.base, seed="1", pace=False, real=False, far=0, nopin=True, disk=False, prof=None, strace=None, socket=False)); l.more = {"CIELR_TRIAL_THREADS": str(n), **({"CIELR_TRIAL_SPLIT": a.split} if a.split else {})}
            (l.dir / "user/.gitconfig").write_text(search.CONFIG); x = l.start(); runs[n] = (l, x, {k: [] for k in KINDS})
        said = {}
        for r in range(a.rounds + 1):
            for k, calls in KINDS.items():
                calls = calls if isinstance(calls, list) else [calls]
                for n, (l, x, got) in (runs.items() if r % 2 else reversed(runs.items())):
                    x.sid = x.call("session/new", {"cwd": folder, "mcpServers": []})[2]["sessionId"]; x.call("session/set_config_option", {"sessionId": x.sid, "configId": "mode", "value": "full"})
                    Path(f"/proc/{x.pid}/clear_refs").write_text("5"); at, c, ups = len(l.model.reqs), x.cpu(), len(x.ups)
                    x.turn([[{"call": tool, "args": args} for tool, args in calls], [{"text": "ok"}]]); c = x.cpu() - c; peak = anon(x.pid, True); ms = (l.model.reqs[at + 1][0] - l.model.ends[at]) * 1e3; time.sleep(.3)
                    text = sorted(json.dumps(j["params"]["update"]["content"]) for _, j in x.ups[ups:] if j["params"]["update"].get("status") in ("completed", "failed"))
                    if said.setdefault(k, text) != text: raise SystemExit(f"{folder} {k}: {n} threads say something else")
                    if r: got[k].append((ms, c, peak, anon(x.pid), sum(map(len, text))))
        print(f"\n### {Path(folder).name}, median of {a.rounds}\n\n| Call | Threads | Elapsed ms | CPU ms | Peak MiB | After MiB | KB of result |\n| --- | --- | --- | --- | --- | --- | --- |")
        for k in KINDS:
            for n, (_, _, got) in runs.items(): m = [st.median(c) for c in zip(*got[k])]; print(f"| {k} | {n or 'base'} | {m[0]:.2f} | {m[1]:.2f} | {m[2]:.2f} | {m[3]:.2f} | {m[4] / 1e3:.1f} |")
        for l, x, _ in runs.values(): x.end(); shutil.rmtree(l.dir, ignore_errors=True)
if __name__ == "__main__": main()
