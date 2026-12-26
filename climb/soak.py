"""Plays 2 cielr binaries for as long as a user keeps a thread open, and records what they hold at every idle point.

Usage: soak.py <scenario> main=<binary> new=<binary> [--seed N] [--turns N] [--out FILE] [--strace] [--kind K] [--limits MiB,...]
       soak.py table <FILE>...

  life    1 process of each through the same random days: results of all sizes, images, steering, cancels, failed and
          repeated requests, compactions, forks and thread changes, with an idle gap after every 10 turns. With `--heavy`, 3 of 8
          turns are a compaction, a fork or a resume.
  peak    small turns, 1 huge turn, idle time, small turns. `--kind` is images, text, edits or resume, `--leave` closes the thread
          after the peak. With `--strace` it counts memory calls of each turn, and its CPU numbers mean nothing.
  burst   the huge turns of `peak` again and again, each in a thread of its own, to time them.
  wide    turns of 8 calls that run at once, which is when cielR has the most threads that allocate. `--kind` is a name in WIDE,
          `--serial` asks for the same calls one by one, and `--perf` records a profile, which needs a build with symbols.
  cost    what a small turn costs with several histories, by thread. `climb/stacks.py` sums up what `--perf` recorded.
  pages   memory in huge pages, and the mappings it is in.
  deep    how deep the stacks of its threads get with the most nested input that it takes.
  huge    what each process of 1, 5 and 20 holds, `--turns` times, and what its huge pages are in.
  many    what each of 1, 5 and 20 open threads costs, with shared pages counted once.
  crowd   20 processes in 1 cgroup, 6 of them working, for each of the limits. Needs root.
  claude  the Claude route with the real Claude Code of CLAUDE, which reaches nothing but a fake Anthropic through a proxy.
  win     start, turns and a large turn on Windows, where the user's root store has to hold the lab's CA.
  certs   makes the certificates and prints the CA's path.

The binaries take turns, so each turn has the machine for itself, and nothing is pinned to a CPU. Every line of the output is
a JSON object. Memory is in MiB, CPU in ms.
"""
import argparse, base64, collections, ctypes, json, os, random, re, shutil, socket, ssl, statistics, struct, subprocess, sys, tempfile, threading, time, uuid
from pathlib import Path
import lab
from lab import W, coding, small

WINDOWS = os.name == "nt"
WINDOW = 272000
SUMMARY = b"You are a context summarization assistant"
IMAGE = re.compile(rb'data:image/[a-z]+;base64,[A-Za-z0-9+/=]*')
NOW = "retry-after-ms: 1\r\n"
MIB = 1 << 20

def certs():
    """As lab.certs, for Anthropic's names too."""
    lab.CERTS = d = Path(tempfile.gettempdir()) / "cielr-soak-certs"
    if (d / "bundle.pem").exists(): return
    d.mkdir(parents=True, exist_ok=True)
    def o(*a): subprocess.run(["openssl", *a], cwd=d, check=True, capture_output=True)
    k = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    (d / "ca.cnf").write_text("[req]\ndistinguished_name=n\nx509_extensions=v\nprompt=no\n[n]\nCN=climb lab CA\n[v]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign\nsubjectKeyIdentifier=hash\n")
    (d / "s.cnf").write_text("[req]\ndistinguished_name=n\nprompt=no\n[n]\nCN=api.openai.com\n")
    o("req", "-x509", *k, "-keyout", "ca.key", "-out", "ca.pem", "-days", "3650", "-config", "ca.cnf")
    o("req", *k, "-keyout", "s.key", "-out", "s.csr", "-config", "s.cnf")
    names = ["api.openai.com", "chatgpt.com", "auth.openai.com", "api.anthropic.com", "*.anthropic.com", "*.claude.com", "claude.ai", "*.claude.ai"]
    (d / "ext").write_text("subjectAltName=" + ",".join("DNS:" + n for n in names) + "\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nauthorityKeyIdentifier=keyid\n")
    o("x509", "-req", "-in", "s.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "s.pem", "-days", "825", "-extfile", "ext")
    system = Path("/etc/ssl/certs/ca-certificates.crt")
    (d / "bundle.pem").write_text((system.read_text() if system.exists() else "") + (d / "ca.pem").read_text())

def cut(t):
    """Pieces as the provider sends them, but for long texts, which would only make Python slow."""
    n = 6 if len(t) < 6000 else 60 if len(t) < 100_000 else 20_000
    return [t[i:i + n] for i in range(0, len(t), n)]
lab.cut = cut

class Model(lab.Model):
    """lab.Model with answers that fail. An entry of the script is a list of items, or a dict: `status` and `head` refuse the request,
    `items` with `break` ends the connection after that many events, and with `wait` it stops there until `go`."""
    def __init__(self):
        self.reached, self.go, self.sent, self.over = threading.Event(), threading.Event(), 0, 0
        super().__init__()
    def serve(self, c):
        try: self.answer(c)
        except (OSError, ValueError, ssl.SSLError): pass
        finally: c.close()
    def body(self, f, h):
        if "content-length" in h: return f.read(int(h["content-length"]))
        parts = []
        while (n := int(f.readline().split(b";")[0], 16)): parts.append(f.read(n)); f.readline()
        f.readline(); return b"".join(parts)
    def answer(self, c):
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); head = b""
        while b"\r\n\r\n" not in head:
            d = c.recv(4096)
            if not d: return
            head += d
        c.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
        c = self.ctx.wrap_socket(c, server_side=True); f = c.makefile("rb", 1 << 16)
        while (line := f.readline()):
            h = {}
            while (l := f.readline().strip()): k, _, v = l.decode().partition(":"); h[k.lower()] = v.strip()
            if not line.startswith(b"POST"): c.sendall(b"HTTP/1.1 404 No\r\ncontent-length: 0\r\n\r\n"); continue
            body = self.body(f, h); self.sent += len(body)
            if not self.reply(c, line, body): return
    def reply(self, c, line, body):
        images = IMAGE.findall(body); tokens = (len(body) - sum(map(len, images))) // 4 + 1500 * len(images)
        self.reqs.append((time.monotonic(), len(body), b""))
        if SUMMARY in body[:20000]: step = [{"text": "## Goal\n" + "The summary of it all. " * 200}]; self.over += 1
        else: step = self.script.pop(0) if self.script else [{"text": "Done."}]
        how = step if isinstance(step, dict) else {"items": step}
        if "status" in how:
            text = b'{"error":{"message":"Scripted."}}'
            c.sendall(f"HTTP/1.1 {how['status']} No\r\ncontent-type: application/json\r\n{how.get('head', '')}content-length: {len(text)}\r\n\r\n".encode() + text); return True
        c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
        for i, ev in enumerate(lab.events(how["items"], len(self.reqs))):
            if i == how.get("break"): c.close(); return False
            if i == how.get("wait"): self.reached.set(); self.go.wait(20)
            if ev["type"] == "response.completed": ev["response"]["usage"].update(input_tokens=tokens, total_tokens=tokens + 50); ev["response"]["usage"]["input_tokens_details"]["cached_tokens"] = tokens * 9 // 10
            d = f"event: {ev['type']}\ndata: {json.dumps(ev)}\n\n".encode(); m = b"%x\r\n%s\r\n" % (len(d), d)
            if ev["type"] == "response.completed": m += b"0\r\n\r\n"
            c.sendall(m)
        return True

