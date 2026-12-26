"""Development lab for the climb: drives a cielr binary over ACP against a TLS fake model.

Usage: lab.py <binary> <scenario> [--real] [--far [MS]] [--disk] [--pace] [--socket] [--prof PATH] [--strace PATH] [--keep]
Scenarios: start, turn, long, stream, fleet, recorded, search. Prints CPU, memory and times. Not the exam and not the judge.
A binary whose name starts with `ws` runs with CIELR_WEBSOCKET, and the model then speaks OpenAI's WebSocket mode.
--real plays a scenario as Ciel does: its MCP server over HTTP in each activation, one of the user's over stdio, its instructions
before the first prompt, no proxy, a name that cielR has to resolve, and the keys of the real chain. Without it there is no MCP server,
a proxy and P-256 only, which no user has. The servers are this process and a shell script, which no number of cielR's counts.
--far puts the model and Ciel's MCP server a round trip of 20 ms away, or of MS: every byte takes half of that, and those of a new
connection also wait for the round trip of TCP. Measure starts and resumes with and without it, because work that waits for a server
costs nothing next to one on the same machine. In ab.py it is `start+real+far` or `start+real+far=60`. A name lookup stays near.
`recorded` replays how the real provider sent 3 answers on 2026-12-25 (climb/reads): each network read comes at its time, with its bytes
and its number of events. It takes 80 s: a turn with the 3 as tool calls, then 3 turns with them as text, and 3 as thinking. Every idea about streamed
answers shows its gain here, because the provider sends bursts of 1 to 10 reads about every 320 ms, and not 1 piece every 5 ms.
`search` plays ls, find and grep in a project with git's files (search.py). The other scenarios search only a plain folder.
cielR runs on 1 processor. The client and the fake model run on those of the other physical cores, as in the exam, since no provider
shares cielR's. Times from before 2026-12-25 are not comparable: the fake model could run on cielR's processor and held it up there.
"""
import argparse, base64, ctypes, hashlib, http.server, io, itertools, json, os, queue, random, re, shutil, socket, ssl, statistics, struct, subprocess, sys, tempfile, threading, time, uuid
from pathlib import Path
HERE = Path(__file__).resolve().parent
CERTS = Path.home() / ".cache/cielr-climb/certs"
MODEL = "gpt-6-astra"
CPU = int(os.environ.get("LAB_CPU", 0))
W = "alpha beta gamma delta sigma store fetch parse token index queue panic width chunk".split()

def others(cpu):
    """The processors of every physical core but that of `cpu`, or all when there is no other core."""
    core = {c: Path(f"/sys/devices/system/cpu/cpu{c}/topology/core_id").read_text() for c in os.sched_getaffinity(0) | {cpu}}
    return {c for c in core if core[c] != core[cpu]} or set(core)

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

REAL = CERTS.parent / "real"
def real_certs():
    """The chain of api.openai.com: a root with P-384, a middle and a leaf with P-256."""
    if (REAL / "bundle.pem").exists(): return
    REAL.mkdir(parents=True, exist_ok=True)
    def o(*a): subprocess.run(["openssl", *a], cwd=REAL, check=True, capture_output=True)
    k = lambda curve, name: ["-newkey", "ec", "-pkeyopt", f"ec_paramgen_curve:{curve}", "-nodes", "-keyout", f"{name}.key", "-subj", f"/CN=climb {name}"]
    o("req", "-x509", *k("P-384", "root"), "-out", "root.pem", "-days", "3650", "-addext", "keyUsage=critical,keyCertSign")
    for name, above, sha, ext in ("middle", "root", "-sha384", "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign\n"), ("leaf", "middle", "-sha256", "subjectAltName=DNS:api.openai.com\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n"):
        (REAL / "ext").write_text(ext); o("req", *k("P-256", name), "-out", "csr")
        o("x509", "-req", "-in", "csr", "-CA", f"{above}.pem", "-CAkey", f"{above}.key", "-CAcreateserial", "-out", f"{name}.pem", "-days", "3650", sha, "-extfile", "ext")
    (REAL / "chain.pem").write_text((REAL / "leaf.pem").read_text() + (REAL / "middle.pem").read_text())
    (REAL / "resolv.conf").write_text("nameserver 127.0.0.1\n")
    (REAL / "bundle.pem").write_text(Path("/etc/ssl/certs/ca-certificates.crt").read_text() + (REAL / "root.pem").read_text())

