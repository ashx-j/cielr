"""Measures cielr.exe on a Windows PC that somebody uses. Needs no administrator and changes nothing outside of PC_ROOT.

  pc.py parts <label>=<exe>,... <out.jsonl> [--only connect,start,short,plain,turn,long,fleet] [--rounds 5]
  pc.py tools <label>=<exe>,... <out.jsonl> --folder <repository> [--tools read,ls] [--counts 1,4] [--rounds 15]
  pc.py disk <out.jsonl> [--exe <exe>]     a sync, a new file and a started program, with and without the virus scanner's first look
  pc.py table <out.jsonl>...

The exes are `fake-endpoint` builds of checkouts that pcpatch.py changed. They ask Windows about the certificate and then take any for
localhost, so nothing goes into Windows' root store. PC_ROOT holds `certs` with s.pem and s.key for localhost. cielR talks over named pipes with buffers of 64 KiB, as Node gives its children.
`scanner` is the CPU of MsMpEng.exe in the same time, for all programs of the PC, so only its median over many rounds says something.
"""
import argparse, collections, ctypes, ctypes.wintypes as w, json, msvcrt, os, random, shutil, socket, statistics as st, struct, subprocess, sys, threading, time
from pathlib import Path
ROOT = Path(os.environ["PC_ROOT"]); os.environ.setdefault("RUNNER_TEMP", str(ROOT)); os.environ["WINLAB_ROOT"] = str(ROOT / f"play-{os.getpid()}")
sys.path.insert(0, str(Path(__file__).resolve().parent))
import winlab, lab
from winlab import k32, ntdll, named, measured, small, coding
winlab.certs = lab.certs = lambda: None; lab.CERTS = winlab.CERTS = ROOT / "certs"; winlab.DIRECT = True
TOOLS = "read", "ls", "grep", "find", "write", "edit", "bash"
RUNNING = []

FAR = float(os.environ.get("PC_FAR", "0")) / 1e3  # How long the server waits with its certificate, as one far away does.

def scanner():
    """Cycles that Windows' virus scanner has used."""
    size = 1 << 21; buffer, need = ctypes.create_string_buffer(size), w.ULONG()
    if ntdll.NtQuerySystemInformation(5, buffer, size, ctypes.byref(need)): return 0
    data, at = buffer.raw, 0
    while True:
        step, = struct.unpack_from("<I", data, at); length, _, name = struct.unpack_from("<HHxxxxQ", data, at + 0x38)
        if length == 22 and ctypes.string_at(name, 22).decode("utf-16le") == "MsMpEng.exe": return struct.unpack_from("<Q", data, at + 0x18)[0]
        if not step: return 0
        at += step

class Model(winlab.Model):
    """The fake provider on localhost. Notes the clocks around the last bytes of an answer with calls and the first ones of the request after it."""
    window, x = None, None
    def __init__(self, *a):
        winlab.DIRECT = False; super().__init__(*a); winlab.DIRECT = True; self.windows, self.shakes, inner = [], [], self.ctx; model = self
        class Seen:
            """Notes when a client connected, when its first bytes came, and when it had checked the certificate."""
            def wrap_socket(_, c, server_side):
                at = {"connected": time.perf_counter()}; c.recv(1, socket.MSG_PEEK); at["hello"] = time.perf_counter(); time.sleep(FAR); model.shakes.append(at); done = inner.wrap_socket(c, server_side=True); at["checked"] = time.perf_counter(); return done
        self.ctx = Seen()
        self.sock6 = socket.create_server(("::1", self.port), family=socket.AF_INET6); threading.Thread(target=self.accept6, daemon=True).start()
    def accept6(self):
        while True:
            try: c, _ = self.sock6.accept()
            except OSError: return
            self.opened += 1; threading.Thread(target=self.serve, args=(c,), daemon=True).start()
    def joined(self, c):
        super().joined(c); usual = c.makefile
        def makefile(*a):
            f = usual(*a); line = f.readline
            class Reader:
                def __getattr__(_, name): return getattr(f, name)
                def readline(_, *b):
                    got = line(*b)
                    if got.startswith(b"POST"): self.first = time.perf_counter()
                    return got
            return Reader()
        c.makefile = makefile
    def answer(self, c, items):
        if self.window: self.window["first"] = self.first; time.sleep(.004); self.window |= self.x.since(self.window.pop("before")) | {"scanner": scanner() - self.window["scanner"]}; self.windows.append(self.window); self.window = None
        if not self.x or not any("call" in i for i in items): return super().answer(c, items)
        *most, last = [lab.frame(e) for e in lab.events(items, len(self.reqs))]
        for e in most: c.sendall(e)
        time.sleep(.01); seen = {"scanner": scanner(), "before": self.x.look()}; seen["last"] = time.perf_counter(); self.window = seen; c.sendall(last); self.ends.append(time.perf_counter())