class Anthropic(Model):
    """The same scripts in Anthropic's words, for Claude Code."""
    def reply(self, c, line, body):
        if b"/v1/messages" not in line or b"count_tokens" in line: c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}"); return True
        self.reqs.append((time.monotonic(), len(body), b"")); n = len(self.reqs)
        main = b"mcp__cielr__read" in body  # Claude Code asks a small model for titles
        step = self.script.pop(0) if self.script and main else [{"text": "Done."}]
        items = step["items"] if isinstance(step, dict) else step; evs = [{"type": "message_start", "message": {"id": f"msg_{n}", "type": "message", "role": "assistant", "model": "claude-opus-5-5", "content": [], "stop_reason": None, "usage": {"input_tokens": 10, "output_tokens": 1, "cache_read_input_tokens": 9000, "cache_creation_input_tokens": 5}}}]
        i = 0
        for it in items:
            if "think" in it: continue
            if "text" in it: start, name, text = {"type": "text", "text": ""}, "text", it["text"]
            else: start, name, text = {"type": "tool_use", "id": f"toolu_{n}_{i}", "name": "mcp__cielr__" + it["call"], "input": {}}, "partial_json", json.dumps(it["args"])
            evs.append({"type": "content_block_start", "index": i, "content_block": start})
            evs += [{"type": "content_block_delta", "index": i, "delta": {"type": "text_delta" if name == "text" else "input_json_delta", name: p}} for p in cut(text)]
            evs.append({"type": "content_block_stop", "index": i}); i += 1
        evs += [{"type": "message_delta", "delta": {"stop_reason": "tool_use" if any("call" in it for it in items) else "end_turn"}, "usage": {"output_tokens": 7}}, {"type": "message_stop"}]
        c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
        for ev in evs:
            d = f"event: {ev['type']}\ndata: {json.dumps(ev)}\n\n".encode(); c.sendall(b"%x\r\n%s\r\n" % (len(d), d))
        c.sendall(b"0\r\n\r\n"); return True