def real_network(far):
    """Moves this process, which has 1 thread yet, into a network of its own, where every name is this machine."""
    import fcntl  # Windows, where soak.py also runs, has none.
    libc = ctypes.CDLL(None, use_errno=True)
    def call(f, *a):
        if getattr(libc, f)(*a): raise OSError(ctypes.get_errno(), f"{f}: {os.strerror(ctypes.get_errno())}. Ubuntu 24.04 needs `sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`")
    u, g = os.getuid(), os.getgid(); call("unshare", 0x10000000 | 0x20000 | 0x40000000)  # user, mounts, network
    for f, t in ("setgroups", "deny"), ("uid_map", f"{u} {u} 1"), ("gid_map", f"{g} {g} 1"): Path("/proc/self", f).write_text(t)
    call("mount", b"none", b"/", None, 1 << 18 | 1 << 14, None)  # private
    for f, t in ("resolv.conf", "/etc/resolv.conf"), ("bundle.pem", "/etc/ssl/certs/ca-certificates.crt"): call("mount", bytes(REAL / f), os.path.realpath(t).encode(), None, 1 << 12, None)
    with socket.socket() as s: fcntl.ioctl(s, 0x8914, struct.pack("16sh", b"lo", 1))
    dns = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); dns.bind(("127.0.0.1", 53))
    def names():
        while True:
            q, who = dns.recvfrom(512); end = q.index(b"\0", 12) + 5; a = q[end - 3] == 1
            dns.sendto(q[:2] + b"\x81\x80\0\1\0" + bytes([a]) + b"\0\0\0\0" + q[12:end] + (b"\xc0\x0c\0\1\0\1\0\0\0\x3c\0\4\x7f\0\0\1" if a else b""), who)
    threading.Thread(target=names, daemon=True).start()
    s = http.server.ThreadingHTTPServer(("127.0.0.1", 0 if far else 8931), Tools); s.daemon_threads = True; far and away(8931, s.server_port, far); threading.Thread(target=s.serve_forever, daemon=True).start()