winlab.Model = Model

class Lab(winlab.Lab):
    folder = None
    def env(self):
        """Without CIELR_BASH_PATH, so cielR finds Git's bash as on any PC."""
        return {k: v for k, v in super().env().items() if k != "CIELR_BASH_PATH"} | {"CIELR_TEST_RESPONSES_URL": f"https://localhost:{self.model.port}/v1/responses"}
    def start(self, args=("acp", "--route", "chatgpt")): x = Acp(self, [str(self.bin), *args], self.env()); RUNNING.append(x); return x
    def close(self): stop(self); self.model.sock.close(); self.model.sock6.close(); winlab.clear(self.dir)

def stop(l):
    """Ends the processes this script started, and no other of the same name."""
    for x in RUNNING:
        if x.p.poll() is None: subprocess.run(["taskkill", "/f", "/t", "/pid", str(x.pid)], capture_output=True)
    RUNNING.clear()
winlab.stop = stop

k32.CreateNamedPipeW.restype = k32.CreateFileW.restype = w.HANDLE
k32.CreateFileW.argtypes = [w.LPCWSTR, w.DWORD, w.DWORD, ctypes.c_void_p, w.DWORD, w.DWORD, w.HANDLE]
def pipe(ours_write):
    """A named pipe as libuv makes it: buffers of 64 KiB. Returns our end and the child's as files."""
    pipe.n += 1; name = rf"\\.\pipe\cielr-pc-{os.getpid()}-{pipe.n}"
    a = k32.CreateNamedPipeW(name, 2 if ours_write else 1, 0, 1, 65536, 65536, 0, None); b = k32.CreateFileW(name, 0x80000000 if ours_write else 0x40000000, 0, None, 3, 0, None)
    winlab.ok(a not in (None, w.HANDLE(-1).value) and b not in (None, w.HANDLE(-1).value))
    return os.fdopen(msvcrt.open_osfhandle(a, 0 if ours_write else os.O_RDONLY), "wb" if ours_write else "rb"), os.fdopen(msvcrt.open_osfhandle(b, os.O_RDONLY if ours_write else 0), "rb" if ours_write else "wb", 0)
pipe.n = 0

class Acp(winlab.Acp):
    def __init__(self, l, cmd, env):
        self.lab, self.id, self.ups, self.lines = l, 0, [], []; (to, stdin), (back, stdout) = pipe(True), pipe(False)
        self.t0 = time.perf_counter()
        self.p = subprocess.Popen(cmd, env=env, cwd=l.folder or l.dir / "work", stdin=stdin, stdout=stdout, stderr=open(l.dir / "err", "ab"), creationflags=0x08000000 | 0x200)
        stdin.close(); stdout.close(); self.p.stdin, self.p.stdout = to, back; self.pid, self.h = self.p.pid, int(self.p._handle)
        self.ready = self.call("initialize", {"protocolVersion": 1, **lab.NAMED, "clientCapabilities": {}})[1] - self.t0
    def call(self, method, params):
        if "cwd" in params and self.lab.folder: params = {**params, "cwd": str(self.lab.folder)}
        return super().call(method, params)

# ------------------------------------------------------------------------------------------------ the parts

