"""Plays cielR against a fake provider that notes every connection. A network of its own, needs root."""
import ctypes, json, os, re, shutil, signal, socket, ssl, struct, subprocess, sys, tempfile, threading, time, uuid, http.server
from pathlib import Path
R = Path("/dev/shm/review101"); C = R / "certs"; HOST = "api.openai.com"
BIN = Path("/home/user/w/review101/bin")
def alone():
    if os.environ.get("ALONE"): subprocess.run(["ip", "link", "set", "lo", "up"], check=True); return
    os.environ["ALONE"] = "1"; os.execvp("unshare", ["unshare", "-m", "-n", sys.executable, *sys.argv])
def certs():
    if (C / "bundle.pem").exists(): return
    C.mkdir(parents=True)
    def o(*a): subprocess.run(["openssl", *a], cwd=C, check=True, capture_output=True)
    k = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    o("req", "-x509", *k, "-keyout", "ca.key", "-out", "ca.pem", "-days", "3650", "-subj", "/CN=review CA", "-addext", "keyUsage=critical,keyCertSign")
    o("req", *k, "-keyout", "s.key", "-out", "s.csr", "-subj", "/CN=" + HOST)
    (C / "ext").write_text(f"subjectAltName=DNS:{HOST},DNS:auth.openai.com,DNS:localhost\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
    o("x509", "-req", "-in", "s.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "s.pem", "-days", "3650", "-extfile", "ext")
    (C / "bundle.pem").write_text(Path("/etc/ssl/certs/ca-certificates.crt").read_text() + (C / "ca.pem").read_text())
def hello(d):
    """What a ClientHello holds: its random, key shares, and the ticket it uses."""
    p = 9 + 2; rnd = d[p:p + 32]; p += 32; p += 1 + d[p]; p += 2 + struct.unpack(">H", d[p:p + 2])[0]; p += 1 + d[p]
    end = p + 2 + struct.unpack(">H", d[p:p + 2])[0]; p += 2; out = {"random": rnd.hex()[:12], "psk": None, "share": []}
    while p < end:
        t, n = struct.unpack(">HH", d[p:p + 4]); b = d[p + 4:p + 4 + n]; p += 4 + n
        if t == 51:
            q = 2
            while q < len(b): g, m = struct.unpack(">HH", b[q:q + 4]); out["share"].append((g, b[q + 4:q + 4 + m].hex()[-12:])); q += 4 + m
        if t == 41: m = struct.unpack(">H", b[2:4])[0]; out["psk"] = b[4:4 + m].hex()[-12:]
    return out
class Provider:
    def __init__(self, tls13=True, port=443, proxy=False, dead=False, connect_wait=0, hello_wait=0, idle=None):
        self.ev, self.reqs, self.script, self.proxy, self.connect_wait, self.hello_wait, self.idle = [], [], [], proxy, connect_wait, hello_wait, idle
        self.answer_connect = b"HTTP/1.1 200 OK\r\n\r\n"; self.lock = threading.Lock(); self.n = 0; self.token_wait = 0
        self.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); self.ctx.load_cert_chain(C / "s.pem", C / "s.key"); self.ctx.set_alpn_protocols(["http/1.1"])
        self.sock = socket.create_server(("::", port), family=socket.AF_INET6, dualstack_ipv6=True); self.port = self.sock.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()
    def note(self, n, what, **k):
        with self.lock: self.ev.append((time.monotonic(), n, what, k))
    def accept(self):
        while True:
            try: c, _ = self.sock.accept()
            except OSError: return
            self.n += 1; self.note(self.n, "tcp"); threading.Thread(target=self.run, args=(c, self.n), daemon=True).start()
    def run(self, c, n):
        try: self.serve(c, n)
        except ConnectionResetError: self.note(n, "reset")
        except ssl.SSLEOFError: self.note(n, "cut")
        except (OSError, ValueError) as e: self.note(n, "error", e=str(e)[:80])
        finally: c.close()
    def serve(self, c, n):
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        if self.proxy:
            h = b""
            while b"\r\n\r\n" not in h:
                d = c.recv(1)
                if not d: return self.note(n, "end")
                h += d
            self.note(n, "connect", auth=b"proxy-authorization" in h.lower()); time.sleep(self.connect_wait)
            c.sendall(self.answer_connect)
            if b" 200 " not in self.answer_connect: return
        d = b""
        while len(d) < 5 or len(d) < 5 + struct.unpack(">H", d[3:5])[0]:
            e = c.recv(8192, socket.MSG_PEEK)
            if len(e) == len(d): self.note(n, "end"); return
            d = e
        self.note(n, "hello", **hello(d)); time.sleep(self.hello_wait)
        c = self.ctx.wrap_socket(c, server_side=True, suppress_ragged_eofs=False); self.note(n, "tls", reused=c.session_reused)
        if self.idle: c.settimeout(self.idle)
        f = c.makefile("rb", 1 << 16)
        while True:
            try: line = f.readline()
            except (TimeoutError, ssl.SSLEOFError) as e: return self.note(n, "idle closed" if isinstance(e, TimeoutError) else "cut")
            if not line: return self.note(n, "close_notify")
            h = {}
            while (l := f.readline().strip()): k, _, v = l.decode().partition(":"); h[k.lower()] = v.strip()
            if "content-length" in h: body = f.read(int(h["content-length"]))
            elif "chunked" in h.get("transfer-encoding", ""):
                body = b""
                while (m := int(f.readline().split(b";")[0], 16)): body += f.read(m); f.readline()
                f.readline()
            else: body = b""
            self.note(n, "request", line=line.decode().split()[1], bytes=len(body), auth=h.get("authorization", "")[-8:]); self.reqs.append((line.decode(), h, body))
            if b"oauth" in line or b"token" in line:
                time.sleep(self.token_wait); t = json.dumps({"access_token": "n" * 900, "refresh_token": "r2", "expires_in": 90000, "token_type": "Bearer", "scope": "chatgpt.tokens.use.direct"}).encode()
                c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: %d\r\n\r\n" % len(t) + t); continue
            if not line.startswith(b"POST"): c.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"); continue
            c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            it = self.script.pop(0) if self.script else None
            if it and "wait" in it: time.sleep(it["wait"])
            i = len(self.reqs); w = {"type": "message", "id": f"m{i}", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Done.", "annotations": []}]}
            if it and "call" in it: w = {"type": "function_call", "id": f"m{i}", "call_id": f"c{i}", "namespace": "cielr", "name": it["call"], "arguments": json.dumps(it["args"]), "status": "completed"}
            for ev in ({"type": "response.created", "response": {"id": f"r{i}", "status": "in_progress"}}, {"type": "response.output_item.done", "output_index": 0, "item": w}, {"type": "response.completed", "response": {"id": f"r{i}", "status": "completed", "output": [w], "usage": {"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 10}, "total_tokens": 1050}}}):
                d = f"event: {ev['type']}\ndata: {json.dumps(ev)}\n\n".encode(); c.sendall(b"%x\r\n%s\r\n" % (len(d), d))
            c.sendall(b"0\r\n\r\n")
    def close(self):
        try: self.sock.shutdown(socket.SHUT_RDWR)
        except OSError: pass
        self.sock.close()
class Home:
    def __init__(self, binary, expires=90000, sign_in=True, refresh=True):
        self.dir = Path(tempfile.mkdtemp(dir=R)); self.home = self.dir / "home"; self.work = self.dir / "work"; self.bin = BIN / binary
        for d in ("home/status", "user", "work"): (self.dir / d).mkdir(parents=True)
        self.home.chmod(0o700); self.auth(expires, sign_in, refresh); (self.work / "AGENTS.md").write_text("# Rules\nBe brief.\n")
        m = {"id": "gpt-6-astra", "label": "A", "default": True, "contextWindow": 272000, "efforts": ["low", "medium", "high"], "defaultEffort": "medium", "images": True}
        (self.home / "status/chatgpt.json").write_text(json.dumps({"format": 1, "version": "0.1.0", "route": "chatgpt", "builtAtMs": 0, "state": "ready", "claude": {"claudePath": None, "configDir": None}, "detail": "", "checkedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 3600)), "models": [m]}))
        self.env = {"HOME": str(self.dir / "user"), "CIELR_HOME": str(self.home), "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "SSL_CERT_FILE": str(C / "bundle.pem")}
    def auth(self, expires=90000, sign_in=True, refresh=True, token="t"):
        reg = {"id": 1, "client_id": "oaiapp_lab", "subject": "user-lab", "tokens": {"access_token": token * 900, "expires_at": int(time.time()) + expires, **({"refresh_token": "r1"} if refresh else {})}, "scopes": ["chatgpt.tokens.use.direct"]}
        t = self.home / "auth.tmp"; t.write_text(json.dumps({"chatgpt": {"host_id": f"urn:uuid:{uuid.uuid4()}", "current": 1 if sign_in else None, "registrations": [reg] if sign_in else []}})); t.chmod(0o600); t.rename(self.home / "auth.json")
    def start(self, wrap=(), **env): return Acp(self, wrap, {**self.env, **env})
    def drop(self): shutil.rmtree(self.dir, ignore_errors=True)
class Acp:
    def __init__(self, h, wrap, env):
        self.h, self.id, self.answers, self.ups, self.news, self.over = h, 0, {}, [], threading.Condition(), False
        self.t0 = time.monotonic(); self.p = subprocess.Popen([*wrap, str(h.bin), "acp", "--route", "chatgpt"], env=env, cwd=h.work, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(h.dir / "err", "a")); self.pid = self.p.pid
        threading.Thread(target=self.read, daemon=True).start()
        self.call("initialize", {"protocolVersion": 1, "clientCapabilities": {"session": {"notices": {}, "compaction": {}}}})
    def read(self):
        for l in self.p.stdout:
            j = json.loads(l); at = time.monotonic()
            with self.news:
                if "method" in j: self.ups.append((at, j))
                else: self.answers[j["id"]] = (at, j)
                self.news.notify_all()
        with self.news: self.over = True; self.news.notify_all()
    def line(self, m, params, note=False):
        j = {"jsonrpc": "2.0", "method": m, "params": params}
        if not note: self.id += 1; j["id"] = self.id
        return json.dumps(j).encode() + b"\n"
    def write(self, *lines): self.p.stdin.write(b"".join(lines)); self.p.stdin.flush(); return time.monotonic()
    def wait(self, i, limit=100):
        with self.news:
            if not self.news.wait_for(lambda: i in self.answers or self.over, limit): return time.monotonic(), {"error": {"message": "NO ANSWER"}}
            return self.answers.pop(i, (time.monotonic(), {"error": {"message": "ENDED"}}))
    def call(self, m, params, limit=100): self.write(self.line(m, params)); return self.wait(self.id, limit)
    def new(self, servers=()):
        at, j = self.call("session/new", {"cwd": str(self.h.work), "mcpServers": list(servers)}); self.made = j
        self.sid = j.get("result", {}).get("sessionId"); return self.sid
    def prompt(self, text="Say hello.", sid=None, more=()): return self.line("session/prompt", {"sessionId": sid or self.sid, "prompt": [{"type": "text", "text": text}, *more]})
    def cancel(self, sid=None): return self.line("session/cancel", {"sessionId": sid or self.sid}, True)
    def ask(self, text="Say hello.", limit=100, **k):
        s = self.write(self.prompt(text, **k)); at, j = self.wait(self.id, limit); return round((at - s) * 1e3, 1), got(j)
    def end(self, limit=15):
        s = time.monotonic(); self.p.stdin.close()
        try: self.p.wait(limit)
        except subprocess.TimeoutExpired: self.p.kill(); self.p.wait(); return "KILLED"
        return round((time.monotonic() - s) * 1e3, 1)
def got(j): return j["result"].get("stopReason", "ok") if "result" in j else "error: " + (j["error"].get("message", "") + " " + json.dumps(j["error"].get("data", "")))[:400]
def hosts(*addresses, dns="127.0.0.1"):
    d = R / "etc"; d.mkdir(exist_ok=True, parents=True); (d / "hosts").write_text("127.0.0.1 localhost\n" + "".join(f"{x} {HOST}\n" for x in addresses)); (d / "resolv.conf").write_text(f"nameserver {dns}\n")
    if not os.path.ismount("/etc/hosts"):
        for f in ("hosts", "resolv.conf"): subprocess.run(["mount", "--bind", d / f, os.path.realpath("/etc/" + f)], check=True)
def delay(ms): subprocess.run(["tc", "qdisc", "replace", "dev", "lo", "root", "netem", "delay", f"{ms}ms"], check=True) if ms else subprocess.run(["tc", "qdisc", "del", "dev", "lo", "root"], capture_output=True)
def brief(ev, t):
    out = {}
    for at, n, what, k in ev: out.setdefault(n, []).append(f"{what}@{(at - t) * 1e3:.1f}" + ("+psk" if k.get("psk") else "") + (f"({k['auth']})" if what == "connect" else ""))
    return " | ".join(" ".join(v) for v in out.values())
def begin(): R.mkdir(exist_ok=True); alone(); certs(); hosts("127.0.0.1")