def tool(name): return {"name": name, "description": f"The tool {name}. " + "It says when to call it and what it returns. " * 12, "inputSchema": {"type": "object", "properties": {k: {"type": "string", "description": f"The {k} of the call."} for k in ("query", "thread", "reason")}, "required": ["query"]}}
SAYS = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "lab", "version": "1"}}
CALLED = {"content": [{"type": "text", "text": "It is done."}]}
class Tools(http.server.BaseHTTPRequestHandler):
    """Ciel's MCP server. It lists few tools, and Ciel finds the others with a tool."""
    protocol_version, disable_nagle_algorithm = "HTTP/1.1", True
    def do_POST(self):
        q = json.loads(self.rfile.read(int(self.headers["content-length"])))
        if "id" not in q: return self.say(202, b"")
        r = {"initialize": SAYS, "tools/list": {"tools": [tool(n) for n in ("tool_search", "task_status", "delegate_task", "link_pull_request")]}}.get(q["method"], CALLED)
        self.say(200, b"event: message\ndata: " + json.dumps({"jsonrpc": "2.0", "id": q["id"], "result": r}).encode() + b"\n\n")
    def do_DELETE(self): self.say(200, b"")
    def say(self, status, body):
        self.send_response(status); self.send_header("content-type", "text/event-stream"); self.send_header("mcp-session-id", "lab"); self.send_header("content-length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
# The user's own server. A shell starts in 1 ms, so cielR's times hold no start of Python.
NOTES = f"""while read -r l; do i=${{l#*\\"id\\":}}; i=${{i%%[,\\}}]*}}
case $l in *'"initialize"'*) r='{json.dumps(SAYS)}';; *'"tools/list"'*) r='{json.dumps({"tools": [tool("add_note"), tool("find_notes")]})}';; *'"tools/call"'*) r='{json.dumps(CALLED)}';; *) continue;; esac
printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\\n' "$i" "$r"; done"""
CIEL = {"type": "http", "name": "ciel", "url": "http://127.0.0.1:8931/mcp", "headers": [{"name": "Authorization", "value": "Bearer lab"}, {"name": "t3-tool-exposure", "value": "deferred"}]}
CLIENT = {"fs": {"readTextFile": False, "writeTextFile": False}, "terminal": False, "session": {"notices": {}, "compaction": {}}, "elicitation": {"form": {}}}

def away(port, near, trip, line=None):
    """Listens on `port` for the server on the port `near`, which is a round trip of `trip` seconds away. Returns the port.
    `line`, if there is one, holds the `trip` in its place, and in `up` how many bits a second go to the server, 0 for no limit.
    A real line is slower at the start of each burst, because TCP feels its way up."""
    line = line or {"trip": trip, "up": 0}
    front = socket.create_server(("127.0.0.1", port))
    def carry(a, b, due, sends=False):
        late = queue.SimpleQueue(); free = 0
        def arrive():
            while True:
                at, d = late.get(); time.sleep(max(0, at - time.monotonic()))
                try: b.sendall(d) if d else b.shutdown(socket.SHUT_WR)
                except OSError: d = b""
                if not d: return
        threading.Thread(target=arrive, daemon=True).start(); d = b"."
        while d:
            try: d = a.recv(1 << 16)
            except OSError: d = b""
            half = line["trip"] / 2
            if sends and line["up"]: free = max(free, time.monotonic()) + len(d) * 8 / line["up"]
            due = max(due, free + half, time.monotonic() + half); late.put((due, d))
    def listen():
        while True:
            c, _ = front.accept(); at = time.monotonic(); s = socket.create_connection(("127.0.0.1", near))
            for x in (c, s): x.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            for way in (c, s, at + line["trip"] * 1.5, True), (s, c, 0): threading.Thread(target=carry, args=way, daemon=True).start()
    threading.Thread(target=listen, daemon=True).start(); return front.getsockname()[1]

class Model:
    def __init__(self, think=0.0, piece=0.0, real=False, far=0, up=0, check=False):
        self.real, self.check, self.up, self.shakes, self.whole, self.pieces, self.checked = real, check, 0, 0, 0, 0, 0
        self.think, self.piece, self.script, self.reqs, self.ends, self.opened, self.conns = think, piece, [], [], [], 0, []
        self.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); self.ctx.load_cert_chain(*((REAL / "chain.pem", REAL / "leaf.key") if real else (CERTS / "s.pem", CERTS / "s.key"))); self.ctx.set_alpn_protocols(["http/1.1"])
        self.sock = socket.create_server(("127.0.0.1", 443 if real and not far else 0)); self.port = self.sock.getsockname()[1]
        self.line = {"trip": far, "up": up}
        if far: self.port = away(443 if real else 0, self.port, far, self.line)
        threading.Thread(target=self.accept, daemon=True).start()
    def accept(self):
        while True:
            c, _ = self.sock.accept(); self.opened += 1; threading.Thread(target=self.serve, args=(c,), daemon=True).start()
    def serve(self, c):
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        head = b"\r\n\r\n" if self.real else b""
        while b"\r\n\r\n" not in head:
            d = c.recv(4096)
            if not d: return
            head += d
        if not self.real: c.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
        try: c = self.ctx.wrap_socket(c, server_side=True)
        except OSError: return
        self.joined(c)
        f = c.makefile("rb", 1 << 16)
        while True:
            line = f.readline()
            if not line: return
            h = {}
            while (l := f.readline().strip()): k, _, v = l.decode().partition(":"); h[k.lower()] = v.strip()
            if h.get("upgrade", "").lower() == "websocket" and self.takes(c): return self.socket(c, f, h["sec-websocket-key"], h.get("session-id"))
            if line.startswith(b"HEAD"): c.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"); continue
            if "content-length" in h: body = f.read(int(h["content-length"]))
            else:
                parts = []
                while (n := int(f.readline().split(b";")[0], 16)): parts.append(f.read(n)); f.readline()
                f.readline(); body = b"".join(parts)
            at = time.monotonic(); self.reqs.append((at, len(body), body[-2000:])); self.up += len(body); self.whole += 1
            items = self.next(body[body.index(b',"input":[') + 10:-2], True)
            if items is None: return
            c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"); self.opened_socket(h.get("session-id"))
            if self.think: time.sleep(self.think)
            self.answer(c, items)
    def joined(self, c): self.conns.append(c)
    sockets, greeted_by = False, ()
    def opened_socket(self, session):
        """An answer of a real model lasts longer than its server takes to open a WebSocket, so it waits for that here."""
        end = time.monotonic() + 0.3
        while self.sockets and session not in self.greeted_by and time.monotonic() < end: time.sleep(0.001)
    def pings(self, c):
        """As OpenAI's server, every 20 s."""
        try:
            while True:
                time.sleep(20)
                with c.lock: c.sendall(b"\x89\x04ping")
        except OSError: pass
    def socket(self, c, f, key, session):
        """OpenAI's WebSocket mode, https://developers.openai.com/api/docs/guides/websocket-mode: the socket holds the last response,
        and a request that names it adds to it. With `check` such a request first hears that the response is gone, as after a reconnect,
        and the whole request that cielR then sends has to hold the same settings and, byte for byte, the history put together here."""
        self.shakes += 1; accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
        c.sendall(b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: " + accept + b"\r\n\r\n")
        self.live = c; c.lock = threading.Lock(); threading.Thread(target=self.pings, args=(c,), daemon=True).start()
        try: self.talk(c, f, session)
        finally: self.greeted_by = {*self.greeted_by} - {session}
    def talk(self, c, f, session):
        held = expected = None  # (the response's id, the items that led to it and its own, as they were sent)
        def greeted(): self.greeted_by = {*self.greeted_by, session}
        while (body := message(c, f, greeted)) is not None:
            at = time.monotonic(); body, size = unmasked(body); settings, name, items = create(body); self.up += size
            assert b'"stream"' not in settings, settings[-200:]
            if name:
                assert held and held[0] == name, f"{name} is not the last response, {held and held[0]}"
                if self.check: expected = settings, held[1] + b"," + items; held = None; say(c, {"type": "error", "status": 400, "error": {"type": "invalid_request_error", "code": "previous_response_not_found", "message": f"Previous response with id '{name}' not found.", "param": "previous_response_id"}}); continue
                self.pieces += 1; items = held[1] + b"," + items
            else: self.whole += 1
            if expected:
                assert expected == (settings, items), "the history from the pieces is not the whole request's"; expected = None; self.checked += 1
            self.reqs.append((at, size, items[-2000:])); script = self.next(items, not name)
            if isinstance(script, str):  # What socket.py lets go wrong.
                if script == "close": c.close(); return
                if script == "cut": say(c, {"type": "response.created", "response": {"id": "r", "status": "in_progress"}}); say(c, {"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "m", "role": "assistant", "content": []}}); say(c, {"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "Hel"}); c.close(); return
                say(c, {"type": "error", **json.loads(script)}); held = None; continue
            if self.think: time.sleep(self.think)
            done = self.answer(c, script, say); held = done[0], items + b"".join(b"," + json.dumps(i).encode() for i in done[1])
    def next(self, items, whole): return self.script.pop(0)
    def takes(self, c): return True
    def usage(self, usage): return usage
    def answer(self, c, items, say=lambda c, ev: c.sendall(frame(ev))):
        for ev in events(items, len(self.reqs)):
            if ev["type"].endswith(".delta") and self.piece: time.sleep(self.piece)
            if ev["type"] == "response.completed": self.ends.append(time.monotonic())
            if ev["type"] == "response.completed": ev["response"]["usage"] = self.usage(ev["response"]["usage"])
            say(c, ev)
        return ev["response"]["id"], ev["response"]["output"]

PONGS = []
def message(c, f, greeted=lambda: None):
    """The frames of the next message, masked as they came, None at its end."""
    parts = []
    while True:
        head = f.read(2)
        if len(head) < 2 or head[0] & 15 == 8: return None
        n = head[1] & 127; n = int.from_bytes(f.read(2 if n == 126 else 8), "big") if n > 125 else n
        assert head[1] & 128, "a client masks its frames"
        parts.append((f.read(4), f.read(n)))
        if head[0] & 15 in (9, 10):
            parts, (mask, said) = parts[:-1], parts[-1]
            if head[0] & 15 == 10: PONGS.append(time.monotonic())
            else: c.sendall(bytes([0x8a, len(said)]) + bytes(b ^ mask[i % 4] for i, b in enumerate(said))); greeted()
            continue
        if head[0] & 128: return parts
def unmasked(parts):
    out = [(int.from_bytes(d, "big") ^ int.from_bytes((m * (len(d) // 4 + 1))[:len(d)], "big")).to_bytes(len(d), "big") for m, d in parts]
    return b"".join(out), sum(len(d) for d in out) + 8 * len(out)
def create(body):
    """The settings of a `response.create`, the response it goes on with, and its items."""
    assert body.startswith(b'{"type":"response.create",') and body.endswith(b"]}"), body[:80]
    if m := re.search(rb',"previous_response_id":"([^"]*)","input":\[', body): return body[:m.start()], m[1].decode(), body[m.end():-2]
    settings, _, items = body.partition(b',"input":[{"role":"developer"'); return settings, None, b'{"role":"developer"' + items[:-2]
def say(c, ev):
    with c.lock: c.sendall(message_of(ev))
def message_of(ev):
    d = json.dumps(ev).encode(); n = len(d); return b"\x81" + (bytes([n]) if n < 126 else b"\x7e" + n.to_bytes(2, "big") if n < 65536 else b"\x7f" + n.to_bytes(8, "big")) + d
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
            w = {"type": "function_call", "id": at["item_id"], "call_id": f"c{no}_{i}", "namespace": it.get("from", "cielr"), "name": it["call"], "arguments": a, "status": "completed"}
            yield {"type": "response.output_item.added", **at, "item": {**w, "arguments": ""}}
            for p in cut(a): yield {"type": "response.function_call_arguments.delta", **at, "delta": p}
            yield {"type": "response.function_call_arguments.done", **at, "arguments": a}
        yield {"type": "response.output_item.done", **at, "item": w}; done.append(w)
    yield {"type": "response.completed", "response": {"id": f"r{no}", "status": "completed", "output": done, "usage": {"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 10}, "total_tokens": 1050}}}

class Cut:
    """A TLS connection whose encrypted bytes can go out in parts."""
    def __init__(self, sock, ctx):
        self.sock, self.come, self.go = sock, ssl.MemoryBIO(), ssl.MemoryBIO(); self.tls = ctx.wrap_bio(self.come, self.go, server_side=True); self.step(self.tls.do_handshake)
    def step(self, act, *a):
        while True:
            try: got = act(*a); break
            except ssl.SSLWantReadError: self.flush(); d = self.sock.recv(1 << 16); self.come.write(d) if d else self.come.write_eof()
        self.flush(); return got
    def flush(self): self.go.pending and self.sock.sendall(self.go.read())
    def sendall(self, d): self.tls.write(d); self.flush()
    def sealed(self, d): self.tls.write(d); return self.go.read()
    def makefile(self, *_):
        class Raw(io.RawIOBase):
            def readable(_): return True
            def readinto(_, b):
                try: d = self.step(self.tls.read, len(b))
                except (ssl.SSLError, OSError): d = b""
                b[:len(d)] = d; return len(d)
        return io.BufferedReader(Raw(), 1 << 16)

SEAL = 22  # What TLS 1.3 adds to a record.
class Recorded(Model):
    """The model in a process of its own, so nothing here holds up its times. It notes when each piece of text left."""
    def __init__(self, l, script):
        self.notes = l.dir / "sent.jsonl"; self.notes.touch(); super().__init__(); self.script = script
    def accept(self): pass  # Only in its own process.
    def fork(self):
        self.pid = os.fork()
        if self.pid: return self
        try:
            tls, self.ctx = self.ctx, argparse.Namespace(wrap_socket=lambda c, server_side: Cut(c, tls))
            super().accept()
        finally: os._exit(0)
    def answer(self, c, items):
        evs = list(events([{k: v for k, v in i.items() if k != "as"} for i in items], len(self.reqs))); how = items[0].get("as")
        if not how: return [c.sendall(frame(e)) for e in evs]
        first = next(i for i, e in enumerate(evs) if e["type"].endswith(".delta")); last = max(i for i, e in enumerate(evs) if e["type"].endswith(".delta"))
        whole = "".join(e["delta"] for e in evs[first:last + 1]); reads = [tuple(map(int, r.split())) for r in (HERE / f"reads/turn{how}.txt").read_text().splitlines()]
        n = sum(r[2] for r in reads); pieces = [whole[len(whole) * i // n:len(whole) * (i + 1) // n] for i in range(n)]; assert all(pieces)
        records, upto, i = [], [], 0
        def event(piece, pad): d = b"data: " + json.dumps({**evs[first], "delta": piece, "obfuscation": "x" * pad}).encode() + b"\n\n"; return b"%x\r\n%s\r\n" % (len(d), d)
        # The provider's records do not end where its packets do: a read completes some records, and holds the start of the next.
        least = [SEAL + sum(len(event(p, 0)) + 1 for p in pieces[a:a + r[2]]) for r, a in zip(reads, itertools.accumulate((r[2] for r in reads), initial=0))]
        came = list(itertools.accumulate(r[1] for r in reads)); ends = came[:]
        for k in range(len(ends) - 1, 0, -1): ends[k - 1] = max(min(came[k - 1], ends[k] - least[k]), came[k - 2] + 1 if k > 1 else 1)
        c.sendall(b"".join(map(frame, evs[:first])))  # Before the records are sealed, which are numbered.
        for k, r in enumerate(reads):
            mine = pieces[i:i + r[2]]; i += r[2]; spare = max(0, ends[k] - (ends[k - 1] if k else 0) - least[k]); each, more = divmod(spare, len(mine))
            records.append(c.sealed(b"".join(event(p, each + (j < more)) for j, p in enumerate(mine)))); upto.append(sum(map(len, records)))
        wire = b"".join(records); at, sent, chars, left = time.monotonic(), 0, 0, []
        for k, r in enumerate(reads):
            at += r[0] / 1e6; time.sleep(max(0, at - time.monotonic() - 3e-4))
            while time.monotonic() < at: pass
            to = max(came[k] if k < len(reads) - 1 else len(wire), upto[k]); chars += sum(map(len, pieces[:r[2]])); del pieces[:r[2]]; left.append((time.monotonic(), chars)); c.sock.sendall(wire[sent:to]); sent = max(sent, to)
        end = time.monotonic(); [c.sendall(frame(e)) for e in evs[last + 1:]]
        with open(self.notes, "a") as f: f.write(json.dumps({"kind": evs[first]["type"], "left": left, "end": end}) + "\n")

def recorded(l):
    """CPU, lines, wakes and delays for answers at the pace of the real provider."""
    wrote = {n: l.write() for n in (1, 2, 4)}; text = {n: l.text(5000 if n < 4 else 2100) for n in (1, 2, 4)}
    l.model = Recorded(l, [*([{**w, "as": n}] for n, w in wrote.items()), [{"text": "ok"}], *([{kind: t, "as": n}] for kind in ("text", "think") for n, t in text.items())]).fork(); script = l.model.script
    def switches(pid): return sum(int(re.search(r"^voluntary_ctxt_switches:\s+(\d+)", p.read_text(), re.M)[1]) for p in Path(f"/proc/{pid}/task").glob("*/status"))
    def ask():
        l.model.reqs.append(None); c, w, n = x.cpu(), switches(x.pid), len(x.ups); x.ask(script); at, r = x.wait(); assert r["stopReason"] == "end_turn", r
        time.sleep(.1); return x.cpu() - c, switches(x.pid) - w, x.ups[n:], at
    try:
        x = l.start(); x.new(); out = {}
        cpu, wakes, ups, _ = ask(); out["args"] = {"cpu": cpu, "wakes": wakes, "lines": len(ups)}
        for kind, update in (("text", "agent_message_chunk"), ("think", "agent_thought_chunk")):
            told = [ask() for _ in text]; notes = [json.loads(n) for n in l.model.notes.read_text().splitlines()][-len(told):]; late, firsts, lasts, ends = [], [], [], []
            for (_, _, ups, answered), note, t in zip(told, notes, text.values()):
                got = [(at, u["params"]["update"]["content"]["text"]) for at, u in ups if u["params"]["update"]["sessionUpdate"] == update]
                if kind == "think": assert got.pop()[1] == "\n\n", "the end of the part is missing"
                assert "".join(g for _, g in got) == t, f"the {kind} is another one"
                due, seen, mine = iter(note["left"]), 0, []; sent, upto = next(due)
                for at, g in got:
                    for _ in g:
                        seen += 1
                        while seen > upto: sent, upto = next(due)
                        mine.append((at - sent) * 1e3)
                late += mine; firsts.append(mine[0]); lasts.append(mine[-1]); ends.append((answered - note["end"]) * 1e3)
            late.sort()
            out[kind] = {"cpu": sum(t[0] for t in told), "wakes": sum(t[1] for t in told), "lines": sum(len(t[2]) for t in told), "first_ms": statistics.median(firsts), "last_ms": statistics.median(lasts), "p50_ms": late[len(late) // 2], "p95_ms": late[len(late) * 95 // 100], "max_ms": late[-1], "end_ms": statistics.median(ends)}
        out["cpu"] = x.end(); return out
    finally: os.kill(l.model.pid, 9); os.waitpid(l.model.pid, 0)

def disk():
    """A new folder on a disk. The page cache of /dev/shm takes no reads that never wait, a disk's does."""
    CERTS.parent.mkdir(parents=True, exist_ok=True); d = Path(tempfile.mkdtemp(prefix="disk-", dir=CERTS.parent))
    kind = subprocess.run(["stat", "-f", "-c", "%T", d], capture_output=True, text=True, check=True).stdout.strip()
    if kind in ("tmpfs", "ramfs", "overlayfs"): d.rmdir(); raise SystemExit(f"{CERTS.parent} is on {kind}, not on a disk")
    return d

class Lab:
    real = False
    def __init__(self, a):
        certs(); self.a = a; self.real = getattr(a, "real", False); far = getattr(a, "far", 0) / 1e3
        if self.real: real_certs(); real_network(far)
        self.dir = Path(tempfile.mkdtemp(prefix="climb-", dir="/dev/shm")); (self.dir / "user").mkdir(); (self.dir / "work").mkdir()
        self.bin = self.dir / "cielr"; shutil.copy(a.binary, self.bin)
        if not a.nopin: os.sched_setaffinity(0, others(CPU))  # Before the model's threads start, which inherit it.
        self.rng = random.Random(a.seed); self.model = Model(*((0.2, 0.005) if a.pace else (0, 0)), self.real, far, getattr(a, "up", 0) * 1e6, getattr(a, "check", False))
        self.model.sockets = Path(a.binary).name.startswith("ws")
        ver = subprocess.run([self.bin, "--version"], capture_output=True, text=True).stdout.split()[1]
        home = self.dir / "home"; self.disk = getattr(a, "disk", False) and disk()
        if self.disk: home.symlink_to(self.disk); home = self.disk
        (home / "status").mkdir(parents=True)
        reg = {"id": 1, "client_id": "oaiapp_lab", "subject": "user-lab", "tokens": {"access_token": "t" * 900, "expires_at": int(time.time()) + 90000}, "scopes": ["chatgpt.tokens.use.direct"]}
        (home / "auth.json").write_text(json.dumps({"chatgpt": {"host_id": f"urn:uuid:{uuid.uuid4()}", "current": 1, "registrations": [reg]}}))
        (home / "status/chatgpt.json").write_text(json.dumps({"format": 1, "version": ver, "route": "chatgpt", "builtAtMs": 0, "state": "ready", "claude": {"claudePath": None, "configDir": None}, "detail": "", "checkedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 3600)), "models": [{"id": MODEL, "label": "A", "default": True, "contextWindow": 272000, "efforts": ["low", "medium", "high"], "defaultEffort": "medium", "images": True}]}))
        if self.real: (home / "notes.sh").write_text(NOTES); (home / "mcp.json").write_text(json.dumps({"mcpServers": {"notes": {"command": "/bin/sh", "args": [str(home / "notes.sh")]}}})); (home / "mcp.json").chmod(0o600)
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
    def tools(self):
        """What a real thread also calls: a tool of Ciel's, and one of the user's server that it looks up first."""
        return [[{"call": "task_status", "args": {"query": "1"}, "from": "ciel"}, {"call": "find_tools", "args": {"query": "note"}, "from": "mcp"}], [{"call": "add_note", "args": {"query": "a"}, "from": "notes"}]] if self.real else []
    def start(self):
        env = {"HOME": str(self.dir / "user"), "CIELR_HOME": str((self.dir / "home").resolve()), "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "HTTPS_PROXY": f"http://127.0.0.1:{self.model.port}", "SSL_CERT_FILE": str(CERTS / "bundle.pem")}
        if self.real: del env["HTTPS_PROXY"], env["SSL_CERT_FILE"]
        if Path(self.a.binary).name.startswith("ws"): env["CIELR_WEBSOCKET"] = "on"
        if self.a.prof: env["CIELR_PROF"] = self.a.prof
        cmd = [str(self.bin), "acp", "--route", "chatgpt"]
        if self.a.strace: cmd = ["strace", "-f", "-ttt", *self.strace_options, "-o", self.a.strace, *cmd]
        return Acp(self, cmd, env)
    strace_options = ()
    def before(self):
        """Runs in the child before it becomes cielR."""
        if not self.a.nopin: os.sched_setaffinity(0, {CPU})

class Acp:
    def __init__(self, lab, cmd, env):
        self.lab, self.id, self.ups, self.lines = lab, 0, [], []
        self.t0 = time.monotonic()
        ours, theirs = zip(socket.socketpair(), socket.socketpair()) if getattr(lab.a, "socket", False) else ((), (subprocess.PIPE,) * 2)
        self.p = subprocess.Popen(cmd, env=env, cwd=lab.dir / "work", stdin=theirs[0], stdout=theirs[1], stderr=open(lab.dir / "err", "a"), preexec_fn=lab.before)
        if ours: self.p.stdin, self.p.stdout = ours[0].makefile("wb"), ours[1].makefile("rb"); [s.close() for s in ours + theirs]
        self.pid = self.p.pid
        self.ready = self.call("initialize", {"protocolVersion": 2, "clientInfo": {"name": "t3-code", "version": "0.0.0"}, "clientCapabilities": CLIENT} if lab.real else {"protocolVersion": 1, "clientCapabilities": {}})[1] - self.t0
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
    def servers(self):
        """Those of an activation. Ciel's instructions come with the next prompt."""
        self.told = self.lab.text(12000) if self.lab.real else None; return [CIEL] if self.lab.real else []
    def new(self):
        self.sid = self.call("session/new", {"cwd": str(self.lab.dir / "work"), "mcpServers": self.servers()})[2]["sessionId"]
        self.call("session/set_config_option", {"sessionId": self.sid, "configId": "mode", "value": "full"})
    def resume(self, sid):
        self.sid = sid; s, a, _ = self.call("session/resume", {"sessionId": sid, "cwd": str(self.lab.dir / "work"), "mcpServers": self.servers()}); return s, a
    def ask(self, script, images=0, text=None):
        """Sends a prompt and does not wait. Returns when, and which request of the model is its first."""
        m = self.lab.model; m.script = list(script); first = len(m.reqs); t = text or self.lab.text(250)
        c = [{"type": "text", "text": t}]
        if getattr(self, "told", None): c = [{"type": "text", "text": f"<t3_code_instructions>\n{self.told}\n</t3_code_instructions>\n\n<user_request>\n{t}\n</user_request>"}, {"type": "text", "text": f"<runtime_info>{self.told[:600]}</runtime_info>"}]; self.told = None
        c += [{"type": "image", "mimeType": "image/png", "data": base64.b64encode(b"\x89PNG\r\n\x1a\n" + self.lab.rng.randbytes(700_000)).decode()} for _ in range(images)]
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
    s = [[l.grep(), {"call": "find", "args": {"pattern": "*.rs"}}], [l.read() for _ in range(6)], [l.edit()], [l.edit("src/big.rs")], [l.read(), l.grep()], [l.write()], [l.bash()], [l.edit(), l.read()], [l.grep()], [l.write()], *l.tools()]
    return [[{"think": l.text(l.rng.randrange(80, 350))}, *x] for x in s] + [[{"think": l.text(150)}, {"text": l.text(1500)}]]
def overhead(l, script, sent, answered):
    """The time of the last turn that the model did not spend, without the rounds that run a command."""
    came, ends = [r[0] for r in l.model.reqs[-len(script):]], l.model.ends[-len(script):]
    return came[0] - sent + sum(b - a for a, b, items in zip(ends, came[1:], script) if not any(i.get("call") == "bash" for i in items)) + answered - ends[-1]
def small(l): return [[l.read()], [{"text": l.text(300)}]]
def build_long(l, a, n):
    for i in range(n): a.turn([[{"think": l.text(250)}, l.read()], [{"think": l.text(200)}, l.read(), l.grep()], [{"text": l.text(700)}]], images=1 if i in (3, 11) else 0)

def main():
    p = argparse.ArgumentParser(); p.add_argument("binary"); p.add_argument("scenario"); p.add_argument("--real", action="store_true"); p.add_argument("--far", type=float, nargs="?", const=20, default=0, metavar="MS", help="the servers a round trip away"); p.add_argument("--up", type=float, default=0, metavar="MBIT", help="the line to the model, with --far"); p.add_argument("--check", action="store_true", help="compare the history that a WebSocket puts together with whole requests"); p.add_argument("--disk", action="store_true", help="cielR's home on a disk instead of /dev/shm"); p.add_argument("--pace", action="store_true"); p.add_argument("--prof"); p.add_argument("--strace"); p.add_argument("--keep", action="store_true"); p.add_argument("--seed", default="1"); p.add_argument("--nopin", action="store_true"); p.add_argument("--socket", action="store_true", help="a socket pair for stdin and one for stdout, as Node gives its children, in place of pipes"); p.add_argument("--smaps"); p.add_argument("--turns", type=int, default=30)
    sys.setswitchinterval(0.0002)  # Else the client's thread holds up the model's for 5 ms, and that counts as cielR's time.
    a = p.parse_args(); l = Lab(a); out = {}
    try:
        if a.scenario == "start":
            rs = []
            for _ in range(10):
                x = l.start(); x.new(); s, r, e = x.turn([[{"text": l.text(150)}]]); rs.append({"ready": x.ready * 1e3, "first_req": (r - x.t0) * 1e3, "prompt_to_req": (r - s) * 1e3, "cpu": x.cpu(), "pss": x.mem()["pss"]}); x.end()
            out = {k: round(statistics.median(r[k] for r in rs), 3) for k in rs[0]}
        elif a.scenario == "turn":
            x = l.start(); x.new(); time.sleep(.3); out["empty"] = x.mem(); c0 = x.cpu(); script = coding(l); s, r, e = x.turn(script); out["turn_ms"] = (e - s) * 1e3; out["overhead_ms"] = overhead(l, script, s, e) * 1e3; out["turn_cpu"] = x.cpu() - c0; time.sleep(.3); out["after"] = x.mem(); u = x.usersys(); out["user_sys"] = u
            if a.smaps: shutil.copy(f"/proc/{x.pid}/smaps", a.smaps)
            out["cpu"] = x.end(); out["updates"] = len(x.ups)
        elif a.scenario == "long":
            b = l.start(); b.new(); build_long(l, b, a.turns); out["build_cpu"] = b.cpu(); out["build_us"] = b.usersys(); b.end(); out["mb"] = sum(r[1] for r in l.model.reqs) / 1e6
            x = l.start(); s, at = x.resume(b.sid); out["resume_ms"] = (at - s) * 1e3; _, r, _ = x.turn(small(l)); out["resume_first_req"] = (r - s) * 1e3; x.turn(small(l)); time.sleep(.3); out["loaded"] = x.mem()
            if a.smaps: shutil.copy(f"/proc/{x.pid}/smaps", a.smaps)
            out["cpu"] = x.end()
        elif a.scenario == "late":  # A coding turn of a thread that is long already, with --far and --up only during that turn.
            line = l.model.line; far = dict(line); line.update(trip=0, up=0); x = l.start(); x.new(); build_long(l, x, a.turns); time.sleep(.5); line.update(far); m = l.model; up, c0 = m.up, x.cpu(); script = coding(l)
            s, r, e = x.turn(script); out = {"turn_ms": (e - s) * 1e3, "overhead_ms": overhead(l, script, s, e) * 1e3, "first_req_ms": (r - s) * 1e3, "turn_cpu": x.cpu() - c0, "turn_mb": (m.up - up) / 1e6}; time.sleep(.3); out["after"] = x.mem(); x.end()
        elif a.scenario == "stream":
            x = l.start(); x.new(); l.model.piece = 0.005; c0 = x.cpu(); x.turn([[{"text": l.text(6000)}]]); n = len(x.ups); out = {"cpu": x.cpu() - c0, "updates": n, "us_per_piece": (x.cpu() - c0) * 1e3 / n}
            c0 = x.cpu(); w = l.write(); x.turn([[w], [{"text": "ok"}]]); k = len(cut(json.dumps(w["args"]))); out["args_us_per_piece"] = (x.cpu() - c0) * 1e3 / k; x.end()
        elif a.scenario == "recorded": out = recorded(l)
        elif a.scenario == "search": import search; out = search.search(l, (HERE / "reads/node.gitignore").read_text())
        elif a.scenario == "fleet":
            xs = []
            for _ in range(5): x = l.start(); x.new(); x.turn([[l.read()], [l.bash()], *l.tools(), [{"text": l.text(300)}]]); x.turn(small(l)); xs.append(x)
            time.sleep(.4); ms = [x.mem() for x in xs]; out = {"each_pss": sum(m["pss"] for m in ms) / 5, "each_anon": sum(m["anon"] for m in ms) / 5, "each_rss": sum(m["rss"] for m in ms) / 5, "cpu": sum([x.end() for x in xs])}
    finally:
        if a.keep: print(l.dir, file=sys.stderr)
        else: [shutil.rmtree(d, ignore_errors=True) for d in (l.dir, l.disk) if d]
    m = l.model; out["net"] = {"up_mb": m.up / 1e6, "connections": m.opened, "sockets": m.shakes, "whole": m.whole, "pieces": m.pieces}
    if a.check: out["checked"] = m.checked
    print(json.dumps(out))
if __name__ == "__main__": main()