def plain(l):
    """Turns without tools on an open connection."""
    x = l.open(); x.turn([[{"text": "warm"}]]); rs = []
    for _ in range(15):
        (s, r, e), used = measured(x, lambda: x.turn([[{"text": l.text(600)}]])); rs.append(used | {"to request ms": (r - s) * 1e3, "after the answer ms": (e - l.model.ends[-1]) * 1e3})
    x.end(); return named("plain turn", {k: st.median(r[k] for r in rs) for k in ("to request ms", "after the answer ms", "cpu ms", "switches")})

def short(l):
    """A resume of a thread with 1 small turn."""
    b = l.open(); b.turn(small(l)); b.end(); rs = []
    for _ in range(6):
        x = l.start(); c = x.look(); s, at = x.resume(b.sid); _, r, e = x.turn(small(l)); used = x.since(c)
        rs.append({"ms": (at - s) * 1e3, "to first request ms": (r - s) * 1e3, "start to first request ms": (r - x.t0) * 1e3, "cpu ms": used["cpu ms"]}); x.end()
    return named("short resume", {k: st.median(r[k] for r in rs) for k in rs[0]})

def connect(l):
    """The steps from a prompt to the first request of a new process, and to that of a second process."""
    rs = []
    for _ in range(12):
        x = l.start(); x.new(); l.model.shakes.clear(); s, r, e = x.turn([[{"text": "ok"}]]); at = l.model.shakes[0]; x.end()
        rs.append({"prompt to connected ms": (at["connected"] - s) * 1e3, "connected to hello ms": (at["hello"] - at["connected"]) * 1e3, "hello to certificate checked ms": (at["checked"] - at["hello"]) * 1e3, "checked to request ms": (r - at["checked"]) * 1e3})
    return named("connect", {k: st.median(r[k] for r in rs) for k in rs[0]})

PARTS = {"connect": connect, "start": winlab.start, "short": short, "plain": plain, "turn": winlab.turn, "long": winlab.long, "fleet": winlab.fleet}

def parts(a):
    binaries = [b.split("=", 1) for b in a.binaries.split(",")]
    for r in range(a.rounds):
        order = binaries[r % len(binaries):] + binaries[:r % len(binaries)]
        for label, exe in order[::-1] if r % 2 else order:
            l = Lab(exe, a.seed + r, pin=False)
            for part in a.only.split(","):
                l.rng = random.Random(f"{a.seed + r} {part}"); before = scanner()
                try: result = PARTS[part](l); result[f"{part}: scanner cpu ms"] = (scanner() - before) / winlab.RATE
                except (Exception, SystemExit) as e: result = f"{type(e).__name__}: {e}"[:900]; print("FAILED", label, r, part, result, flush=True); stop(l)
                with open(a.out, "a") as f: f.write(json.dumps({"kind": "part", "label": label, "round": r, "part": part, "result": result}) + "\n")
            l.close()

# ------------------------------------------------------------------------------------------------ the tools

class Calls:
    """The arguments of each call. No 2 rounds of a play name the same file, and every binary gets the same ones."""
    def __init__(self, folder):
        self.folder, self.n, found = folder, 0, []
        for at, folders, files in os.walk(folder):
            folders[:] = [f for f in folders if f not in (".git", "target")]
            found += [Path(at, f) for f in files if f.endswith((".rs", ".js", ".ts", ".md")) and 3000 < Path(at, f).stat().st_size < 40000]
        self.files = sorted(map(str, found)); random.Random(1).shuffle(self.files)
    def make(self, tool, mark):
        self.n += 1; f = self.files[self.n % len(self.files)]
        if tool in ("read", "ls"): Path(f).read_bytes(); [e.stat() for e in os.scandir(Path(f).parent)]
        if tool == "read": args = {"path": f}
        elif tool == "ls": args = {"path": str(Path(f).parent)}
        elif tool == "grep": args = {"pattern": f"nothing_has_this_{self.n}", "literal": True}
        elif tool == "find": args = {"pattern": f"nothing_{self.n}*.xyz"}
        elif tool == "bash": args = {"command": "true"}
        else:
            p = self.folder / f"pc-play-{mark}-{self.n}.txt"
            if tool == "write": args = {"path": str(p), "content": "one line of text in a new file\n" * 160}
            else: p.write_text("".join(f"line {i} of a file that gets an edit\n" for i in range(300))); p.read_bytes(); args = {"path": str(p), "edits": [{"oldText": "line 150 of", "newText": "row 150 of"}]}
        return {"call": tool, "args": args}
    def clean(self): [p.unlink() for p in self.folder.glob("pc-play-*")]

