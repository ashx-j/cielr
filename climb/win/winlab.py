"""lab.py and the parts of limits.py for cielr.exe on Windows. Plays binaries in turns and writes 1 JSON line per part.

Usage: winlab.py <folder of exes> --out results.jsonl [--rounds 5] [--seed 1] [--only start,turn,...] [--nopin]
       winlab.py --serve <folder>   (internal: the paced server of `delay`, in a process of its own)

Needs a runner it may change: it puts a test CA into the machine's root store, because cielR asks Windows for the roots.
CPU is in ms and comes from the process's cycle counter, since Windows counts process times in ticks of 15.6 ms. `switches` are the
context switches of all threads, the nearest thing to wakeups. `private` is committed private memory, `own set` the private part
of the working set, `set` the whole working set. `user ms` and `kernel ms` are those ticks all the same, so only their sum over all rounds
says something: table.py prints the sums' shares.
"""
import argparse, base64, collections, ctypes, ctypes.wintypes as w, json, os, random, re, shutil, socket, ssl, statistics, struct, subprocess, sys, threading, time, uuid
from pathlib import Path

time.monotonic = time.perf_counter  # monotonic can tick in 15.6 ms steps here.
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import lab
from lab import W, coding, small

ROOT = Path(os.environ.get("WINLAB_ROOT", Path(os.environ["RUNNER_TEMP"]) / "winlab"))
CERTS = ROOT / "certs"
lab.CERTS = CERTS
GIT = Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "Git"
BASH = GIT / "bin/bash.exe"
CIELR_CPU, OTHER_CPUS = 1 << 3, 0b0111

# ------------------------------------------------------------------------------------------------ Windows

k32, ntdll = ctypes.WinDLL("kernel32", use_last_error=True), ctypes.WinDLL("ntdll")
for f, args in {"SetProcessAffinityMask": [w.HANDLE, ctypes.c_size_t], "QueryProcessCycleTime": [w.HANDLE, ctypes.POINTER(ctypes.c_ulonglong)],
                "K32GetProcessMemoryInfo": [w.HANDLE, ctypes.c_void_p, w.DWORD], "GetProcessHandleCount": [w.HANDLE, ctypes.POINTER(w.DWORD)],
                "GetProcessIoCounters": [w.HANDLE, ctypes.c_void_p], "QueryThreadCycleTime": [w.HANDLE, ctypes.POINTER(ctypes.c_ulonglong)],
                "GetProcessTimes": [w.HANDLE] + [ctypes.POINTER(ctypes.c_ulonglong)] * 4}.items():
    getattr(k32, f).argtypes = args; getattr(k32, f).restype = w.BOOL
k32.GetCurrentThread.restype = w.HANDLE; k32.GetCurrentProcess.restype = w.HANDLE
ntdll.NtResumeProcess.argtypes = [w.HANDLE]

def ok(done):
    if not done: raise ctypes.WinError(ctypes.get_last_error())

def cycles_per_ms():
    """The rate of the cycle counter, from a thread that runs all the time. The highest of some short tries lost the least."""
    def one():
        a, b = ctypes.c_ulonglong(), ctypes.c_ulonglong(); me = k32.GetCurrentThread()
        k32.QueryThreadCycleTime(me, a); t = time.perf_counter()
        while time.perf_counter() - t < 0.02: pass
        k32.QueryThreadCycleTime(me, b); return (b.value - a.value) / ((time.perf_counter() - t) * 1e3)
    return max(one() for _ in range(10))

class Memory(ctypes.Structure):  # PROCESS_MEMORY_COUNTERS_EX2
    _fields_ = [("cb", w.DWORD), ("faults", w.DWORD)] + [(n, ctypes.c_size_t) for n in ("peak_set", "set", "qpp", "qp", "qpnp", "qnp", "pagefile", "peak_private", "private", "own_set")] + [("shared_commit", ctypes.c_ulonglong)]

def memory(handle):
    m = Memory(); m.cb = ctypes.sizeof(m); ok(k32.K32GetProcessMemoryInfo(handle, ctypes.byref(m), m.cb)); return m

def processes():
    """Of every process its parent, handles and the context switches of its threads."""
    size = 1 << 20
    while True:
        buffer, need = ctypes.create_string_buffer(size), w.ULONG()
        if ntdll.NtQuerySystemInformation(5, buffer, size, ctypes.byref(need)) == 0: break
        size = need.value + (1 << 18)
    data, at, out = buffer.raw, 0, {}
    while True:
        step, threads = struct.unpack_from("<II", data, at); pid, parent = struct.unpack_from("<QQ", data, at + 0x50); handles, = struct.unpack_from("<I", data, at + 0x60)
        switched = {}
        for i in range(threads):
            t = at + 0x100 + 0x50 * i; switched[struct.unpack_from("<Q", data, t + 0x30)[0]] = struct.unpack_from("<I", data, t + 0x40)[0]
        out[pid] = {"parent": parent, "handles": handles, "threads": switched}
        if not step: return out
        at += step

