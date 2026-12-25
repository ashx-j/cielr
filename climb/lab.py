"""Development lab for the climb: drives a cielr binary over ACP against a TLS fake model.

Usage: lab.py <binary> <scenario> [--pace] [--socket] [--prof PATH] [--strace PATH] [--keep]
Scenarios: start, turn, long, stream, fleet. Prints CPU, memory and times. Not the exam and not the judge.
"""
import argparse, base64, json, os, random, re, shutil, socket, ssl, statistics, subprocess, sys, tempfile, threading, time, uuid
from pathlib import Path
HERE = Path(__file__).resolve().parent
CERTS = Path.home() / ".cache/cielr-climb/certs"
MODEL = "gpt-6-astra"
W = "alpha beta gamma delta sigma store fetch parse token index queue panic width chunk".split()

def certs():
    if (CERTS / "bundle.pem").exists(): return
    CERTS.mkdir(parents=True, exist_ok=True)
    def o(*a): subprocess.run(["openssl", *a], cwd=CERTS, check=True, capture_output=True)
    k = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    o("req", "-x509", *k, "-keyout", "ca.key", "-out", "ca.pem", "-days", "3650", "-subj", "/CN=climb lab CA", "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign")
    o("req", *k, "-keyout", "s.key", "-out", "s.csr", "-subj", "/CN=api.openai.com")
    (CERTS / "ext").write_text("subjectAltName=DNS:api.openai.com,DNS:chatgpt.com,DNS:auth.openai.com\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
    o("x509", "-req", "-in", "s.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "s.pem", "-days", "3650", "-extfile", "ext")
    (CERTS / "bundle.pem").write_text(Path("/etc/ssl/certs/ca-certificates.crt").read_text() + (CERTS / "ca.pem").read_text())

class Model:
    def __init__(self, think=0.0, piece=0.0):
        self.think, self.piece, self.script, self.reqs, self.opened, self.conns = think, piece, [], [], 0, []
        self.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); self.ctx.load_cert_chain(CERTS / "s.pem", CERTS / "s.key"); self.ctx.set_alpn_protocols(["http/1.1"])
        self.sock = socket.create_server(("127.0.0.1", 0)); self.port = self.sock.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()
    def accept(self):
        while True:
            c, _ = self.sock.accept(); self.opened += 1; threading.Thread(target=self.serve, args=(c,), daemon=True).start()
    def serve(self, c):
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        head = b""
        while b"\r\n\r\n" not in head:
            d = c.recv(4096)
            if not d: return
            head += d
        c.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
        try: c = self.ctx.wrap_socket(c, server_side=True)
        except OSError: return
        self.joined(c)
        f = c.makefile("rb", 1 << 16)
        while True:
            line = f.readline()
            if not line: return
            h = {}
            while (l := f.readline().strip()): k, _, v = l.decode().partition(":"); h[k.lower()] = v.strip()
            if line.startswith(b"HEAD"): c.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"); continue
            if "content-length" in h: body = f.read(int(h["content-length"]))
            else:
                parts = []
                while (n := int(f.readline().split(b";")[0], 16)): parts.append(f.read(n)); f.readline()
                f.readline(); body = b"".join(parts)
            at = time.monotonic(); self.reqs.append((at, len(body), body[-2000:]))
            items = self.script.pop(0)
            c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            if self.think: time.sleep(self.think)
            self.answer(c, items)
            self.done = time.monotonic()
    def joined(self, c): self.conns.append(c)
    def answer(self, c, items):
        for ev in events(items, len(self.reqs)):
            if ev["type"].endswith(".delta") and self.piece: time.sleep(self.piece)
            c.sendall(frame(ev))

def frame(ev):
    d = f"event: {ev['type']}\ndata: {json.dumps(ev)}\n\n".encode()
    return b"%x\r\n%s\r\n" % (len(d), d) + (b"0\r\n\r\n" if ev["type"] == "response.completed" else b"")
def cut(t, n=6): return [t[i:i + n] for i in range(0, len(t), n)]
def events(items, no):
    yield {"type": "response.created", "response": {"id": f"r{no}", "status": "in_progress"}}
    done = []
    for i, it in enumerate(items):
        at = {"output_index": i, "item_id": f"i{no}_{i}"}
        if "think" in it:
            w = {"type": "reasoning", "id": at["item_id"], "encrypted_content": "Z0FBQUFB" * 130, "summary": [{"type": "summary_text", "text": it["think"]}]}
            yield {"type": "response.output_item.added", **at, "item": {**w, "summary": []}}
            for p in cut(it["think"]): yield {"type": "response.reasoning_summary_text.delta", **at, "summary_index": 0, "delta": p}
            yield {"type": "response.reasoning_summary_part.done", **at, "summary_index": 0, "part": w["summary"][0]}
        elif "text" in it:
            w = {"type": "message", "id": at["item_id"], "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": it["text"], "annotations": []}]}
            yield {"type": "response.output_item.added", **at, "item": {**w, "content": []}}
            for p in cut(it["text"]): yield {"type": "response.output_text.delta", **at, "content_index": 0, "delta": p}
        else:
            a = json.dumps(it["args"])
            w = {"type": "function_call", "id": at["item_id"], "call_id": f"c{no}_{i}", "namespace": "cielr", "name": it["call"], "arguments": a, "status": "completed"}
            yield {"type": "response.output_item.added", **at, "item": {**w, "arguments": ""}}
            for p in cut(a): yield {"type": "response.function_call_arguments.delta", **at, "delta": p}
            yield {"type": "response.function_call_arguments.done", **at, "arguments": a}
        yield {"type": "response.output_item.done", **at, "item": w}; done.append(w)
    yield {"type": "response.completed", "response": {"id": f"r{no}", "status": "completed", "output": done, "usage": {"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 10}, "total_tokens": 1050}}}

class Lab:
    def __init__(self, a):
        certs(); self.a = a
        self.dir = Path(tempfile.mkdtemp(prefix="climb-", dir="/dev/shm")); (self.dir / "user").mkdir(); (self.dir / "work").mkdir()
        self.bin = self.dir / "cielr"; shutil.copy(a.binary, self.bin)
        self.rng = random.Random(a.seed); self.model = Model(*((0.2, 0.005) if a.pace else (0, 0)))
        ver = subprocess.run([self.bin, "--version"], capture_output=True, text=True).stdout.split()[1]
        home = self.dir / "home"; (home / "status").mkdir(parents=True)
        reg = {"id": 1, "client_id": "oaiapp_lab", "subject": "user-lab", "tokens": {"access_token": "t" * 900, "expires_at": int(time.time()) + 90000}, "scopes": ["chatgpt.tokens.use.direct"]}
        (home / "auth.json").write_text(json.dumps({"chatgpt": {"host_id": f"urn:uuid:{uuid.uuid4()}", "current": 1, "registrations": [reg]}}))
        (home / "status/chatgpt.json").write_text(json.dumps({"format": 1, "version": ver, "route": "chatgpt", "builtAtMs": 0, "state": "ready", "claude": {"claudePath": None, "configDir": None}, "detail": "", "checkedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 3600)), "models": [{"id": MODEL, "label": "A", "default": True, "contextWindow": 272000, "efforts": ["low", "medium", "high"], "defaultEffort": "medium", "images": True}]}))
        for p in ("auth.json", "status/chatgpt.json"): (home / p).chmod(0o600)
        self.files = {}
        for n in range(80):
            p = f"src/{self.rng.choice(W)}_{n % 7}/{self.rng.choice(W)}_{n}.rs"; self.files[p] = self.code(self.rng.randrange(1500, 30000))
        self.files["src/big.rs"] = self.code(300_000); self.files["AGENTS.md"] = "# Rules\n" + self.code(1200)
        for p, t in self.files.items(): (self.dir / "work" / p).parent.mkdir(parents=True, exist_ok=True); (self.dir / "work" / p).write_text(t)
    def code(self, n):
        r, t = self.rng, []
        while n > 0:
            a, b, c = r.choices(W, k=3); l = f'    let {a}_{r.randrange(10**5)} = {b}("{c}", {r.getrandbits(31)});\n'; t.append(l); n -= len(l)
        return "".join(t)
    def text(self, n): return " ".join(self.rng.choice(W) for _ in range(n // 6))
    def pick(self): return self.rng.choice([p for p in self.files if p.endswith(".rs") and "big" not in p])
    def read(self): return {"call": "read", "args": {"path": self.pick()}}
    def grep(self): p = self.pick(); return {"call": "grep", "args": {"pattern": self.rng.choice(self.files[p].splitlines()).strip(), "literal": True}}
    def edit(self, p=None):
        p = p or self.pick(); ls = self.files[p].splitlines(True); o = self.rng.choice([l for l in ls if ls.count(l) == 1]); n = self.code(120)
        self.files[p] = self.files[p].replace(o, n); return {"call": "edit", "args": {"path": p, "edits": [{"oldText": o, "newText": n}]}}
    def write(self): p = f"src/new/{self.rng.getrandbits(30)}.rs"; self.files[p] = self.code(5000); return {"call": "write", "args": {"path": p, "content": self.files[p]}}
    def bash(self, c="ls src | wc -l"): return {"call": "bash", "args": {"command": c}}
    def start(self):
        env = {"HOME": str(self.dir / "user"), "CIELR_HOME": str(self.dir / "home"), "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "HTTPS_PROXY": f"http://127.0.0.1:{self.model.port}", "SSL_CERT_FILE": str(CERTS / "bundle.pem")}
        env["QUIET_MS"] = os.environ.get("QUIET_MS", "0")
        if self.a.prof: env["CIELR_PROF"] = self.a.prof
        cmd = [str(self.bin), "acp", "--route", "chatgpt"]
        if self.a.strace: cmd = ["strace", "-f", "-ttt", *self.strace_options, "-o", self.a.strace, *cmd]
        return Acp(self, cmd, env)
    strace_options = ()
    def before(self):
        """Runs in the child before it becomes cielR."""
        if not self.a.nopin: os.sched_setaffinity(0, {int(os.environ.get('LAB_CPU', 0))})

class Acp:
    def __init__(self, lab, cmd, env):
        self.lab, self.id, self.ups, self.lines = lab, 0, [], []
        self.t0 = time.monotonic()
        ours, theirs = zip(socket.socketpair(), socket.socketpair()) if getattr(lab.a, "socket", False) else ((), (subprocess.PIPE,) * 2)
        self.p = subprocess.Popen(cmd, env=env, cwd=lab.dir / "work", stdin=theirs[0], stdout=theirs[1], stderr=open(lab.dir / "err", "a"), preexec_fn=lab.before)
        if ours: self.p.stdin, self.p.stdout = ours[0].makefile("wb"), ours[1].makefile("rb"); [s.close() for s in ours + theirs]
        self.pid = self.p.pid
        self.ready = self.call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})[1] - self.t0
    def send(self, m, params):
        self.id += 1; s = time.monotonic()
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.id, "method": m, "params": params}).encode() + b"\n"); self.p.stdin.flush()
        return s
    def wait(self):
        while True:
            l = self.p.stdout.readline(); at = time.monotonic(); self.lines.append(l)
            if not l: raise SystemExit("cielr ended: " + (self.lab.dir / "err").read_text()[-500:])
            j = json.loads(l)
            if j.get("id") == self.id:
                if "result" not in j: raise SystemExit(f"{j}")
                return at, j["result"]
            self.ups.append((at, j))
    def call(self, m, params): s = self.send(m, params); return s, *self.wait()
    def new(self):
        self.sid = self.call("session/new", {"cwd": str(self.lab.dir / "work"), "mcpServers": []})[2]["sessionId"]
        self.call("session/set_config_option", {"sessionId": self.sid, "configId": "mode", "value": "full"})
    def resume(self, sid):
        self.sid = sid; s, a, _ = self.call("session/resume", {"sessionId": sid, "cwd": str(self.lab.dir / "work"), "mcpServers": []}); return s, a
    def ask(self, script, images=0, text=None):
        """Sends a prompt and does not wait. Returns when, and which request of the model is its first."""
        m = self.lab.model; m.script = list(script); first = len(m.reqs); t = text or self.lab.text(250)
        c = [{"type": "text", "text": t}] + [{"type": "image", "mimeType": "image/png", "data": base64.b64encode(b"\x89PNG\r\n\x1a\n" + self.lab.rng.randbytes(700_000)).decode()} for _ in range(images)]
        return self.send("session/prompt", {"sessionId": self.sid, "prompt": c, "_meta": {"cielr": {"request": {"from": "user", "text": t}}}}), first
    def turn(self, script, images=0, text=None):
        s, first = self.ask(script, images, text); a, r = self.wait()
        assert r["stopReason"] == "end_turn", r
        return s, self.lab.model.reqs[first][0], a
    def mem(self):
        t = Path(f"/proc/{self.pid}/smaps_rollup").read_text(); g = lambda k: int(re.search(rf"^{k}:\s+(\d+)", t, re.M)[1]) / 1024
        return {"rss": g("Rss"), "pss": g("Pss"), "anon": g("Anonymous")}
    def cpu(self): return time.clock_gettime_ns(((~self.pid) << 3) | 2) / 1e6
    def usersys(self):
        f = Path(f"/proc/{self.pid}/schedstat").read_text().split(); s = Path(f"/proc/{self.pid}/stat").read_text().rpartition(")")[2].split(); return int(s[11]) * 10, int(s[12]) * 10
    def end(self): c = self.cpu(); self.p.stdin.close(); self.p.wait(10); return c

def coding(l):
    s = [[l.grep(), {"call": "find", "args": {"pattern": "*.rs"}}], [l.read() for _ in range(6)], [l.edit()], [l.edit("src/big.rs")], [l.read(), l.grep()], [l.write()], [l.bash()], [l.edit(), l.read()], [l.grep()], [l.write()]]
    return [[{"think": l.text(l.rng.randrange(80, 350))}, *x] for x in s] + [[{"think": l.text(150)}, {"text": l.text(1500)}]]
def small(l): return [[l.read()], [{"text": l.text(300)}]]
def build_long(l, a, n):
    for i in range(n): a.turn([[{"think": l.text(250)}, l.read()], [{"think": l.text(200)}, l.read(), l.grep()], [{"text": l.text(700)}]], images=1 if i in (3, 11) else 0)

def main():
    p = argparse.ArgumentParser(); p.add_argument("binary"); p.add_argument("scenario"); p.add_argument("--pace", action="store_true"); p.add_argument("--prof"); p.add_argument("--strace"); p.add_argument("--keep", action="store_true"); p.add_argument("--seed", default="1"); p.add_argument("--nopin", action="store_true"); p.add_argument("--socket", action="store_true", help="a socket pair for stdin and one for stdout, as Node gives its children, in place of pipes"); p.add_argument("--smaps"); p.add_argument("--turns", type=int, default=30)
    a = p.parse_args(); l = Lab(a); out = {}
    try:
        if a.scenario == "start":
            rs = []
            for _ in range(10):
                x = l.start(); x.new(); s, r, e = x.turn([[{"text": l.text(150)}]]); rs.append({"ready": x.ready * 1e3, "first_req": (r - x.t0) * 1e3, "prompt_to_req": (r - s) * 1e3, "cpu": x.cpu(), "pss": x.mem()["pss"]}); x.end()
            out = {k: round(statistics.median(r[k] for r in rs), 3) for k in rs[0]}
        elif a.scenario == "turn":
            x = l.start(); x.new(); time.sleep(.3); out["empty"] = x.mem(); c0 = x.cpu(); s, r, e = x.turn(coding(l)); out["turn_ms"] = (e - s) * 1e3; out["turn_cpu"] = x.cpu() - c0; time.sleep(.3); out["after"] = x.mem(); u = x.usersys(); out["user_sys"] = u
            if a.smaps: shutil.copy(f"/proc/{x.pid}/smaps", a.smaps)
            out["cpu"] = x.end(); out["updates"] = len(x.ups)
        elif a.scenario == "long":
            b = l.start(); b.new(); build_long(l, b, a.turns); out["build_cpu"] = b.cpu(); out["build_us"] = b.usersys(); b.end(); out["mb"] = sum(r[1] for r in l.model.reqs) / 1e6
            x = l.start(); s, at = x.resume(b.sid); out["resume_ms"] = (at - s) * 1e3; _, r, _ = x.turn(small(l)); out["resume_first_req"] = (r - s) * 1e3; x.turn(small(l)); time.sleep(.3); out["loaded"] = x.mem()
            if a.smaps: shutil.copy(f"/proc/{x.pid}/smaps", a.smaps)
            out["cpu"] = x.end()
        elif a.scenario == "stream":
            x = l.start(); x.new(); l.model.piece = 0.005; c0 = x.cpu(); x.turn([[{"text": l.text(6000)}]]); n = len(x.ups); out = {"cpu": x.cpu() - c0, "updates": n, "us_per_piece": (x.cpu() - c0) * 1e3 / n}
            c0 = x.cpu(); w = l.write(); x.turn([[w], [{"text": "ok"}]]); k = len(cut(json.dumps(w["args"]))); out["args_us_per_piece"] = (x.cpu() - c0) * 1e3 / k; x.end()
        elif a.scenario == "fleet":
            xs = []
            for _ in range(5): x = l.start(); x.new(); x.turn([[l.read()], [l.bash()], [{"text": l.text(300)}]]); x.turn(small(l)); xs.append(x)
            time.sleep(.4); ms = [x.mem() for x in xs]; out = {"each_pss": sum(m["pss"] for m in ms) / 5, "each_anon": sum(m["anon"] for m in ms) / 5, "each_rss": sum(m["rss"] for m in ms) / 5}; [x.end() for x in xs]
    finally:
        if a.keep: print(l.dir, file=sys.stderr)
        else: shutil.rmtree(l.dir, ignore_errors=True)
    print(json.dumps(out))
if __name__ == "__main__": main()
