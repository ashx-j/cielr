"""bench.py <binary> <empty|greps|long|many|rounds> <seed>: prints one JSON of numbers for cielR alone."""
import json, os, random, resource, shutil, signal, sys, tempfile, threading, time
from pathlib import Path
from statistics import median
sys.path.insert(0, str(Path(__file__).parent))
import chatgpt as route, run, tree
SETTLE = float(os.environ.get("SETTLE", 13))  # blocking threads end after 10 s

class Upstream(route.Upstream):
    """Leaves out developer items, which a mode change adds to a resumed thread."""
    def check(self, headers, body):
        role = lambda i: (i.get("role") if isinstance(i, dict) else i[0]) == "developer"
        body["input"] = [body["input"][0], *(i for i in body["input"][1:] if not role(i))]
        self.history = [i for i in self.history if not role(i)]
        return super().check(headers, body)

def rollup(pid):
    out = {}
    for line in open(f"/proc/{pid}/smaps_rollup"):
        k, *v = line.split()
        if k in ("Rss:", "Pss:", "Pss_Anon:", "Anonymous:"):
            out[k[:-1]] = int(v[0]) / 1024
    return out

def status(pid, key):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith(key + ":"):
            return int(line.split()[1])

class Peak(threading.Thread):
    def __init__(self, pid):
        super().__init__(daemon=True); self.pid, self.top, self.on = pid, 0, True
    def run(self):
        while self.on:
            try: self.top = max(self.top, status(self.pid, "RssAnon") or 0)
            except OSError: return
            time.sleep(0.004)

def big(work, rng, prose, n=150):
    for i in range(n):
        name = f"src/deep{i % 12}/file_{i}.rs"
        work.files[name] = prose(rng.choice([4000, 12000, 30000, 80000]))
        path = work.folder / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(work.files[name])
    work.names = [name for name in work.files if "/deep" in name]

def turn(work, rng):
    w = [name for name in work.names if len(work.files[name]) >= 30000]
    grep = lambda **a: ("grep", a, [])
    return [
        [grep(pattern=r"let \w+ = queue", context=5), grep(pattern="panic", literal=True, limit=2000)],
        [("read", {"path": rng.choice(w)}, []) for _ in range(3)],
        [("bash", {"command": "cat src/deep*/*.rs | head -c 3000000"}, [])],
        [grep(pattern=r"zz[a-z]+\d{9}zz")],
        [grep(pattern=r"INDEX_\d+", ignoreCase=True, context=2, limit=400), ("find", {"pattern": "**/*.rs"}, [])],
        [work.write()], [work.edit()],
        [("bash", {"command": "seq 1 40000"}, [])],
    ]

def ROUNDS(work, rng):
    kinds = [(work.read, 4000), (work.read, 12000), (work.read, 22000), (work.grep,), (work.write,), (work.edit,), *[(work.bash,)] * 4]
    return [[call(*size)] for call, *size in [*kinds, *reversed(kinds)]]

def main(binary, scenario, seed):
    sys.setswitchinterval(0.0002)
    version = os.popen(f"{binary} --version").read().split()[1]
    scratch = Path(tempfile.mkdtemp(prefix="cielr-alloc-", dir="/dev/shm"))
    acp = None
    try:
        rng = random.Random(seed); prose = run.prose(rng)
        for f in "home", "user", "work": (scratch / f).mkdir()
        binary = shutil.copy(binary, scratch / "cielr")
        route.sign_in(scratch / "home", version)
        work = run.Workspace(scratch / "work", rng, prose)
        if scenario != 'rounds': big(work, rng, prose)
        session, upstream = None, Upstream()
        if scenario == "long":
            session, items, front = route.thread_150k(scratch / "home", work.folder, rng, prose)
            upstream = Upstream(items, front)
        before = resource.getrusage(resource.RUSAGE_CHILDREN)
        acp = run.Acp(binary, scratch, upstream); pid = acp.process.pid
        peak = Peak(pid); peak.start()
        n = {"initialize_ms": acp.initialize()}
        if session: n["resume_ms"] = run.resume(acp, session, work)
        else: session = acp.call("session/new", {"cwd": str(work.folder), "mcpServers": []})[2]["sessionId"]
        turns = {"empty": 0, "greps": 1, "long": 1, "many": 8, "rounds": 1}[scenario]
        if turns: acp.call("session/set_config_option", {"sessionId": session, "configId": "mode", "value": "full"})
        after = []
        for t in range(turns):
            answers = [*((calls, []) for calls in (ROUNDS(work, rng) if scenario == "rounds" else turn(work, rng))), ([], [prose(40) for _ in range(40)])]
            count = len(upstream.requests)
            sent = run.say(acp, session, upstream, work, prose(300), answers)
            after.append(rollup(pid)["Anonymous"])
            if t == 0:
                n["first_request_ms"] = (upstream.requests[count][0] - sent) * 1000
                n["turn_s"] = time.time() - sent
        if after: n["anon_right_after"] = after[-1]; n["anon_series"] = after
        time.sleep(SETTLE)
        samples = [(time.sleep(0.3), rollup(pid))[1] for _ in range(4)]
        for key in samples[0]: n["idle_" + key] = median(s[key] for s in samples)
        n["idle_binary_pss"] = n["idle_Pss"] - n["idle_Pss_Anon"]
        n["threads"] = status(pid, "Threads")
        n["peak_rss"] = status(pid, "VmHWM") / 1024
        peak.on = False; peak.join(); n["peak_anon"] = peak.top / 1024
        n["minflt"] = int(open(f"/proc/{pid}/stat").read().rsplit(")")[1].split()[7])
        acp.end()
        u = resource.getrusage(resource.RUSAGE_CHILDREN)
        n["cpu_ms"] = (u.ru_utime + u.ru_stime - before.ru_utime - before.ru_stime) * 1000
        n["cpu_sys_ms"] = (u.ru_stime - before.ru_stime) * 1000
        return n
    finally:
        if acp and acp.process.poll() is None: acp.process.kill()
        shutil.rmtree(scratch)

print(json.dumps(main(os.path.abspath(sys.argv[1]), sys.argv[2], sys.argv[3])))