class World(lab.Lab):
    """A home, a project and a model for 1 process. Each world of a seed is the same."""
    def __init__(self, label, binary, a, root=None):
        certs(); self.label, self.a, self.big = label, a, 1
        self.dir = Path(tempfile.mkdtemp(prefix="soak-", dir=root or a.root or (None if WINDOWS else "/dev/shm"))); (self.dir / "user").mkdir(); (self.dir / "work").mkdir()
        self.bin = Path(binary).resolve(); self.rng = random.Random(a.seed); self.claude = a.scenario == "claude"
        self.model = Anthropic() if self.claude else Model(); self.home = self.dir / "home"; (self.home / "status").mkdir(parents=True)
        if self.claude:
            (self.dir / "claude").mkdir(); sign_in = {"claudeAiOauth": {"accessToken": "sk-ant-oat01-fake", "refreshToken": "sk-ant-ort01-fake", "expiresAt": int(time.time() + 21600) * 1000, "scopes": ["user:inference", "user:profile"], "subscriptionType": "max"}}
            (self.dir / "claude/.credentials.json").write_text(json.dumps(sign_in)); (self.dir / "claude/.credentials.json").chmod(0o600)
        else:
            ver = subprocess.run([self.bin, "--version"], capture_output=True, text=True).stdout.split()[1]
            reg = {"id": 1, "client_id": "oaiapp_lab", "subject": "user-lab", "tokens": {"access_token": "t" * 900, "expires_at": int(time.time()) + 90000}, "scopes": ["chatgpt.tokens.use.direct"]}
            (self.home / "auth.json").write_text(json.dumps({"chatgpt": {"host_id": f"urn:uuid:{uuid.uuid4()}", "current": 1, "registrations": [reg]}}))
            (self.home / "status/chatgpt.json").write_text(json.dumps({"format": 1, "version": ver, "route": "chatgpt", "builtAtMs": 0, "state": "ready", "claude": {"claudePath": None, "configDir": None}, "detail": "", "checkedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 3600)), "models": [{"id": lab.MODEL, "label": "A", "default": True, "contextWindow": WINDOW, "efforts": ["low", "medium", "high"], "defaultEffort": "medium", "images": True}]}))
            for p in ("auth.json", "status/chatgpt.json"): (self.home / p).chmod(0o600)
        self.files = {}
        for n in range(80): p = f"src/{self.rng.choice(W)}_{n % 7}/{self.rng.choice(W)}_{n}.rs"; self.files[p] = self.code(self.rng.randrange(1500, 30000))
        self.files["src/big.rs"] = self.code(300_000); self.files["AGENTS.md"] = "# Rules\n" + self.code(1200)
        for p, t in self.files.items(): f = self.dir / "work" / p; f.parent.mkdir(parents=True, exist_ok=True); f.write_text(t, newline="\n")
        for n in range(4): (self.dir / "work" / f"shot{n}.png").write_bytes(self.png(self.rng.randrange(60_000, 600_000)))
    def png(self, n): return b"\x89PNG\r\n\x1a\n" + self.rng.randbytes(n) + b"\0\0\0\0IEND\xaeB`\x82"
    def image(self, n): return {"type": "image", "mimeType": "image/png", "data": base64.b64encode(self.png(n)).decode()}
    def start(self, **more):
        env = {"HOME": str(self.dir / "user"), "CIELR_HOME": str(self.home), "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "HTTPS_PROXY": f"http://127.0.0.1:{self.model.port}", "SSL_CERT_FILE": str(lab.CERTS / "bundle.pem")}
        if WINDOWS: env = {**os.environ, **env, "PATH": os.environ["PATH"], "USERPROFILE": env["HOME"]}
        if self.claude: env.update(CIELR_CLAUDE_PATH=os.environ["CLAUDE"], CIELR_CLAUDE_CONFIG_DIR=str(self.dir / "claude"), NODE_EXTRA_CA_CERTS=str(lab.CERTS / "ca.pem"), TMPDIR=str(self.dir))
        return Agent(self, [str(self.bin), "acp", "--route", "claude" if self.claude else "chatgpt"], env, **more)
    def end(self): shutil.rmtree(self.dir, ignore_errors=True)

class Ended(Exception): pass

class Agent:
    """A client whose reader never waits, so that it can steer and cancel."""
    def __init__(self, world, cmd, env, before=None):
        self.w, self.id, self.answers, self.updates, self.started, self.news = world, 0, {}, 0, 0, threading.Condition()
        self.trace = str(world.dir / "strace") if world.a.strace else None
        if self.trace: cmd = ["strace", "-f", "--seccomp-bpf", "-ttt", "-e", "trace=madvise,mmap,munmap,mremap,brk,futex", "-e", "signal=none", "-o", self.trace, *cmd]
        self.err = world.dir / "err"; t = time.monotonic()
        ours, theirs = zip(socket.socketpair(), socket.socketpair()) if getattr(world.a, "socket", False) else ((), (subprocess.PIPE,) * 2)
        if getattr(world, "one", False): (a, b) = socket.socketpair(); ours, theirs = (a, a.dup()), (b, b.dup())  # 1 socket for both
        self.p = subprocess.Popen(cmd, env=env, cwd=world.dir / "work", stdin=theirs[0], stdout=theirs[1], stderr=open(self.err, "a"), preexec_fn=before)
        if ours: self.p.stdin, self.p.stdout = ours[0].makefile("wb"), ours[1].makefile("rb"); [s.close() for s in (*ours, *theirs)]
        self.pid = self.p.pid; self.closed = False; threading.Thread(target=self.read, daemon=True).start()
        self.call("initialize", {"protocolVersion": 1, **lab.NAMED, "clientCapabilities": {"session": {"notices": {}, "compaction": {}}}}); self.ready = (time.monotonic() - t) * 1e3
        if self.trace: self.pid = int(Path(f"/proc/{self.p.pid}/task/{self.p.pid}/children").read_text().split()[0])
    def read(self):
        for l in self.p.stdout:
            if b'"session/update"' in l[:80] or b'"method":"session/update"' in l:
                self.updates += 1
                if b'"in_progress"' in l:
                    with self.news: self.started += 1; self.news.notify_all()
                continue
            j = json.loads(l)
            with self.news:
                if "method" not in j: self.answers[j["id"]] = j; self.news.notify_all()
                elif "id" in j: print(f"cielr asks: {l[:300]}", file=sys.stderr); os._exit(3)
        with self.news: self.closed = True; self.news.notify_all()
    def send(self, *ms):
        try: self.p.stdin.write(b"".join(json.dumps({"jsonrpc": "2.0", **m}).encode() + b"\n" for m in ms)); self.p.stdin.flush()
        except OSError: raise Ended(self.why())
    def why(self):
        try: self.p.wait(2)
        except subprocess.TimeoutExpired: pass
        return f"exit {self.p.returncode}: {self.err.read_text()[-300:]}"
    def ask(self, method, params): self.id += 1; self.send({"id": self.id, "method": method, "params": params}); return self.id
    def wait(self, true, limit=300):
        with self.news:
            if not self.news.wait_for(lambda: true() or self.closed, limit): raise Ended("no answer")
            if not true(): raise Ended(self.why())
    def answer(self, no): self.wait(lambda: no in self.answers); return self.answers.pop(no)
    def call(self, method, params, fail=False):
        r = self.answer(self.ask(method, params))
        if "result" not in r and not fail: raise SystemExit(f"{method}: {json.dumps(r)[:500]}")
        return r.get("result")
    def cwd(self): return str(self.w.dir / "work")
    def new(self):
        self.sid = self.call("session/new", {"cwd": self.cwd(), "mcpServers": []})["sessionId"]; return self.full()
    def full(self): self.call("session/set_config_option", {"sessionId": self.sid, "configId": "mode", "value": "full"}); return self.sid
    def resume(self, sid): self.call("session/resume", {"sessionId": sid, "cwd": self.cwd(), "mcpServers": []}); self.sid = sid; self.full()
    def fork(self): self.sid = self.call("session/fork", {"sessionId": self.sid, "cwd": self.cwd(), "mcpServers": []})["sessionId"]; return self.full()
    def close(self, sid): self.call("session/close", {"sessionId": sid})
    def prompt(self, text, more=()):
        return self.ask("session/prompt", {"sessionId": self.sid, "prompt": [{"type": "text", "text": text}, *more], "_meta": {"cielr": {"request": {"from": "user", "text": text[:2000]}}}})
    def turn(self, script, text=None, more=()):
        m = self.w.model; m.script = list(script); r = self.answer(self.prompt(text or self.w.text(250), more)); m.script = []
        return r["result"]["stopReason"] if "result" in r else "error"
    def cancel(self): self.send({"method": "session/cancel", "params": {"sessionId": self.sid}})
    def end(self): self.p.stdin.close(); return self.p.wait(20)
    # What it costs.
    def cpu(self): return win_cpu(self.p) if WINDOWS else time.clock_gettime_ns(((~self.pid) << 3) | 2) / 1e6
    def faults(self): return int(Path(f"/proc/{self.pid}/stat").read_text().rpartition(")")[2].split()[7])
    def switches(self): return sum(int(re.search(r"^voluntary_ctxt_switches:\s+(\d+)", p.read_text(), re.M)[1]) for p in Path(f"/proc/{self.pid}/task").glob("*/status"))
    def left(self):
        """What it holds open."""
        fds = []
        for f in Path(f"/proc/{self.pid}/fd").iterdir():
            try: fds.append(os.readlink(f))
            except OSError: pass
        return {"files": len(fds), "sockets": sum(f.startswith("socket:") for f in fds), "logs": sum(".jsonl" in f for f in fds), "tasks": len(os.listdir(f"/proc/{self.pid}/task"))}
    def mem(self, heap=True):
        """`peak` is the most it held since the last call."""
        if WINDOWS: return win_mem(self.p)
        t = Path(f"/proc/{self.pid}/smaps_rollup").read_text(); g = lambda k: int(re.search(rf"^{k}:\s+(\d+)", t, re.M)[1]) / 1024
        out = {"rss": g("Rss"), "own": g("Private_Clean") + g("Private_Dirty"), "anon": g("Anonymous"), "peak": int(re.search(r"VmHWM:\s+(\d+)", Path(f"/proc/{self.pid}/status").read_text())[1]) / 1024}
        Path(f"/proc/{self.pid}/clear_refs").write_text("5")
        return {**out, **(heap_of(self.pid) if heap else {})}

def win_cpu(p):
    t = [ctypes.c_ulonglong() for _ in range(4)]; ctypes.windll.kernel32.GetProcessTimes(ctypes.c_void_p(int(p._handle)), *(ctypes.byref(x) for x in t)); return (t[2].value + t[3].value) / 1e4
def win_mem(p):
    buf = ctypes.create_string_buffer(80); struct.pack_into("I", buf, 0, 80)
    if not ctypes.windll.psapi.GetProcessMemoryInfo(ctypes.c_void_p(int(p._handle)), buf, 80): raise ctypes.WinError()
    v = struct.unpack_from("II9Q", buf); return {"rss": v[3] / MIB, "peak": v[2] / MIB, "own": v[10] / MIB, "peak_own": v[9] / MIB}

# The head of a chunk of src/heap.rs at a81e363, as rustc lays it out: 256 slabs of (free bits, used, next, previous), the first page of
# each page's slab, the free pages, the kept pages, the next chunk and the number of free pages.
HEAD, LAYOUTS = 4, [(0, 14336, 14592, 14624, 14664), (344, 80, 16, 48, 8)]  # SLABS, SLAB_OF, FREE, KEPT, COUNT, the 2nd since `Chunk` is repr(C)
def layout_of(d):
    """Where the fields of a chunk's head are. In the wrong layout the count of free pages does not fit, or all is zero."""
    count = lambda l: struct.unpack_from("Q", d, l[4])[0]
    return max((l for l in LAYOUTS if bits(d, l[2]).bit_count() == count(l)), key=lambda l: (count(l), any(d[l[1]:l[1] + 256])), default=LAYOUTS[0])
CLASSES = [(16, 1), (32, 1), (48, 1), (64, 1), (80, 1), (96, 1), (112, 1), (128, 1), (160, 1), (192, 1), (224, 1), (256, 1), (320, 1), (384, 1), (448, 1), (512, 1), (640, 1), (768, 1), (896, 2), (1024, 1), (1280, 1), (1536, 3), (2048, 1), (2560, 5), (3072, 3), (3584, 7)]
BY_COUNT = {pages * 4096 // size: (size, pages) for size, pages in CLASSES}
def bits(data, at): return int.from_bytes(data[at:at + 32], "little")
def heap_of(pid):
    """What the heap of the candidate knows: memory in use, memory it holds, and slabs that few blocks keep. Empty for main."""
    chunks = []
    text = Path(f"/proc/{pid}/smaps").read_text()
    for m in re.finditer(r"^([0-9a-f]+)-([0-9a-f]+) rw-p 00000000 00:00 0 *\n(?:\w+: .*\n)*?VmFlags:(.*)$", text, re.M):
        a, b = int(m[1], 16), int(m[2], 16)
        if " nh" in m[3]: chunks += range((a + MIB - 1) // MIB * MIB, b - MIB + 1, MIB)
    if not chunks: return {}
    out = collections.Counter(chunks=len(chunks)); used = room = slab_pages = runs = 0
    with open(f"/proc/{pid}/mem", "rb", 0) as f, open(f"/proc/{pid}/pagemap", "rb", 0) as g:
        for c in chunks:
            g.seek(c // 4096 * 8); pages = struct.unpack("256Q", g.read(2048))
            # A read of a page that the heap never touched would map it, and the next look would count it.
            d = b"".join(f.read(4096) if pages[p] >> 62 and f.seek(c + p * 4096) else bytes(4096) for p in range(HEAD)); SLABS, SLAB_OF, FREE, KEPT, COUNT = layout_of(d); free, kept = bits(d, FREE), bits(d, KEPT)
            here = sum(p >> 63 for p in pages); out["held"] += here; out["head"] += sum(p >> 63 for p in pages[:HEAD]); out["kept"] += kept.bit_count()
            if free.bit_count() != struct.unpack_from("Q", d, COUNT)[0]: raise SystemExit("the layout of the heap's chunks changed")
            page = HEAD
            while page < 256:
                if free >> page & 1: page += 1; continue
                slab = SLABS + page * 56; n, left = struct.unpack_from("Q", d, slab + 48)[0], bits(d, slab).bit_count()
                known = BY_COUNT.get(n + left)
                if d[SLAB_OF + page] == page and known and n and all(not free >> p & 1 and d[SLAB_OF + p] == page for p in range(page, page + known[1])):
                    size, count = known; used += n * size; room += (n + left) * size; slab_pages += count; out["slabs"] += 1
                    if n * 8 <= n + left: out["thin"] += 1; out["thin_pages"] += count
                    page += count
                else: runs += 1; page += 1  # a page of a block that has whole pages, or a slab's leftover number there
    return {"chunks": out["chunks"], "heap": out["held"] / 256, "head": out["head"] / 256, "kept": out["kept"] / 256, "slab": slab_pages / 256, "used": used / MIB, "runs": runs / 256, "slabs": out["slabs"], "thin": out["thin"], "thin_mib": out["thin_pages"] / 256}

# ------------------------------------------------------------------------------------------------- scenarios

out = None
def say(**line): print(json.dumps({k: round(v, 4) if isinstance(v, float) else v for k, v in line.items()}), file=out, flush=True)

def loud(l, n): return {"call": "bash", "args": {"command": f"seq 1 {n}"}}
def words(l, n): return "".join(l.code(min(n, 100_000)) for _ in range(max(1, n // 100_000)))

class Life:
    """The days of 1 process. All choices come from the world's seed."""
    def __init__(self, l): self.l, self.a, self.open, self.old = l, l.start(), [], []; self.open.append(self.a.new())
    def step(self, i):
        l, a, r = self.l, self.a, self.l.rng; pick = r.random(); m = l.model
        kinds = [("small", .30), ("coding", .11), ("loud", .09), ("search", .06), ("image", .03), ("shot", .03), ("paste", .03), ("essay", .05), ("steer", .06), ("cancel", .08), ("retry", .06), ("refused", .02), ("compact", .01), ("fork", .015), ("new", .015), ("resume", .02), ("switch", .02)]
        if l.a.heavy: kinds = [(k, {"small": .20, "compact": .125, "fork": .125, "resume": .125, "coding": .04, "loud": .03}.get(k, share * .62)) for k, share in kinds]
        for kind, share in kinds:
            pick -= share
            if pick < 0: break
        if kind == "small": got = a.turn(small(l))
        elif kind == "coding": got = a.turn(coding(l))
        elif kind == "loud": got = a.turn([[loud(l, r.randrange(20_000, 400_000))], [loud(l, 3000), l.read()], [{"text": l.text(400)}]])
        elif kind == "search": got = a.turn([[{"call": "grep", "args": {"pattern": r.choice(W), "limit": 2000}}, {"call": "find", "args": {"pattern": "*.rs"}}, {"call": "read", "args": {"path": "src/big.rs"}}, l.read(), l.read()], [{"text": l.text(900)}]])
        elif kind == "image": got = a.turn([[l.read()], [{"text": l.text(300)}]], more=[l.image(r.randrange(50_000, 900_000)) for _ in range(r.choice([1, 1, 2]))])
        elif kind == "shot": got = a.turn([[{"call": "read", "args": {"path": f"shot{r.randrange(4)}.png"}}], [{"text": l.text(300)}]])
        elif kind == "paste": got = a.turn(small(l), words(l, r.randrange(20_000, 250_000)))
        elif kind == "essay": got = a.turn([[{"think": l.text(3000)}, {"text": l.text(r.randrange(5000, 60_000))}]])
        elif kind in ("steer", "cancel"):
            stage = r.randrange(3); m.reached.clear(); m.go.clear(); more = [l.text(r.randrange(50, 4000)) for _ in range(r.randrange(1, 4))]; after = small(l)
            first = {"items": [{"think": l.text(300)}, {"text": l.text(900)}], "wait": [0, 40, 0][stage]}
            if stage == 2: first = [l.read(), {"call": "bash", "args": {"command": f"seq 1 20000; sleep {'0.2' if kind == 'steer' else '9'}"}}]
            m.script = [first, *after]; seen = a.started; no = a.prompt(l.text(200))
            if stage == 2: a.wait(lambda: a.started > seen + 1); time.sleep(.1)
            else: m.reached.wait(20)
            if kind == "steer": others = [a.prompt(t) for t in more]; time.sleep(.02); m.go.set(); [a.answer(n) for n in others]; got = a.answer(no); got = got.get("result", {}).get("stopReason", "error")
            else: a.cancel(); got = a.answer(no); got = got.get("result", {}).get("stopReason", "error"); m.go.set()
            m.script = []
        elif kind == "retry":
            bad = r.choice([{"status": 500, "head": NOW}, {"status": 429, "head": NOW}, {"status": 503, "head": NOW}, {"items": [{"text": l.text(900)}], "break": 0}])
            got = a.turn([bad] * r.randrange(1, 3) + small(l))
        elif kind == "refused": got = a.turn([[l.read()], {"status": 400}])
        elif kind == "compact": got = a.turn([], "/compact")
        elif kind == "switch": a.sid = r.choice(self.open); got = a.turn(small(l))
        elif kind == "resume":
            a.close(a.sid); self.open.remove(a.sid); self.old.append(a.sid); sid = r.choice(self.old); self.old.remove(sid); a.resume(sid); self.open.append(sid); got = a.turn(small(l))
        else:
            self.open.append(a.fork() if kind == "fork" else a.new()); got = a.turn(small(l))
            if len(self.open) > 3: sid = self.open.pop(0); a.close(sid); self.old.append(sid)
        return kind, got

def both(a, make): return [make(label, binary) for label, binary in a.binaries]

def life(a):
    ls = both(a, lambda label, b: Life(World(label, b, a))); end = time.monotonic() + a.minutes * 60; time.sleep(1)
    for l in ls: l.now = [l.a.cpu(), l.a.faults(), 0, 0]; l.kinds = collections.Counter()
    for i in range(1, a.turns + 1):
        for l in (ls if i % 2 else ls[::-1]):
            c, t = l.a.cpu(), time.monotonic(); kind, got = l.step(i); l.kinds[f"{kind} {got}"] += 1
            if a.each: say(at="turn", label=l.l.label, turn=i, kind=kind, got=got, cpu=l.a.cpu() - c, s=time.monotonic() - t)
        if i % 10 == 0:
            long = i % 200 == 0; time.sleep(10 if long else 1)
            for l in ls:
                x = l.a; now = [x.cpu(), x.faults(), l.l.model.sent, l.l.model.over]; was, l.now = l.now, now
                say(at="idle", label=l.l.label, turn=i, long=long, open=len(l.open), cpu=(now[0] - was[0]) / 10, faults=(now[1] - was[1]) / 10, sent=(now[2] - was[2]) / 1e6, compactions=now[3], **x.left(), **x.mem())
        if time.monotonic() > end: break
    for l in ls:  # the same threads in a new process, which has only what it needs
        say(at="kinds", label=l.l.label, **l.kinds); time.sleep(10); say(at="aged", label=l.l.label, turn=i, updates=l.a.updates, cpu=l.a.cpu(), **l.a.mem())
        for sid in l.open[:-1]: l.a.close(sid)
        l.a.sid = l.open[-1]; time.sleep(10); say(at="aged, 1 thread", label=l.l.label, turn=i, **l.a.mem())
        l.a.turn(small(l.l)); time.sleep(2); say(at="aged, 1 thread, 1 turn", label=l.l.label, turn=i, **l.a.mem()); say(at="exit", label=l.l.label, code=l.a.end())
        homes = [f for f in l.l.home.rglob("*") if f.is_file()]; say(at="files left", label=l.l.label, threads=len(list(l.l.home.glob("sessions/*.jsonl"))), mb=sum(f.stat().st_size for f in homes) / 1e6, **collections.Counter("/".join(re.sub(r"[0-9a-f]{8}[0-9a-f-]{8,}", "<id>", q) for q in f.relative_to(l.l.home).parts[:-1]) + "/*" + f.suffix for f in homes))
        x = l.l.start(); x.resume(l.open[-1]); x.turn(small(l.l)); time.sleep(2); say(at="fresh, 1 thread, 1 turn", label=l.l.label, turn=i, **x.mem()); x.end(); l.l.end()

PEAKS = {
    "images": lambda a, l: a.turn(small(l), more=[l.image(4_900_000) for _ in range(4)]),
    "text": lambda a, l: a.turn(small(l), more=[{"type": "text", "text": words(l, 22_000_000)}]),
    "blocks": lambda a, l: a.turn(small(l), more=[{"type": "text", "text": l.text(60)} for _ in range(150_000)]),
    "edits": lambda a, l: a.turn([[{"call": "edit", "args": {"path": "src/none.rs", "edits": [{"oldText": f"{l.rng.choice(W)} {n}", "newText": f"{l.rng.choice(W)} {n}"} for n in range(200_000)]}}], [{"text": "Done."}]]),
}
def peak(a):
    ws = both(a, lambda label, b: World(label, b, a)); xs = [w.start() for w in ws]; calls = {x: [] for x in xs}
    for x in xs: x.new(); [x.turn(small(x.w)) for _ in range(20)]
    def turns(name, count):
        rows = {x: [] for x in xs}
        for i in range(count):
            for x in xs[::1 if i % 2 else -1]:
                c, f, t = x.cpu(), x.faults(), time.time(); s = time.monotonic(); x.turn(small(x.w)); s = time.monotonic() - s; time.sleep(.02)
                rows[x].append((x.cpu() - c, x.faults() - f, s * 1e3)); calls[x].append((name, t, time.time()))
        for x in xs:
            col = lambda n: statistics.median(r[n] for r in rows[x]); time.sleep(.3)
            say(at=name, label=x.w.label, kind=a.kind, cpu=col(0), cpu_mean=statistics.mean(r[0] for r in rows[x]), faults=col(1), faults_mean=statistics.mean(r[1] for r in rows[x]), ms=col(2), **x.mem())
    turns("before", 40)
    for x in xs:
        c, f, t = x.cpu(), x.faults(), time.time(); got = PEAKS[a.kind](x, x.w); s = time.time() - t; calls[x].append(("peak", t, time.time()))
        say(at="peak", label=x.w.label, kind=a.kind, got=got, cpu=x.cpu() - c, faults=x.faults() - f, ms=s * 1e3, **x.mem()); done = time.monotonic()
        for after in (.1, 1, 5, 20): time.sleep(max(0, done + after - time.monotonic())); say(at=f"{after} s later", label=x.w.label, kind=a.kind, **x.mem())
    if a.leave:
        for x in xs: old = x.sid; x.new(); x.close(old); time.sleep(.5); say(at="thread closed", label=x.w.label, kind=a.kind, **x.mem())
    for n in range(4): turns(f"turns {n * 25 + 1} to {n * 25 + 25}", 25)
    time.sleep(20)
    for x in xs:
        say(at="end", label=x.w.label, kind=a.kind, **x.mem()); x.end()
        if x.trace: count_calls(x, calls[x])
        x.w.end()

def burst(a):
    ws = both(a, lambda label, b: World(label, b, a)); xs = [w.start() for w in ws]
    for x in xs: x.new()
    for kind in PEAKS:
        rows = {x: [] for x in xs}
        for i in range(a.turns):
            for x in xs[::1 if i % 2 else -1]:
                old = x.sid; x.new(); x.close(old); x.mem(False); c, f, s = x.cpu(), x.faults(), time.monotonic(); PEAKS[kind](x, x.w); s = time.monotonic() - s; rows[x].append((x.cpu() - c, s * 1e3, x.faults() - f, x.mem(False)["peak"]))
        for x in xs: col = lambda n: statistics.median(r[n] for r in rows[x]); say(at="burst", kind=kind, label=x.w.label, cpu=col(0), cpu_min=min(r[0] for r in rows[x]), cpu_max=max(r[0] for r in rows[x]), ms=col(1), ms_max=max(r[1] for r in rows[x]), faults=col(2), peak=col(3))
    for x in xs: x.end(); x.w.end()

def count_calls(x, spans):
    seen = [(float(m[1]), m[2]) for m in re.finditer(r"^\d+ +([\d.]+) (?:<\.\.\. )?(madvise|mmap|munmap|mremap|brk|futex)\(", Path(x.trace).read_text(), re.M)]; rows = collections.defaultdict(list)
    for name, a, b in spans: got = collections.Counter(n for t, n in seen if a <= t <= b); rows[name].append(got)
    for name, got in rows.items(): say(at="calls: " + name, label=x.w.label, kind=x.w.a.kind, turns=len(got), **{n: statistics.mean(g[n] for g in got) for n in ("madvise", "mmap", "munmap", "mremap", "brk", "futex")})

def big(w): return {"call": "read", "args": {"path": "src/big.rs"}}
def grep(w): return {"call": "grep", "args": {"pattern": w.rng.choice(W) + r"_\d+7 ", "limit": 3000, "context": 2}}
def find(w): return {"call": "find", "args": {"pattern": "**/*.txt", "limit": 5000}}
WIDE = {  # what the 8 calls are
    "mixed": lambda w: [grep(w), find(w)] * 3 + [w.read(), big(w)],
    "grep": lambda w: [grep(w) for _ in range(8)],
    **{f"{n} greps": lambda w, n=n: [{"call": "grep", "args": {"pattern": w.rng.choice(W) + r"_\d+7 "}} for _ in range(n)] + [w.read() for _ in range(8 - n)] for n in (1, 2, 3, 4)},
    "find": lambda w: [find(w)] * 8,
    "read": lambda w: [w.read() for _ in range(8)],
    "usual": lambda w: [w.grep(), {"call": "grep", "args": {"pattern": w.rng.choice(W) + "_1", "path": "src"}}, {"call": "find", "args": {"pattern": "*.rs", "path": "src"}}, *(w.read() for _ in range(5))],
}
def wide(a):
    ws = both(a, lambda label, b: World(label, b, a)); xs = [w.start() for w in ws]; rows = {x: [] for x in xs}; spans = {x: [] for x in xs}; name = a.kind + (" one by one" if a.serial else ""); perf = []
    for w in ws:
        for n in range(1500): p = w.dir / f"work/wide/{n % 40}/{n}.txt"; p.parent.mkdir(parents=True, exist_ok=True); p.write_text(w.code(8000))
    for x in xs: x.new()
    if a.perf: perf = [subprocess.Popen(["sudo", "perf", "record", "-q", "-F", "1999", "-g", "-p", str(x.pid), "-o", f"{a.perf}-{x.w.label}"]) for x in xs]; time.sleep(2)
    for i in range(a.turns):
        for x in xs[::1 if i % 2 else -1]:
            w = x.w; calls = WIDE[a.kind](w) + WIDE[a.kind](w); step = 1 if a.serial else 8
            script = [calls[n:n + step] for n in range(0, 16, step)] + [[{"text": w.text(300)}]]; c, f, v, s = x.cpu(), x.faults(), x.switches(), time.monotonic(); t = time.time(); got = x.turn(script); s = time.monotonic() - s; spans[x].append((name, t, time.time())); rows[x].append((x.cpu() - c, s * 1e3, x.faults() - f, x.switches() - v)); assert got == "end_turn", got
            if i % 10 == 9: old = x.sid; x.new(); x.close(old)
    for x in xs: col = lambda n: statistics.median(r[n] for r in rows[x]); time.sleep(1); say(at="wide", kind=name, label=x.w.label, cpu=col(0), ms=col(1), faults=col(2), switches=col(3), **x.mem()); x.end(); x.trace and count_calls(x, spans[x]); x.w.end()
    for p in perf: p.wait(60)

def by_thread(x):
    """Milliseconds that each thread ran, by name. The pool's threads count as 1."""
    out = collections.Counter()
    for t in Path(f"/proc/{x.pid}/task").iterdir():
        try: name = (t / "comm").read_text().strip(); out["main" if t.name == str(x.pid) else name if name in ("stdin", "stdout") else "pool"] += int((t / "schedstat").read_text().split()[0]) / 1e6
        except OSError: pass
    return out
COST = {  # history, and the turn
    "answer, new thread": (0, 0, lambda w: [[{"text": w.text(300)}]]), "answer, 200 KB": (200, 0, lambda w: [[{"text": w.text(300)}]]), "answer, 800 KB": (800, 0, lambda w: [[{"text": w.text(300)}]]),
    "answer, 200 KB and 6 images": (200, 6, lambda w: [[{"text": w.text(300)}]]), "1 read, 200 KB": (200, 0, small), "1 read, 200 KB and 6 images": (200, 6, small),
    "8 commands, 200 KB": (200, 0, lambda w: [[w.bash("true")] for _ in range(8)] + [[{"text": w.text(300)}]])}
def cost(a):
    """What small turns cost, by history and thread. `--kind` names 1 row, and `--perf` records its time and its page faults."""
    for name, (kb, images, script) in COST.items():
        if a.kind not in ("images", name): continue
        ws = both(a, lambda label, b: World(label, b, a)); xs = [w.start() for w in ws]; perf = []; rows = {x: collections.defaultdict(list) for x in xs}
        for x in xs:
            x.new(); [x.turn(small(x.w)) for _ in range(3)]; x.new()
            for n in range(images): x.turn([[{"text": "Seen."}]], more=[x.w.image(150_000)])
            while kb and (not x.w.model.reqs or x.w.model.reqs[-1][1] - images * 200_000 < kb * 1000): x.turn([[big(x.w)], [{"text": x.w.text(300)}]])
        if a.perf:
            for x in xs:
                for event, how in (("cpu-clock", ["-F", "9999"]), ("page-faults", ["-c", "1"])): perf.append(subprocess.Popen(["sudo", "perf", "record", "-q", "-e", event, *how, "--call-graph", "fp", "-p", str(x.pid), "-o", f"{a.perf}-{event}-{x.w.label}"]))
            time.sleep(3)
        for i in range(a.turns):
            for x in xs[::1 if i % 2 else -1]:
                c, f, v, t, s = x.cpu(), x.faults(), x.switches(), by_thread(x), time.monotonic(); assert x.turn(script(x.w)) == "end_turn"; s = time.monotonic() - s; time.sleep(.03); got = rows[x]; now = by_thread(x)
                for k, n in {"cpu": x.cpu() - c, "faults": x.faults() - f, "switches": x.switches() - v, "ms": s * 1e3, **{f"cpu_{k}": now[k] - t[k] for k in ("main", "pool", "stdin", "stdout")}}.items(): got[k].append(n)
        for x in xs: say(at="cost", kind=name, label=x.w.label, kb=x.w.model.reqs[-1][1] / 1000, **{k: statistics.mean(sorted(v)[len(v) // 10:len(v) - len(v) // 10]) for k, v in rows[x].items()}); x.end()
        for q in perf: q.wait(60)
        for w in ws: w.end()

def pages(a):
    for n in range(5):
        for label, binary in a.binaries[::1 if n % 2 else -1]:
            w = World(label, binary, a); x = w.start(); x.new()
            for at, act in [("empty thread", lambda: 0), ("1 turn", lambda: x.turn(coding(w))), ("20 turns", lambda: [x.turn(small(w)) for _ in range(20)]), ("20 s idle", lambda: time.sleep(20))]:
                act(); time.sleep(1); text = Path(f"/proc/{x.pid}/smaps").read_text(); huge = [(m[1], int(m[2]) // 1024) for m in re.finditer(r"^([0-9a-f]+-[0-9a-f]+ \S+) .*\n(?:(?!AnonHugePages)\w+: .*\n)*AnonHugePages: +([1-9]\d*) kB", text, re.M)]
                say(at=at, label=label, huge=sum(h[1] for h in huge), where=[f"{h[0]} {h[1]} MiB" for h in huge], **x.mem())
            x.end(); w.end()

def stacks(x):
    """Each thread's name and stack pointer."""
    return [(t.joinpath("comm").read_text().strip(), int(f[-2], 16)) for t in Path(f"/proc/{x.pid}/task").iterdir() if len(f := t.joinpath("syscall").read_text().split()) > 2]
def depths(x):
    """How deep each thread's stack ever was, in KiB, from its lowest page in memory. Without huge pages, and a bit too much
    where another mapping lies right above a stack."""
    out = collections.Counter(); names = stacks(x)
    with open(f"/proc/{x.pid}/pagemap", "rb", 0) as g:
        for m in MAPPING.finditer(Path(f"/proc/{x.pid}/smaps").read_text()):
            lo, hi = int(m[1], 16), int(m[2], 16)
            for name in {n for n, sp in names if lo <= sp < hi}:
                g.seek(lo // 4096 * 8); pages = struct.unpack(f"{(hi - lo) // 4096}Q", g.read((hi - lo) // 512)); first = next((i for i, p in enumerate(pages) if p >> 63), len(pages))
                out[name] = max(out[name], ((hi - lo) >> 10) - first * 4)
    return out
def deep(a):
    """The most nested regexes, globs, JSON and folders that cielR takes, and how deep its stacks get with each."""
    nest = lambda open, shut, n, inner="a": open * n + inner + shut * n
    def call(name, **args): return {"call": name, "args": args}
    def nested(n):
        v = "x"
        for i in range(n): v = [v] if i % 2 else {"k": v}
        return v
    for label, binary in a.binaries:
        w = World(label, binary, a); work = w.dir / "work"; (work / ".gitignore").write_text("\n".join(nest("{x,", "}", 99, f"n{i}") for i in range(300)) + "\n"); here = os.open(work, os.O_RDONLY)
        for i in range(1500): os.mkdir("d", dir_fd=here); on = os.open("d", os.O_RDONLY, dir_fd=here); os.close(here); here = on
        os.close(here); x = w.start(); x.new(); most = collections.Counter()
        turns = {
            "usual": coding(w), "regex groups": [[call("grep", pattern=nest("(", ")", n), ignoreCase=i) for n in (120, 240, 249, 300) for i in (False, True)]], "regex repeats": [[call("grep", pattern=nest("(?:", "b?)*", n)) for n in (100, 240)] + [call("grep", pattern=nest("(a|", ")", 240))]],
            "regex size": [[call("grep", pattern="|".join(w.rng.choice(W) + str(i) for i in range(20_000))), call("grep", pattern=r"\pL{200}\pN{200}"), call("grep", pattern=nest("[a&&", "]", 200, "[b]"))]], "globs": [[call(t, **{k: nest("{a,", "}", n, "*.rs")}, **({"pattern": "x"} if t == "grep" else {})) for t, k in (("find", "pattern"), ("grep", "glob")) for n in (50, 99, 100, 101, 5000)]],
            "json": [[call("read", path="src/big.rs", extra=nested(n)) for n in (60, 110, 120, 126, 140)] + [{"call": "edit", "args": {"path": "none", "edits": nested(120)}}]], "folders": [[call("find", pattern="**/*.rs"), call("grep", pattern="fn"), call("ls", path=".")]], "edits": [[call("edit", path="src/none.rs", edits=[{"oldText": f"a{n}", "newText": f"b{n}"} for n in range(50_000)])]],
            "bash": [[call("bash", command="echo " + nest("$(echo ", ")", 300)), call("bash", command="echo ok; " + "(" * 200 + "true" + ")" * 200)]], "images": [[call("read", path=f"shot{n}.png") for n in range(4)]], "large": [[loud(w, 400_000)] + [big(w)] * 6],
        }
        for name, script in turns.items():
            got = x.turn(list(script) + [[{"text": "Done."}]]); d = depths(x); most |= d; say(at=name, label=label, got=got, **d)
        for name, act in ("compact", lambda: x.turn([], "/compact")), ("fork", x.fork), ("resume", lambda: (x.close(x.sid), x.resume(x.sid))), ("turn after it", lambda: x.turn(coding(w))): act(); d = depths(x); most |= d; say(at=name, label=label, **d)
        say(at="most", label=label, **most, code=x.end()); subprocess.run(["rm", "-rf", w.dir])

def many(a):
    for count in (1, 5, 20):
        for label, binary in a.binaries:
            ws = [World(label, binary, a) for _ in range(count)]; xs = [w.start() for w in ws]; [x.new() for x in xs]
            for at, turns in [("empty", 0), ("1 turn", 1), ("10 turns", 9), ("40 turns", 30)]:
                [x.turn(small(x.w)) for x in xs for _ in range(turns)]; time.sleep(1); texts = [Path(f"/proc/{x.pid}/smaps").read_text() for x in xs]; pick = lambda k: sum(int(n) for t in texts for n in re.findall(rf"^{k}: +(\d+) kB", t, re.M)) / 1024 / count
                held = []
                for x, t in zip(xs[:1], texts):
                    for m in re.finditer(r"^([0-9a-f]+)-([0-9a-f]+) .*\n(?:(?!AnonHugePages)\w+: .*\n)*AnonHugePages: +([1-9]\d*) kB", t, re.M): held.append([f"{int(m[3]) // 1024} MiB", *(n for n, sp in stacks(x) if int(m[1], 16) <= sp < int(m[2], 16))])
                say(at=f"{count} threads, {at}", label=label, pss=pick("Pss"), anon=pick("Anonymous"), huge=pick("AnonHugePages"), stacks_in=held)
            for x in xs: x.end(); x.w.end()

MAPPING = re.compile(r"^([0-9a-f]+)-([0-9a-f]+) (\S+) \S+ \S+ \d+ *(.*)\n((?:\w+: .*\n)+)", re.M)
def khugepaged(ms): subprocess.run(["sudo", "tee", "/sys/kernel/mm/transparent_hugepage/khugepaged/scan_sleep_millisecs"], input=str(ms).encode(), stdout=subprocess.DEVNULL, check=True)
def huge(a):
    """What each process holds and what its huge pages are in, 1, 5 and 20 at once, `--turns` times each. Where Linux puts memory
    differs for each process, so few of them tell little."""
    for count, times in (1, a.turns), (5, max(1, a.turns // 4)), (20, max(1, a.turns // 10)):
        for n in range(times):
            for label, binary in a.binaries[::1 if n % 2 else -1]:
                ws = [World(label, binary, argparse.Namespace(**{**vars(a), "seed": f"{a.seed}-{n}-{i}"})) for i in range(count)]; xs = [w.start() for w in ws]; [x.new() for x in xs]
                def idle(): khugepaged(100); time.sleep(40); khugepaged(10000)  # Linux also gathers small pages into huge ones later, by default a few MiB in 10 s.
                def large(): [x.turn([[loud(x.w, 400_000), {"call": "read", "args": {"path": "src/big.rs"}}], [{"text": x.w.text(300)}]], more=[x.w.image(4_900_000)]) for x in xs]
                phases = [("empty", lambda: 0), ("1 turn", lambda: [x.turn(small(x.w)) for x in xs]), ("10 turns", lambda: [x.turn(small(x.w)) for x in xs for _ in range(9)])]
                for at, act in phases + ([("idle", idle), ("large turn", large), ("idle again", idle)] if count == 20 else []):
                    act(); time.sleep(.5)
                    for x in xs:
                        text = Path(f"/proc/{x.pid}/smaps").read_text(); names = stacks(x); held, sums = [], collections.Counter()
                        for m in MAPPING.finditer(text):
                            g = {k: int(v) for k, v in re.findall(r"^(\w+): +(\d+) kB", m[5], re.M)}; [sums.update({k: g.get(k, 0)}) for k in ("Rss", "Pss", "Anonymous", "AnonHugePages", "FilePmdMapped")]
                            if g.get("AnonHugePages"): lo, hi = int(m[1], 16), int(m[2], 16); held.append(f"{g['AnonHugePages'] >> 10} MiB in {(hi - lo) >> 10} KiB {m[3]} {m[4]} of {','.join(c for c, sp in names if lo <= sp < hi) or 'no stack'}")
                        say(at=at, count=count, label=label, round=n, huge=sums["AnonHugePages"] / 1024, anon=sums["Anonymous"] / 1024, pss=sums["Pss"] / 1024, rss=sums["Rss"] / 1024, held=held)
                for x in xs: x.end(); x.w.end()

def crowd(a):
    import resource; most = resource.getrlimit(resource.RLIMIT_NOFILE)[1]; resource.setrlimit(resource.RLIMIT_NOFILE, (most, most))  # The models of all rounds stay open. cielR gets the usual 1,024.
    group = Path("/sys/fs/cgroup/soak"); root = Path("/sys/fs/cgroup/cgroup.subtree_control")
    if "memory" not in root.read_text(): root.write_text("+memory")
    for limit in a.limits:
        for label, binary in (a.binaries if (limit // 5) % 2 else a.binaries[::-1]): crowd_of(a, group, label, binary, limit)
def crowd_of(a, group, label, binary, limit):
    group.mkdir(); (group / "memory.max").write_text(str(int(limit * MIB))); dead = []; lock = threading.Lock(); left = [a.turns]
    if (group / "memory.swap.max").exists(): (group / "memory.swap.max").write_text("0")
    def enter(): import resource; resource.setrlimit(resource.RLIMIT_NOFILE, (1024, resource.getrlimit(resource.RLIMIT_NOFILE)[1])); (group / "cgroup.procs").write_text(str(os.getpid()))
    def number(name, key=None):
        t = (group / name).read_text(); return int(t) if key is None else int(re.search(rf"^{key} (\d+)", t, re.M)[1])
    xs = []
    for n in range(20):
        try: w = World(label, binary, argparse.Namespace(**{**vars(a), "seed": f"{a.seed}-{n}"}), a.root); x = w.start(before=enter); x.new(); xs.append(x)
        except (Ended, subprocess.SubprocessError, OSError) as e: dead.append(f"start: {e}")
    free = list(xs); cpu = {x: 0 for x in xs}; built = time.monotonic()
    def work(no):
        rng = random.Random(f"{a.seed} {no}")
        while True:
            with lock:
                if left[0] <= 0 or not free or time.monotonic() - built > 150: return
                left[0] -= 1; x = free.pop(rng.randrange(len(free))); kind = rng.choice(["small", "small", "coding", "loud", "image", "search"])
            l = x.w
            try:
                script = {"small": small, "coding": coding, "image": small, "loud": lambda l: [[loud(l, 200_000)], *small(l)], "search": lambda l: [[l.grep(), l.read(), l.read(), {"call": "read", "args": {"path": "src/big.rs"}}], *small(l)]}[kind](l)
                got = x.turn(script, more=[l.image(400_000)] if kind == "image" else ()); cpu[x] = x.cpu()
                if got != "end_turn": dead.append(f"a {kind} turn ended with {got}")
                with lock: free.append(x)
            except (Ended, OSError, SystemExit) as e: dead.append(f"{kind}: {e}")
    ts = [threading.Thread(target=work, args=(n,)) for n in range(6)]; [t.start() for t in ts]; [t.join() for t in ts]; took = time.monotonic() - built; time.sleep(2)
    alive = [x for x in xs if x.p.poll() is None]; held = [x.mem(False) for x in alive]
    say(at="crowd", label=label, limit=limit, dead=20 - len(alive), oom=number("memory.events", "oom_kill"), hit=number("memory.events", "max"), s=took, turns=a.turns - left[0], cpu=sum(cpu.values()), current=number("memory.current") / MIB, anon=number("memory.stat", "anon") / MIB, file=number("memory.stat", "file") / MIB, refault=number("memory.stat", "workingset_refault_file"), majfault=number("memory.stat", "pgmajfault"), own=sum(m["anon"] for m in held), why=dead[:4])
    for x in xs:
        try: x.end()
        except (OSError, subprocess.TimeoutExpired): x.p.kill()
        x.w.end()
    for _ in range(50):
        if not (group / "cgroup.procs").read_text(): break
        time.sleep(.1)
    group.rmdir()

def claude(a):
    ws = both(a, lambda label, b: World(label, b, a))
    for w in ws:
        rows = []
        for _ in range(5): x = w.start(); time.sleep(.3); rows.append({"ready": x.ready, "cpu": x.cpu(), **x.mem()}); x.end()
        say(at="start", label=w.label, **{k: statistics.median(r[k] for r in rows) for k in rows[0]})
    xs = [w.start() for w in ws]
    for x in xs: x.new(); time.sleep(3); c = x.cpu(); say(at="thread", label=x.w.label, cpu=c, **x.mem())
    for i in range(1, a.turns + 1):
        for x in xs[::1 if i % 2 else -1]:
            l = x.w; kind = "coding" if i == 1 else l.rng.choice(["small", "small", "coding", "loud", "essay", "search", "cancel"])
            if i == 1: x.was = x.cpu(), x.faults()
            if kind == "cancel": seen = x.started; l.model.script = [[{"call": "bash", "args": {"command": "sleep 20"}}]]; no = x.prompt(l.text(99)); x.wait(lambda: x.started > seen, 60); time.sleep(.2); x.cancel(); got = x.answer(no).get("result", {}).get("stopReason"); l.model.script = []
            else: got = x.turn({"small": small, "coding": coding, "loud": lambda l: [[loud(l, 200_000)], *small(l)], "essay": lambda l: [[{"text": l.text(20_000)}]], "search": lambda l: [[l.grep(), l.read(), l.read(), {"call": "read", "args": {"path": "src/big.rs"}}], *small(l)]}[kind](l))
            if got != ("cancelled" if kind == "cancel" else "end_turn"): say(at="odd", label=l.label, turn=i, kind=kind, got=got)
        if i == 1 or i % 10 == 0:
            time.sleep(1.5)
            for x in xs: now = x.cpu(), x.faults(); n = 1 if i == 1 else 9 if i == 10 else 10; say(at="idle", label=x.w.label, turn=i, cpu=(now[0] - x.was[0]) / n, faults=(now[1] - x.was[1]) / n, total=now[0], **x.mem()); x.was = now
    for x in xs: say(at="exit", label=x.w.label, code=x.end(), requests=len(x.w.model.reqs), updates=x.updates); x.w.end()

def win(a):
    for n in range(3):
        for label, binary in a.binaries[::1 if n % 2 else -1]:
            w = World(label, binary, a); x = w.start(); time.sleep(.5); say(at="start", label=label, ready=x.ready, cpu=x.cpu(), **x.mem()); x.new()
            for name, act in [("1 turn", lambda: x.turn(small(w))), ("1 coding turn", lambda: x.turn(coding(w)) ), ("60 turns", lambda: [x.turn(coding(w) if i % 5 == 0 else small(w)) for i in range(60)][-1]), ("large turn", lambda: PEAKS["images"](x, w)), ("20 turns more", lambda: [x.turn(small(w)) for i in range(20)][-1])]:
                c = x.cpu(); got = act(); time.sleep(1); say(at=name, label=label, got=got, cpu=x.cpu() - c, **x.mem())
            say(at="exit", label=label, code=x.end()); w.end()

def table(files):
    """1 row for each point, with the median over the files, main first."""
    rows = collections.defaultdict(lambda: collections.defaultdict(list)); names = []
    for f in files:
        for l in open(f):
            j = json.loads(l); at = f"{j.get('kind', '')} {j['at']}" + (f" {j['turn']}" if "turn" in j and j["at"] == "idle" else f" {j['limit']} MiB" if "limit" in j else "")
            if j["at"] in ("turn", "kinds", "odd"): continue
            if "long" in j and not j["long"]: continue
            for k, v in j.items():
                if isinstance(v, (int, float)) and not isinstance(v, bool) and k not in ("turn", "limit"):
                    if (at, k) not in names: names.append((at, k))
                    rows[at, k][j["label"]].append(v)
    for (at, k) in names:
        r = {l: statistics.median(v) for l, v in rows[at, k].items()}; print(f"{at.strip():34} {k:12} " + " ".join(f"{l} {v:10.3f}" for l, v in sorted(r.items())))

def main():
    global out
    if sys.argv[1] == "table": return table(sys.argv[2:])
    if sys.argv[1] == "certs": certs(); return print(lab.CERTS / "ca.pem")
    p = argparse.ArgumentParser(); p.add_argument("scenario"); p.add_argument("binaries", nargs="+", type=lambda t: tuple(t.split("=", 1))); p.add_argument("--seed", default="1"); p.add_argument("--turns", type=int, default=2000); p.add_argument("--minutes", type=float, default=50); p.add_argument("--out")
    p.add_argument("--strace", action="store_true"); p.add_argument("--kind", default="images"); p.add_argument("--leave", action="store_true"); p.add_argument("--serial", action="store_true"); p.add_argument("--socket", action="store_true"); p.add_argument("--perf"); p.add_argument("--heavy", action="store_true"); p.add_argument("--each", action="store_true"); p.add_argument("--root", help="where the homes are. /dev/shm, the default, refuses reads that never wait, so level 3 reads its log the slow way there"); p.add_argument("--limits", type=lambda t: [float(x) for x in t.split(",")], default=[160, 120, 100, 80, 60])
    a = p.parse_args(); out = open(a.out, "a") if a.out else sys.stdout
    {"life": life, "peak": peak, "burst": burst, "wide": wide, "crowd": crowd, "huge": huge, "deep": deep, "many": many, "pages": pages, "cost": cost, "claude": claude, "win": win}[a.scenario](a)
if __name__ == "__main__": main()