def tools(a):
    folder = Path(a.folder).resolve(); calls = Calls(folder); binaries = [b.split("=", 1) for b in a.binaries.split(",")]
    for tool in a.tools.split(","):
        for count in map(int, a.counts.split(",")):
            played = []
            for label, exe in binaries:
                l = Lab(exe, "tools", name=f"tools-{label}", pin=False); l.folder = folder; x = l.open(); x.turn([[{"text": "ok"}]], text="hello"); l.model.x = x; played.append((label, l, x))
            def once(round, label, l, x):
                calls.n = round * count; script = [[calls.make(tool, label) for _ in range(count)], [{"text": "ok"}]]; x.turn(script, text="go"); l.model.windows[-1]["round"] = round
                if any((u.get("params", {}).get("update") or {}).get("status") == "failed" for _, u in x.ups): print("FAILED", label, tool, [u for _, u in x.ups if "failed" in json.dumps(u)][:1], flush=True)
                x.ups.clear()
            for p in played: once(0, *p); p[1].model.windows.clear()
            for r in range(1, a.rounds + 1):
                order = played[r % len(played):] + played[:r % len(played)]
                for p in order[::-1] if r % 2 else order: once(r, *p)
            for label, l, x in played:
                keep = [{"ms": (v["first"] - v["last"]) * 1e3, "scanner cpu ms": v["scanner"] / winlab.RATE} | {k: v[k] for k in v if k not in ("scanner", "first", "last")} for v in l.model.windows]
                with open(a.out, "a") as f: f.write(json.dumps({"kind": "tool", "label": label, "folder": folder.name, "tool": tool, "count": count, "windows": keep}) + "\n")
                l.model.x = None; x.end(); l.close()
            calls.clean(); print(tool, count, "played", flush=True)

# ------------------------------------------------------------------------------------------------ the disk