def switches(before, after):
    """What the threads of a process switched between 2 looks. A thread that ended counts with what it had before, so not at all."""
    return sum((n - before.get(t, 0)) & 0xffffffff for t, n in after.items())

def times(handle):
    """The kernel's and the user's time of a process in ms, in ticks of 15.6."""
    a = [ctypes.c_ulonglong() for _ in range(4)]; ok(k32.GetProcessTimes(handle, *map(ctypes.byref, a))); return a[2].value / 1e4, a[3].value / 1e4

class Io(ctypes.Structure): _fields_ = [(n, ctypes.c_ulonglong) for n in ("reads", "writes", "others", "read", "written", "other")]

def forget_files():
    """Empties Windows' file cache: writes what is changed, then drops the standby list. Needs an administrator."""
    class Privileges(ctypes.Structure): _fields_ = [("count", w.DWORD), ("low", w.DWORD), ("high", w.LONG), ("attributes", w.DWORD)]
    a32 = ctypes.WinDLL("advapi32", use_last_error=True); token = w.HANDLE(); a32.OpenProcessToken.argtypes = [w.HANDLE, w.DWORD, ctypes.POINTER(w.HANDLE)]; ok(a32.OpenProcessToken(k32.GetCurrentProcess(), 0x28, token))
    for name in "SeProfileSingleProcessPrivilege", "SeIncreaseQuotaPrivilege":
        p = Privileges(1, 0, 0, 2); ok(a32.LookupPrivilegeValueW(None, name, ctypes.byref(p, 4))); ok(a32.AdjustTokenPrivileges(token, False, ctypes.byref(p), 0, None, None))
    # First the cache's own working set, which holds the pages of files that were just read or written.
    k32.SetSystemFileCacheSize.argtypes = [ctypes.c_size_t, ctypes.c_size_t, w.DWORD]; ok(k32.SetSystemFileCacheSize(ctypes.c_size_t(-1).value, ctypes.c_size_t(-1).value, 0))
    for command in 3, 4:  # flush the modified list, purge the standby list
        c = ctypes.c_int(command); status = ntdll.NtSetSystemInformation(80, ctypes.byref(c), 4)
        if status: raise OSError(f"NtSetSystemInformation {command}: {status & 0xffffffff:#x}")

# ------------------------------------------------------------------------------------------------ the lab

def openssl(*a):
    exe = next(p for p in (GIT / "mingw64/bin/openssl.exe", GIT / "usr/bin/openssl.exe") if p.exists())
    subprocess.run([str(exe), *a], cwd=CERTS, check=True, capture_output=True)

def certs():
    """A CA that this machine trusts from now on, and the providers' certificates."""
    if (CERTS / "s.pem").exists(): return
    CERTS.mkdir(parents=True, exist_ok=True)
    k = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    openssl("req", "-x509", *k, "-keyout", "ca.key", "-out", "ca.pem", "-days", "30", "-subj", "/CN=climb lab CA", "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign")
    openssl("req", *k, "-keyout", "s.key", "-out", "s.csr", "-subj", "/CN=api.openai.com")
    (CERTS / "ext").write_text("subjectAltName=DNS:api.openai.com,DNS:chatgpt.com,DNS:auth.openai.com\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
    openssl("x509", "-req", "-in", "s.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "s.pem", "-days", "30", "-extfile", "ext")
    subprocess.run(["certutil", "-addstore", "-f", "Root", str(CERTS / "ca.pem")], check=True, capture_output=True)

DIRECT = False  # No proxy: cielR looks the provider's name up and connects to it.
def be_the_provider():
    hosts = Path(os.environ["SystemRoot"]) / "System32/drivers/etc/hosts"; names = "api.openai.com", "auth.openai.com", "chatgpt.com"
    hosts.write_text(hosts.read_text() + "".join(f"\n127.0.0.1 {n}" for n in names) + "\n"); subprocess.run(["ipconfig", "/flushdns"], capture_output=True)
    for n in names: assert socket.gethostbyname(n) == "127.0.0.1", f"{n} is not this machine"

class Model(lab.Model):
    """lab.py's model. Its script may hold a function that makes an answer from the end of the request. `keep` gets every request."""
    def __init__(self, *a):
        super().__init__(*a)
        if DIRECT: self.sock.close(); self.sock = socket.create_server(("127.0.0.1", 443)); self.port = 443; threading.Thread(target=self.accept, daemon=True).start()
    keep, hold = None, None  # `hold` is (n, event): the next answer stops after n deltas until the event is set.
    def answer(self, c, items):
        if not self.hold: return super().answer(c, items)
        (n, go), self.hold = self.hold, None
        for ev in lab.events(items, len(self.reqs)):
            if ev["type"].endswith(".delta"):
                if n == 0: self.held.set(); go.wait(60)
                n -= 1
            c.sendall(lab.frame(ev))
        self.ends.append(time.monotonic())
    def pause(self, n): self.held = threading.Event(); go = threading.Event(); self.hold = n, go; return go
    def serve(self, c):
        try: self.serve_all(c)
        except (OSError, ValueError, ssl.SSLError): pass
    def serve_all(self, c):
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); head = b"\r\n\r\n" if DIRECT else b""
        while b"\r\n\r\n" not in head:
            d = c.recv(4096)
            if not d: return
            head += d
        if not DIRECT: c.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
        try: c = self.ctx.wrap_socket(c, server_side=True)
        except OSError as e: self.failed = repr(e); return
        self.joined(c); f = c.makefile("rb", 1 << 16)
        while True:
            line = f.readline()
            if not line: return
            headers, h = [], {}
            while (l := f.readline().strip()): headers.append(l.decode()); k, _, v = l.decode().partition(":"); h[k.lower()] = v.strip()
            if line.startswith(b"HEAD"): c.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"); continue
            if "content-length" in h: body = f.read(int(h["content-length"]))
            else:
                parts = []
                while (n := int(f.readline().split(b";")[0], 16)): parts.append(f.read(n)); f.readline()
                f.readline(); body = b"".join(parts)
            self.reqs.append((time.monotonic(), len(body), body[-2000:]))
            if self.keep is not None: self.keep.append((line.decode(), headers, body))
            items = self.script.pop(0)
            if callable(items): items = items(body[-4000:].decode(errors="replace"))
            c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            if self.think: time.sleep(self.think)
            self.answer(c, items); self.done = time.monotonic()

class Lab(lab.Lab):
    def __init__(self, binary, seed, name="play", pin=True):
        certs(); self.pin = pin
        self.dir = ROOT / name; clear(self.dir); (self.dir / "user/tmp").mkdir(parents=True); (self.dir / "work").mkdir()
        self.bin = self.dir / "cielr.exe"; shutil.copy(binary, self.bin)
        self.rng = random.Random(f"windows {seed}"); self.model = Model()
        ver = subprocess.run([self.bin, "--version"], capture_output=True, text=True).stdout.split()[1]
        home = self.dir / "home"; (home / "status").mkdir(parents=True)
        reg = {"id": 1, "client_id": "oaiapp_lab", "subject": "user-lab", "tokens": {"access_token": "t" * 900, "expires_at": int(time.time()) + 90000}, "scopes": ["chatgpt.tokens.use.direct"]}
        (home / "auth.json").write_text(json.dumps({"chatgpt": {"host_id": f"urn:uuid:{uuid.UUID(int=7)}", "current": 1, "registrations": [reg]}}))
        (home / "status/chatgpt.json").write_text(json.dumps({"format": 1, "version": ver, "route": "chatgpt", "builtAtMs": 0, "state": "ready", "claude": {"claudePath": None, "configDir": None}, "detail": "", "checkedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 3600)), "models": [{"id": lab.MODEL, "label": "A", "default": True, "contextWindow": 272000, "efforts": ["low", "medium", "high"], "defaultEffort": "medium", "images": True}]}))
        self.files = {}
        for n in range(80): self.files[f"src/{self.rng.choice(W)}_{n % 7}/{self.rng.choice(W)}_{n}.rs"] = self.code(self.rng.randrange(1500, 30000))
        self.files["src/big.rs"] = self.code(300_000); self.files["AGENTS.md"] = "# Rules\n" + self.code(1200)
        for p, t in self.files.items(): self.put(p, t)
    def put(self, path, text):
        p = self.dir / "work" / path; p.parent.mkdir(parents=True, exist_ok=True); p.write_bytes(text.encode() if isinstance(text, str) else text)
    def env(self):
        keep = {k: os.environ[k] for k in ("SystemRoot", "SystemDrive", "windir", "ComSpec", "PATHEXT", "ProgramFiles", "ProgramData", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE") if k in os.environ}
        user = self.dir / "user"; root = os.environ["SystemRoot"]
        return keep | {"USERPROFILE": str(user), "HOME": str(user), "APPDATA": str(user), "LOCALAPPDATA": str(user), "TEMP": str(user / "tmp"), "TMP": str(user / "tmp"), "CIELR_HOME": str(self.dir / "home"),
                       "CIELR_BASH_PATH": str(BASH), "PATH": f"{GIT}\\usr\\bin;{GIT}\\cmd;{root}\\System32;{root}"} | ({} if DIRECT else {"HTTPS_PROXY": f"http://127.0.0.1:{self.model.port}"})
    def start(self, args=("acp", "--route", "chatgpt")): return Acp(self, [str(self.bin), *args], self.env())
    def open(self): x = self.start(); x.new(); return x
    def close(self): self.model.sock.close(); clear(self.dir)

def clear(folder):
    for _ in range(100):
        shutil.rmtree(folder, ignore_errors=True)
        if not folder.exists(): return
        time.sleep(0.1)
    raise SystemExit(f"cannot remove {folder}")

class Acp(lab.Acp):
    def __init__(self, l, cmd, env):
        self.lab, self.id, self.ups, self.lines = l, 0, [], []
        self.t0 = time.monotonic()
        self.p = subprocess.Popen(cmd, env=env, cwd=l.dir / "work", stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(l.dir / "err", "ab"), creationflags=0x4 | 0x08000000 | 0x200)  # suspended, no window, a group of its own
        self.pid, self.h = self.p.pid, int(self.p._handle)
        if l.pin: ok(k32.SetProcessAffinityMask(self.h, CIELR_CPU))
        ntdll.NtResumeProcess(self.h)
        self.ready = self.call("initialize", {"protocolVersion": 1, **lab.NAMED, "clientCapabilities": {}})[1] - self.t0
    def cpu(self):
        n = ctypes.c_ulonglong(); ok(k32.QueryProcessCycleTime(self.h, ctypes.byref(n))); return n.value / RATE
    def memory(self): m = memory(self.h); return {"set MiB": m.set / 2**20, "own set MiB": m.own_set / 2**20, "private MiB": m.private / 2**20}
    def look(self):
        p = processes()[self.pid]; io = Io(); ok(k32.GetProcessIoCounters(self.h, ctypes.byref(io))); kernel, user = times(self.h)
        return {"kernel": kernel, "user": user, "cpu": self.cpu(), "threads": p["threads"], "handles": p["handles"], "reads": io.reads, "writes": io.writes, "others": io.others, "read": io.read, "faults": memory(self.h).faults}
    def since(self, a):
        b = self.look()
        return {"cpu ms": b["cpu"] - a["cpu"], "user ms": b["user"] - a["user"], "kernel ms": b["kernel"] - a["kernel"], "switches": switches(a["threads"], b["threads"]), "main thread switches": b["threads"][next(iter(b["threads"]))] - a["threads"].get(next(iter(b["threads"])), 0), "read calls": b["reads"] - a["reads"], "write calls": b["writes"] - a["writes"], "other calls": b["others"] - a["others"], "read MB": (b["read"] - a["read"]) / 1e6, "faults": b["faults"] - a["faults"]}
    def end(self, wait=20):
        c = self.cpu(); at = time.monotonic(); self.p.stdin.close()
        threading.Thread(target=self.p.stdout.read, daemon=True).start()
        self.p.wait(wait); self.left = (time.monotonic() - at) * 1e3; return c

def every_tool(l, size=5000):
    """A turn with every tool that does not wait for the user."""
    def task(name):
        def items(body):
            nonlocal id
            if found := re.search(r"Started background command ([\w-]+)", body): id = found[1]
            return [{"call": name, "args": {"taskId": id}}]
        return items
    id, path = None, f"src/new/{l.rng.getrandbits(30)}.rs"
    return [[{"think": l.text(150)}, l.grep(), {"call": "find", "args": {"pattern": "*.rs"}}, {"call": "ls", "args": {"path": "src"}}], [l.read(), l.read()],
            [{"call": "todo_write", "args": {"todos": [{"content": "Look", "status": "in_progress"}]}}], [l.edit()], [{"call": "write", "args": {"path": path, "content": l.code(size)}}],
            [l.bash("echo out; sleep 0.05; wc -c src/big.rs")], [{"call": "bash", "args": {"command": "echo begun; exec sleep 300", "background": True}}], task("bash_output"), task("bash_stop"), [{"text": l.text(600)}]]

def named(prefix, values): return {f"{prefix}.{k}": v for k, v in values.items()}

def measured(x, act):
    a = x.look(); t = act(); return t, x.since(a)

# ------------------------------------------------------------------------------------------------ the parts

def start(l):
    rs = []
    for _ in range(8):
        x = l.start(); ready = x.memory(); x.new(); s, r, e = x.turn([[{"text": l.text(150)}]]); m = x.memory()
        rs.append({"ready ms": x.ready * 1e3, "first request ms": (r - x.t0) * 1e3, "prompt to request ms": (r - s) * 1e3, **m, **{f"ready {k}": v for k, v in ready.items()}, "cpu ms": x.end(), "exit ms": x.left})
        rs[-1]["kernel ms"], rs[-1]["user ms"] = times(x.h)
    return named("start", {k: (statistics.mean if k in ("kernel ms", "user ms") else statistics.median)(r[k] for r in rs) for k in rs[0]})

def turn(l):
    x = l.open(); time.sleep(.3); out = named("empty", x.memory() | {"handles": x.look()["handles"], "threads": len(x.look()["threads"])})
    (s, r, e), used = measured(x, lambda: x.turn(coding(l))); out |= named("turn", used | {"ms": (e - s) * 1e3, "to first request ms": (r - s) * 1e3}); time.sleep(.3)
    out |= named("after turn", x.memory())
    (s, r, e), used = measured(x, lambda: x.turn(every_tool(l))); out |= named("tools", used | {"ms": (e - s) * 1e3})
    time.sleep(.3); look = x.look(); out |= named("after tools", x.memory() | {"handles": look["handles"], "threads": len(look["threads"])})
    big = [[l.bash("seq 1 400000")], [{"text": "ok"}]]
    (s, r, e), used = measured(x, lambda: x.turn(big)); out |= named("output", {"ms": (e - s) * 1e3, "cpu ms": used["cpu ms"], "switches": used["switches"]}); x.end(); return out

def long(l):
    b = l.open(); t = time.monotonic(); _, used = measured(b, lambda: lab.build_long(l, b, 30)); n = len(l.model.reqs)
    out = named("build", {**used, "ms": (time.monotonic() - t) * 1e3, "request MB": sum(r[1] for r in l.model.reqs) / 1e6}); time.sleep(.3); out |= named("built", b.memory()); b.end()
    whole = l.dir / "whole"; shutil.copytree(l.dir / "home", whole)
    rs = []
    for i in range(3):
        shutil.rmtree(l.dir / "home"); shutil.copytree(whole, l.dir / "home")
        x = l.start(); c = x.look(); s, at = x.resume(b.sid); _, r, e = x.turn(small(l)); used = x.since(c)
        rs.append({"ms": (at - s) * 1e3, "to first request ms": (r - s) * 1e3, "start to first request ms": (r - x.t0) * 1e3, "turn end ms": (e - s) * 1e3, **used})
        if i < 2: x.end()
    out |= named("resume", {k: (statistics.mean if k in ("kernel ms", "user ms") else statistics.median)(r[k] for r in rs) for k in rs[0]})
    x.turn(small(l)); time.sleep(.3); out |= named("loaded", x.memory() | {"handles": x.look()["handles"]})
    (s, r, e), used = measured(x, lambda: x.turn(coding(l))); out |= named("long turn", used | {"ms": (e - s) * 1e3, "to first request ms": (r - s) * 1e3}); time.sleep(.3); out |= named("after long turn", x.memory())
    x.end(); out["long exit ms"] = x.left; l.long = b.sid; return out

def stream(l):
    x = l.open(); x.turn([[{"text": "warm"}]]); l.model.piece = 0.004; n = len(x.ups); _, used = measured(x, lambda: x.turn([[{"text": l.text(6000)}]])); n = len(x.ups) - n
    w1 = l.write(); _, args = measured(x, lambda: x.turn([[w1], [{"text": "ok"}]])); k = len(lab.cut(json.dumps(w1["args"]))); l.model.piece = 0; x.end()
    return named("stream", {"user ms": used["user ms"], "kernel ms": used["kernel ms"], "cpu us/piece": used["cpu ms"] * 1e3 / n, "switches/piece": used["switches"] / n, "args cpu us/piece": args["cpu ms"] * 1e3 / k, "args switches/piece": args["switches"] / k})

class Paced(lab.Model):
    """A server in a process of its own that sends 1 text in pieces at planned times, and notes when each left."""
    PATTERNS = {"pace": (500, 1, 0.004), "burst": (30, 25, 0.1), "pause": (30, 4, 0.15)}  # Groups, pieces in each, seconds between.
    def __init__(self, folder): self.folder, self.pieces = folder, json.loads((folder / "pieces.json").read_text()); super().__init__(); self.script = [None]
    def answer(self, c, _):
        first, *_, last, done, completed = lab.events([{"text": "".join(self.pieces)}], 1)
        added = {"type": "response.output_item.added", "output_index": 0, "item_id": "i1_0", "item": {**done["item"], "content": []}}
        for ev in first, added: c.sendall(lab.frame(ev))
        frames, left, kinds, i = [lab.frame({**last, "delta": p}) for p in self.pieces], [], [], 0
        at = time.perf_counter() + 0.05
        for name, (groups, size, wait) in {"warm": (100, 1, 0.004), **self.PATTERNS}.items():
            for _ in range(groups):
                at += wait
                while (rest := at - time.perf_counter()) > 0: time.sleep(max(rest - 0.0006, 0))
                for n in range(size):
                    left.append(time.perf_counter()); c.sendall(frames[i]); i += 1; kinds.append(name if name != "pause" or n == 0 else "warm")
                    if name == "pause" and n < size - 1: time.sleep(0.004)
        time.sleep(0.05); (self.folder / "left.json").write_text(json.dumps([left, kinds]))
        for ev in done, completed: c.sendall(lab.frame(ev))

def serve(folder):
    lab.certs = lambda: None; k32.SetProcessAffinityMask(k32.GetCurrentProcess(), 0b0100); m = Paced(Path(folder)); print(m.port, flush=True); time.sleep(600)

def delay(l):
    pieces = [f"{l.rng.choice(W)[:5]} " for _ in range(100 + sum(n * k for n, k, _ in Paced.PATTERNS.values()))]; (l.dir / "pieces.json").write_text(json.dumps(pieces))
    server = subprocess.Popen([sys.executable, __file__, "--serve", str(l.dir)], stdout=subprocess.PIPE, text=True); usual = l.model
    k32.SetProcessAffinityMask(k32.GetCurrentProcess(), 0b0011)
    try:
        l.model = argparse.Namespace(port=int(server.stdout.readline()), reqs=[], script=[]); x = l.open(); time.sleep(.2); fd = x.p.stdout.fileno(); x.ask([]); got = []; end = re.compile(rb'"id":%d[,}]' % x.id)
        while not got or not end.search(got[-1][1][-4000:]):
            data = os.read(fd, 1 << 16); got.append((time.perf_counter(), data)); assert data, "cielR ended in the middle of the text"
        x.end(); left, kinds = json.loads((l.dir / "left.json").read_text())
    finally: server.kill(); server.wait(); l.model = usual; k32.SetProcessAffinityMask(k32.GetCurrentProcess(), OTHER_CPUS)
    shown, had, rest = [], 0, b""
    for at, data in got:
        *lines, rest = (rest + data).split(b"\n")
        for line in lines:
            u = json.loads(line).get("params", {}).get("update", {})
            if u.get("sessionUpdate") == "agent_message_chunk": had += len(u["content"]["text"]); shown.append((had, at))
    assert had == sum(map(len, pieces)), "the client did not get the whole text"
    delays, due, i = collections.defaultdict(list), 0, 0
    for piece, sent, kind in zip(pieces, left, kinds):
        due += len(piece)
        while shown[i][0] < due: i += 1
        delays[kind].append((shown[i][1] - sent) * 1e6)
    out = {}
    for kind in Paced.PATTERNS: d = sorted(delays[kind]); out |= {f"delay.{kind} p{p} us": d[min(len(d) - 1, len(d) * p // 100)] for p in (50, 95, 99)}
    return out

def peak(l):
    big = "src/big_huge.rs"; l.files[big] = l.code(4_000_000); l.put(big, l.files[big]); old = l.files[big].splitlines(True)[45_000]
    edit_huge = {"call": "edit", "args": {"path": big, "edits": [{"oldText": old, "newText": l.code(120)}]}}
    phases = {"start": lambda x: None, "coding": lambda x: (x.turn(coding(l)), x.turn(every_tool(l))), "output": lambda x: x.turn([[l.bash("seq 1 1500000")], [{"text": "ok"}]]),
              "file": lambda x: x.turn([[{"call": "read", "args": {"path": big, "offset": 9000, "limit": 900}}], [edit_huge], [{"text": "ok"}]]),
              "images": lambda x: x.turn(small(l), images=3), "resume": lambda x: (x.resume(l.long), x.turn(small(l))), "compact": lambda x: (x.resume(l.long), x.turn(small(l)), x.turn([[{"text": l.text(3000)}]], text="/compact"))}
    out = {}
    for name, play in phases.items():
        x = l.start(); name in ("resume", "compact") or x.new(); a = x.cpu(); play(x); time.sleep(.02); m = memory(x.h)
        out |= named(f"peak.{name}", {"set MiB": m.peak_set / 2**20, "private MiB": m.peak_private / 2**20, "cpu ms": x.cpu() - a}); x.end()
    l.files.pop(big); (l.dir / "work" / big).unlink(); return out

def leave(l):
    out, slowest, left = {}, 0, 0
    for case in "idle", "background", "stream", "command":
        times = []
        for _ in range(3):
            x = l.open()
            if case in ("idle", "background"): x.turn([[{"call": "bash", "args": {"command": "exec sleep 300", "background": True}} if case == "background" else l.read()], [{"text": "ok"}]]); time.sleep(.3)
            else:
                l.model.piece = 0.004; x.ask([[{"text": l.text(3000)}]] if case == "stream" else [[l.bash("sleep 300; echo")], [{"text": "ok"}]]); seen = b'"agent_message_chunk"' if case == "stream" else b'"in_progress"'
                while seen not in x.p.stdout.readline(): pass
                time.sleep(.2)
            x.end(); times.append(x.left); l.model.piece = 0
            left += sum(b"sleep 300" in c for c in commands())
        out[f"exit.{case} ms"] = statistics.median(times)
    return out | {"exit.left processes": left}

def commands():
    """The names of running sleeps, which only cielR's commands start."""
    out = subprocess.run(["tasklist", "/fi", "imagename eq sleep.exe", "/fo", "csv", "/nh"], capture_output=True).stdout
    return [b"sleep 300"] * out.lower().count(b"sleep.exe")

class Idler:
    def __init__(self, l, case):
        self.l, self.case, self.x = l, case, l.open() if case != "long" else l.start(); x = self.x
        if case == "turn": x.turn(coding(l)); x.turn(every_tool(l))
        if case == "long": x.resume(l.long); x.turn(small(l))
        # tokio's pool lets a thread go after 10 s without work. What is idle is what stays.
        time.sleep(1); self.a = x.look(); self.at = time.monotonic()
    def done(self, seconds):
        time.sleep(max(0, self.at + seconds - time.monotonic())); x = self.x; used = x.since(self.a); look = x.look(); gone = len(self.a["threads"].keys() - look["threads"].keys())
        out = {"switches": used["switches"] + gone, "cpu ms": used["cpu ms"], **x.memory(), "handles": look["handles"], "threads": len(look["threads"])}
        if self.case == "empty": x.turn(small(self.l))
        s, r, e = x.turn(small(self.l)); out |= {"then to request ms": (r - s) * 1e3}; x.end(); return named(f"idle.{self.case}", out)

def idle(l, seconds=60):
    out = {}
    for case in "empty", "turn", "long":  out[case] = Idler(l, case)
    return {k: v for i in out.values() for k, v in i.done(seconds).items()}

def paced(l):
    """A coding turn at a real model's pace."""
    x = l.open(); x.turn([[{"text": "warm"}]]); l.model.think, l.model.piece = 0.1, 0.004; script = coding(l)
    (s, r, e), used = measured(x, lambda: x.turn(script)); l.model.think = l.model.piece = 0; x.end(); return named("paced turn", used | {"ms": (e - s) * 1e3})

def cold(l):
    """A start, a resume and a turn whose files are not in memory."""
    new, old = [], []
    for _ in range(3):
        forget_files(); x = l.start(); x.new(); s, r, e = x.turn([[{"text": l.text(150)}]]); new.append({"ready ms": x.ready * 1e3, "first request ms": (r - x.t0) * 1e3}); x.end()
    home, whole = l.dir / "home", l.dir / "whole"
    for _ in range(3):
        shutil.rmtree(home); shutil.copytree(whole, home); forget_files(); x = l.start(); s, at = x.resume(l.long); _, r, e = x.turn(small(l)); one = {"ms": (at - s) * 1e3, "to first request ms": (r - s) * 1e3, "start to first request ms": (r - x.t0) * 1e3}
        forget_files(); (s, r, e), used = measured(x, lambda: x.turn(small(l))); old.append(one | {"then to first request ms": (r - s) * 1e3, "then turn ms": (e - s) * 1e3, "then switches": used["switches"]}); x.end()
    return named("cold start", {k: statistics.median(r[k] for r in new) for k in new[0]}) | named("cold resume", {k: statistics.median(r[k] for r in old) for k in old[0]})

def fleet(l):
    """5 threads that are open at once. Windows counts a shared page for each of them, `all` counts it once."""
    xs = []
    for _ in range(5): x = l.open(); x.turn([[l.read()], [l.bash()], [{"text": l.text(300)}]]); x.turn(small(l)); xs.append(x)
    time.sleep(.4); ms = [x.memory() for x in xs]; out = named("fleet each", {k: sum(m[k] for m in ms) / 5 for k in ms[0]})
    out["fleet all set MiB"] = sum(m["own set MiB"] for m in ms) + max(m["set MiB"] - m["own set MiB"] for m in ms); out["fleet cpu ms"] = sum([x.end() for x in xs]); return out

def cancel(x): x.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": x.sid}}).encode() + b"\n"); x.p.stdin.flush(); return time.monotonic()

def cancels(l):
    """The time from a cancel to the end of the turn, at 3 stages, and to the first request of the turn after it."""
    out = {}
    for case in "before the answer", "in the text", "in a command":
        times, after = [], []
        for _ in range(3):
            x = l.open(); x.turn(small(l)); go = None
            if case == "in a command": x.ask([[l.bash("echo begun; exec sleep 300")], [{"text": "ok"}]])
            else: go = l.model.pause(0 if case == "before the answer" else 40); x.ask([[{"text": l.text(3000)}]])
            if go: assert l.model.held.wait(20), "no request came"
            else:
                while b'"in_progress"' not in x.p.stdout.readline(): pass
            time.sleep(.2); at = cancel(x); a, r = x.wait(); assert r["stopReason"] == "cancelled", r; times.append((a - at) * 1e3)
            s, first, _ = x.turn(small(l)); after.append((first - s) * 1e3); time.sleep(.05); left = sum(1 for _ in commands()); x.end()
            if go: go.set()
        out |= {f"cancel.{case} ms": statistics.median(times), f"cancel.then to request {case} ms": statistics.median(after), f"cancel.{case}: left processes": left}
    return out

def slow(l):
    """A client that reads nothing while 24,000 characters stream, and one that reads 2 KiB every 5 ms: what cielR holds, and whether all arrives."""
    out = {}
    for case in "stopped", "slow":
        x = l.open(); x.turn(small(l)); text = l.text(24000); before = x.memory(); a = x.look(); s, first = x.ask([[{"text": text}]]); fd = x.p.stdout.fileno(); data, end = b"", re.compile(rb'"id":%d[,}]' % x.id)
        if case == "stopped":
            time.sleep(2.5); m = x.memory(); out |= {"slow client.stopped: private MiB more": m["private MiB"] - before["private MiB"], "slow client.stopped: own set MiB more": m["own set MiB"] - before["own set MiB"], "slow client.stopped: the model could send all": float(len(l.model.ends) > first)}
        at = time.monotonic()
        while not (data.endswith(b"\n") and end.search(data[-4000:])):
            if case == "slow": time.sleep(.005)
            d = os.read(fd, 2048 if case == "slow" else 1 << 16); assert d, "cielR ended"; data += d
        had = "".join(u["content"]["text"] for l_ in data.splitlines() if (u := json.loads(l_).get("params", {}).get("update", {})).get("sessionUpdate") == "agent_message_chunk")
        assert had == text, f"the client got {len(had)} of {len(text)} characters"
        used = x.since(a); m = memory(x.h); out |= {f"slow client.{case}: to the end ms": (time.monotonic() - at) * 1e3, f"slow client.{case}: cpu ms": used["cpu ms"], f"slow client.{case}: peak private MiB": m.peak_private / 2**20, f"slow client.{case}: lines": float(data.count(b"\n"))}
        x.turn(small(l)); time.sleep(.3); out[f"slow client.{case}: private MiB after"] = x.memory()["private MiB"]; x.end()
    # A cancel while the client reads nothing.
    x = l.open(); x.turn(small(l)); go = l.model.pause(3900); x.ask([[{"text": l.text(24000)}]]); time.sleep(1.5); at = cancel(x); time.sleep(.5); a, r = x.wait(); assert r["stopReason"] == "cancelled", r; go.set(); x.turn(small(l)); x.end()
    return out

PARTS = {"start": start, "turn": turn, "long": long, "stream": stream, "delay": delay, "peak": peak, "exit": leave, "idle": idle, "cold": cold, "paced": paced, "fleet": fleet, "cancel": cancels, "slow": slow}

def main():
    global RATE, DIRECT
    p = argparse.ArgumentParser(); p.add_argument("folder"); p.add_argument("--serve", action="store_true"); p.add_argument("--out", default="results.jsonl"); p.add_argument("--rounds", type=int, default=5)
    p.add_argument("--seed", type=int, default=1); p.add_argument("--only", default=""); p.add_argument("--nopin", action="store_true"); p.add_argument("--direct", action="store_true", help="no proxy, not for delay"); p.add_argument("--minutes", type=float, default=300)
    a = p.parse_args()
    if a.serve: return serve(a.folder)
    begun = time.monotonic(); DIRECT = a.direct
    if DIRECT: be_the_provider()
    lab.certs = certs; sys.setswitchinterval(0.0002); threading.excepthook = lambda e: None if issubclass(e.exc_type, (OSError, ValueError, IndexError)) else threading.__excepthook__(e)
    if not a.nopin: ok(k32.SetProcessAffinityMask(k32.GetCurrentProcess(), OTHER_CPUS))
    RATE = cycles_per_ms(); print("cycles per ms", RATE, flush=True)
    names = sorted((f.stem for f in Path(a.folder).glob("*.exe")), key=lambda n: (n != "main", n)); only = a.only.split(",") if a.only else list(PARTS)
    for r in range(a.rounds):
        if time.monotonic() - begun > a.minutes * 60: print("out of time"); break
        # Each round starts with another binary, so that none always has the same neighbour in time.
        order = names[r % len(names):] + names[:r % len(names)]; order = order[::-1] if r % 2 else order
        for name in order:
            at = time.monotonic(); l = Lab(Path(a.folder) / f"{name}.exe", a.seed + r, pin=not a.nopin)
            for part, run in PARTS.items():
                if part not in only and not (part == "long" and {"peak", "idle", "cold"} & set(only)): continue
                l.rng = random.Random(f"{a.seed + r} {part}")
                try: result = run(l)
                except (Exception, SystemExit) as e: result = f"{type(e).__name__}: {e} at line {e.__traceback__.tb_next and e.__traceback__.tb_next.tb_lineno}"[:900]; print("FAILED", name, r, part, result, flush=True); stop(l)
                with open(a.out, "a") as f: f.write(json.dumps({"binary": name, "round": a.seed + r, "part": part, "result": result}) + "\n")
            stop(l); l.close(); print(f"round {r + 1}: {name} in {time.monotonic() - at:.0f} s", flush=True)

def stop(l):
    """Ends what a failed part left running."""
    subprocess.run(["taskkill", "/f", "/im", "cielr.exe", "/t"], capture_output=True); subprocess.run(["taskkill", "/f", "/im", "sleep.exe"], capture_output=True); l.model.script = []; l.model.piece = 0

if __name__ == "__main__": main()