def disk(a):
    """Each number is the median of its tries in us, with the middle half."""
    at = ROOT / f"disk-{os.getpid()}"; at.mkdir(); out = {}; clock = time.perf_counter
    def tries(name, n, act, ready=lambda i: None):
        got, before = [], scanner()
        for i in range(n):
            thing = ready(i); t = clock(); act(i, thing); got.append((clock() - t) * 1e6)
        got.sort(); out[name] = {"us": st.median(got), "from": got[n // 4], "to": got[-1 - n // 4], "scanner cpu us": (scanner() - before) / winlab.RATE * 1e3 / n}
    for size in 300, 4096, 65536:
        f = open(at / f"log-{size}", "ab", 0); line = b"x" * (size - 1) + b"\n"
        tries(f"append {size} bytes", 200, lambda i, _: f.write(line)); tries(f"append {size} bytes and sync", 200, lambda i, _: (f.write(line), os.fsync(f.fileno()))); f.close()
    text = os.urandom(2500).hex().encode()
    def new(i, _): open(at / f"new-{i}.txt", "wb", 0).close()
    def write(i, _):
        with open(at / f"full-{i}.txt", "wb", 0) as f: f.write(text + str(i).encode())
    def safe(i, _):
        with open(at / f"t-{i}", "wb", 0) as f: f.write(text + str(i).encode()); os.fsync(f.fileno())
        os.replace(at / f"t-{i}", at / f"safe-{i}.txt")
    def read(i, _): open(at / f"full-{i}.txt", "rb", 0).read()
    tries("make an empty file", 200, new); tries("make a file of 5 KB", 200, write); tries("read it the first time", 200, read); tries("read it again", 200, read); tries("make a file of 5 KB, sync and rename it", 100, safe)
    run = lambda exe, *args: subprocess.run([str(exe), *args], capture_output=True, creationflags=0x08000000)
    if a.exe:
        data = Path(a.exe).read_bytes()
        def copy(i): p = at / f"copy-{i}.exe"; p.write_bytes(data + os.urandom(16)); return p
        tries("start a program that is new on the disk", 15, lambda i, p: run(p, "--version"), copy); tries("start the same ones again", 15, lambda i, p: run(at / f"copy-{i}.exe", "--version")); 
    tries("start Git's bash with `true`", 40, lambda i, _: run(winlab.BASH, "-c", "true")); tries("start usr/bin/bash with `true`", 40, lambda i, _: run(winlab.GIT / "usr/bin/bash.exe", "-c", "true")); tries("start cmd with `exit`", 40, lambda i, _: run(os.environ["ComSpec"], "/c", "exit"))
    winlab.clear(at)
    with open(a.out, "a") as f: f.write(json.dumps({"kind": "disk", "result": out}) + "\n")
    for k, v in out.items(): print(f"| {k} | {v['us']:.0f} | {v['from']:.0f} to {v['to']:.0f} | {v['scanner cpu us']:.0f} |")

def table(a):
    parts, tools, labels = collections.defaultdict(lambda: collections.defaultdict(list)), {}, []
    for p in a.files:
        for d in map(json.loads, open(p)):
            if d["kind"] == "disk": continue
            if d["label"] not in labels: labels.append(d["label"])
            if d["kind"] == "part" and isinstance(d["result"], dict): [parts[k][d["label"]].append(v) for k, v in d["result"].items()]
            if d["kind"] == "tool": tools.setdefault((d["folder"], d["count"], d["tool"]), {}).setdefault(d["label"], []).extend(d["windows"])
    if parts: print(f"| | {' | '.join(labels)} |\n|{' --- |' * (len(labels) + 1)}")
    for k, v in parts.items(): print(f"| {k} | " + " | ".join(f"{st.median(v[n]):.2f} ({min(v[n]):.2f} to {max(v[n]):.2f})" if v[n] else "-" for n in labels) + " |")
    for folder, count in dict.fromkeys(k[:2] for k in tools):
        print(f"\n### `{folder}`, {count} call{'s' * (count > 1)}\n\n| Tool | Binary | Elapsed ms (middle half) | CPU ms | Switches | Page faults | Scanner's CPU ms |\n| --- | --- | --- | --- | --- | --- | --- |")
        for tool in TOOLS:
            for label in labels:
                if v := tools.get((folder, count, tool), {}).get(label):
                    ms = sorted(x["ms"] for x in v); mid = lambda k: st.median(x.get(k, 0) for x in v); n = len(ms); print(f"| {tool} | {label} | {st.median(ms):.2f} ({ms[n // 4]:.2f} to {ms[-1 - n // 4]:.2f}) | {mid('cpu ms'):.2f} | {mid('switches'):.0f} | {mid('faults'):.0f} | {mid('scanner cpu ms'):.2f} |")

if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter); s = p.add_subparsers(dest="what", required=True)
    q = s.add_parser("parts"); q.add_argument("binaries"); q.add_argument("out"); q.add_argument("--only", default=",".join(PARTS)); q.add_argument("--rounds", type=int, default=5); q.add_argument("--seed", type=int, default=1)
    q = s.add_parser("tools"); q.add_argument("binaries"); q.add_argument("out"); q.add_argument("--folder", required=True); q.add_argument("--tools", default=",".join(TOOLS)); q.add_argument("--counts", default="1,4"); q.add_argument("--rounds", type=int, default=15)
    q = s.add_parser("disk"); q.add_argument("out"); q.add_argument("--exe"); q = s.add_parser("table"); q.add_argument("files", nargs="+"); a = p.parse_args()
    sys.setswitchinterval(0.0002); threading.excepthook = lambda e: None if issubclass(e.exc_type, (OSError, ValueError, IndexError)) else threading.__excepthook__(e); sys.stdout.reconfigure(encoding="utf-8")
    if a.what != "table": winlab.RATE = winlab.cycles_per_ms()
    {"parts": parts, "tools": tools, "disk": disk, "table": table}[a.what](a)
