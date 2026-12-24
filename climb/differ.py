"""Finds behavior in which 2 cielR binaries differ: plays the same random session against both and compares all that the
model, an MCP server, the client and the disk see.

Usage: differ.py <binary A> <binary B> [--seeds N] [--seed FIRST] [--only NAME,...] [--jobs 1] [--list] [--keep DIR]

A case is a function `case_<name>(w)` that plays a session against a `World`. Its choices come from `w.rng`, so a seed
always plays the same session. `--only` takes names of cases, with `*`. A case marked slow runs only for the first seed,
unless `--only` names it, and one marked manual only when `--only` names it. `--list` prints them.

Each play runs in namespaces of its own (Linux only, no root needed): no network but a loopback, on which the providers'
host names lead to the fake server, an empty /tmp and /home, and process ids from 1. So paths, ports and process ids are
the same in both plays, and no request can reach a provider. What is left to normalize is in `normal`, each with its reason.

When A and B differ, both play again. A difference counts when B did something A never did in `TRIES` plays. Else it is
reported as unsteady, and does not fail the run. Exits with 1 on a difference, and with 2 when a play broke.
"""
import argparse, base64, binascii, collections, copy, ctypes, difflib, faulthandler, fcntl, fnmatch, hashlib, inspect, json, os, pickle, random, re
import select, selectors, shutil, signal, socket, ssl, stat, struct, subprocess, sys, tempfile, threading, time, traceback, zlib
from pathlib import Path

TRIES = 4
ROOT = Path("/tmp/w")
HOME, USER, WORK, OTHER, BIN, TLS = (ROOT / n for n in ("home", "user", "work", "other", "bin", "tls"))
PROXY, TLS_PROXY, MCP, MCP_TLS = 3128, 3129, 8931, 8932
HOSTS = ["api.openai.com", "auth.openai.com", "chatgpt.com", "api.anthropic.com"]
MODELS = {"chatgpt": ["gpt-6-astra", "gpt-6-luna"], "openai": ["gpt-6-sol", "gpt-6-luna"], "anthropic": ["claude-opus-5-6", "claude-haiku-5-5"]}
KEYS = {"openai": "OPENAI_API_KEY", "anthropic": "ANTHROPIC_API_KEY"}
ALONE = {"bash", "bash_stop", "edit", "write", "ask_user", "todo_write", "propose_plan"}  # calls that run next to no other
WAIT = 60
PLAY_LIMIT = 600

# ---------------------------------------------------------------------------------------------------------------------
# The sealed world
# ---------------------------------------------------------------------------------------------------------------------

libc = ctypes.CDLL(None, use_errno=True)

def sys_call(name, *args):
    if getattr(libc, name)(*args) != 0:
        raise OSError(ctypes.get_errno(), f"{name}{args}: {os.strerror(ctypes.get_errno())}")

def mount(source, target, kind=None, flags=0, data=None):
    sys_call("mount", *(a and str(a).encode() for a in (source, target, kind)), flags, data and data.encode())

def seal(files):
    """Turns this process, the first of its process namespace, into the sealed world. `files` go to /tmp/net."""
    BIND, PRIVATE = 4096, (1 << 18) | 16384
    libc.prctl(1, signal.SIGKILL)  # when the parent dies
    mount("none", "/", None, PRIVATE)
    mount("proc", "/proc", "proc")
    hosts = "127.0.0.1 localhost " + " ".join(HOSTS) + "\n"
    mount("tmpfs", "/tmp", "tmpfs", 0, "mode=1777,size=3g")
    net = Path("/tmp/net"); net.mkdir()
    for name, data in {**files, "hosts": hosts.encode(), "resolv.conf": b"nameserver 127.0.0.1\noptions timeout:1 attempts:1\n"}.items():
        (net / name).write_bytes(data)
    for name, over in [("hosts", "/etc/hosts"), ("resolv.conf", "/etc/resolv.conf"), ("system.pem", "/etc/ssl/certs/ca-certificates.crt")]:
        mount(net / name, os.path.realpath(over), None, BIND)
    mount("tmpfs", "/home", "tmpfs", 0, "mode=755")
    with socket.socket() as s:
        fcntl.ioctl(s, 0x8914, struct.pack("16sh", b"lo", 1 | 64))  # SIOCSIFFLAGS, IFF_UP | IFF_RUNNING

def in_child(job, files):
    """Runs `job` in a sealed process. Returns the end of a pipe that will hold its pickled result."""
    out, into = os.pipe()
    pid = os.fork()
    if pid:
        os.close(into)
        return out, pid
    try:
        os.close(out); os.setsid()
        uid, gid = os.getuid(), os.getgid()
        sys_call("unshare", 0x10000000 | 0x20000 | 0x40000000 | 0x20000000 | 0x8000000)  # user, mount, net, pid, ipc
        for name, text in [("setgroups", "deny"), ("uid_map", f"{uid} {uid} 1"), ("gid_map", f"{gid} {gid} 1")]:
            Path("/proc/self", name).write_text(text)
        first = os.fork()
        if first:
            os.close(into); os.waitpid(first, 0); os._exit(0)
        try:
            faulthandler.dump_traceback_later(PLAY_LIMIT, exit=True)
            seal(files); result = job()
        except BaseException:
            result = {"broken": [traceback.format_exc()]}
        with os.fdopen(into, "wb") as f: pickle.dump(result, f)
    except BaseException:
        traceback.print_exc()
    os._exit(0)

def certificates():
    """A CA the system trusts, 1 it does not know, and the server certificates that the cases need, as files of /tmp/net."""
    with tempfile.TemporaryDirectory() as d:
        def run(*a): subprocess.run(["openssl", *a], cwd=d, check=True, capture_output=True)
        key = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
        for ca in ("ca", "stranger"):
            run("req", "-x509", *key, "-keyout", f"{ca}.key", "-out", f"{ca}.pem", "-days", "3650", "-subj", f"/CN=differ {ca}",
                "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign")
        names = "subjectAltName=" + ",".join(f"DNS:{h}" for h in [*HOSTS, "localhost"]) + ",IP:127.0.0.1"
        for name, ca, alt, days in [("good", "ca", names, 3650), ("unknown", "stranger", names, 3650), ("wrong", "ca", "subjectAltName=DNS:example.org", 3650), ("expired", "ca", names, -1)]:
            Path(d, "ext").write_text(f"{alt}\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
            run("req", *key, "-keyout", f"{name}.key", "-out", "csr", "-subj", "/CN=differ")
            if days > 0: run("x509", "-req", "-in", "csr", "-CA", f"{ca}.pem", "-CAkey", f"{ca}.key", "-CAcreateserial", "-out", f"{name}.pem", "-days", str(days), "-extfile", "ext")
            else:
                Path(d, "index").write_text(""); Path(d, "serial").write_text("77\n")
                Path(d, "conf").write_text("[ca]\ndefault_ca=c\n[c]\ndatabase=index\nserial=serial\nnew_certs_dir=.\ndefault_md=sha256\npolicy=p\n[p]\ncommonName=supplied\n")
                run("ca", "-batch", "-config", "conf", "-in", "csr", "-cert", f"{ca}.pem", "-keyfile", f"{ca}.key", "-out", f"{name}.pem", "-notext", "-startdate", "200101000000Z", "-enddate", "210101000000Z", "-extfile", "ext")
        files = {p.name: p.read_bytes() for p in Path(d).iterdir() if p.suffix in (".pem", ".key")}
        return {**files, "system.pem": files["ca.pem"]}

# ---------------------------------------------------------------------------------------------------------------------
# The fake provider, proxy and MCP server
# ---------------------------------------------------------------------------------------------------------------------

class Tls:
    """TLS as a server on any stream, also on another `Tls`. Each `sendall` becomes records of its own. Keeps the client's
    first message, `hello`."""
    def __init__(self, raw, context):
        self.raw, self.hello, self.open = raw, b"", False
        self.into, self.out = ssl.MemoryBIO(), ssl.MemoryBIO()
        self.tls = context.wrap_bio(self.into, self.out, server_side=True)
        self.pump(self.tls.do_handshake); self.open = True
    def pump(self, act, *args):
        while True:
            try: result = act(*args)
            except ssl.SSLWantReadError: pass
            except ssl.SSLError: self.flush(); raise
            else: self.flush(); return result
            self.flush()
            data = self.raw.recv(65536)
            if not data: raise EOFError
            if not self.open: self.hello += data
            self.into.write(data)
    def flush(self):
        if self.out.pending: self.raw.sendall(self.out.read())
    def recv(self, n):
        try: return self.pump(self.tls.read, n)
        except (ssl.SSLZeroReturnError, ssl.SSLEOFError, EOFError): return b""
    def sendall(self, data): self.pump(self.tls.write, data)
    def close(self, how):
        if how == "notify":
            try: self.tls.unwrap()
            except ssl.SSLError: pass
            self.flush()
        self.raw.close(how)

class Plain:
    def __init__(self, sock):
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); self.sock = sock
    def recv(self, n): return self.sock.recv(n)
    def sendall(self, data): self.sock.sendall(data)
    def close(self, how):
        if how == "reset": self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        else:
            try: self.sock.shutdown(socket.SHUT_WR)
            except OSError: pass
        self.sock.close()

class Reader:
    def __init__(self, stream): self.stream, self.rest = stream, b""
    def more(self):
        data = self.stream.recv(65536)
        if not data: raise EOFError
        self.rest += data
    def until(self, mark):
        while mark not in self.rest: self.more()
        head, _, self.rest = self.rest.partition(mark)
        return head
    def exactly(self, n):
        parts, have = [self.rest[:n]], min(n, len(self.rest)); self.rest = self.rest[n:]
        while have < n:
            data = self.stream.recv(65536)
            if not data: raise EOFError
            parts.append(data[:n - have]); self.rest = data[n - have:]; have += len(parts[-1])
        return b"".join(parts)

class Reply:
    """One answer. `parts` of the body are bytes, each sent in a write of its own, and marks: ("hold", label) waits until the
    client heard all that was sent and notes that point in its messages, ("gate", event) waits for the case, ("sleep", s),
    ("hang",) sends nothing more, ("cut", how) ends the connection there. The last `tail` parts and the end of the body go out
    in 1 write, so whether the next request finds the connection free does not depend on the clock."""
    def __init__(self, parts=(), code=200, headers=(), framing="chunked", kind="text/event-stream", cuts=None, before=(), read="all", end="keep", tail=0):
        self.parts, self.code, self.headers, self.framing, self.kind = list(parts), code, list(headers), framing, kind
        self.cuts, self.before, self.read, self.end, self.tail = cuts, before, read, end, tail
    def wire(self):
        """The writes and marks of the whole answer, its head first."""
        size = sum(len(p) for p in self.parts if isinstance(p, bytes))
        framing = {"chunked": ["transfer-encoding: chunked"], "length": [f"content-length: {size}"], "close": ["connection: close"]}[self.framing]
        head = "\r\n".join([f"HTTP/1.1 {self.code} Scripted", f"content-type: {self.kind}", *framing, *(f"{k}: {v}" for k, v in self.headers)]) + "\r\n\r\n"
        out = [head.encode()]
        for part in self.parts:
            if isinstance(part, bytes) and self.framing == "chunked": part = b"%x\r\n%s\r\n" % (len(part), part) if part else b""
            out.append(part)
        if self.framing == "chunked": out.append(b"0\r\n\r\n")
        keep = len(out) - self.tail - (self.framing == "chunked"); last = b"".join(out[keep:]) if self.tail else b""
        if self.tail: out = out[:keep]
        merged = []
        for part in out:
            whole = isinstance(part, bytes) and merged and isinstance(merged[-1], bytes) and (self.cuts or part.startswith(b"0\r\n"))
            if whole: merged[-1] += part
            else: merged.append(part)
        if self.cuts:
            merged = [piece for part in merged for piece in (cut_at(part, self.cuts) if isinstance(part, bytes) else [part])]
        return [p for p in [*merged, last] if p != b""]

def cut_at(data, sizes):
    """`data` in pieces of the sizes, again and again."""
    out, at, n = [], 0, 0
    while at < len(data): step = sizes[n % len(sizes)]; out.append(data[at:at + step]); at += step; n += 1
    return out

def json_reply(code, body, headers=(), **more):
    return Reply([body if isinstance(body, bytes) else json.dumps(body).encode()], code, headers, "length", "application/json", **more)

class Server:
    def __init__(self, world):
        self.world, self.lock = world, threading.Lock()
        self.replies = collections.defaultdict(collections.deque)  # by kind of request, or by (kind, session)
        self.requests, self.connections, self.cert, self.tls12, self.handlers = [], [], "good", False, {}
        self.proxy_answer = b"HTTP/1.1 200 Connection established\r\n\r\n"
        self.listening = {}
        for port in (443, 80, PROXY, TLS_PROXY, MCP, MCP_TLS): self.listen(port)
    def listen(self, port):
        sock = socket.create_server(("127.0.0.1", port), backlog=64); self.listening[port] = sock
        threading.Thread(target=self.accept, args=(port, sock), daemon=True).start()
    def refuse(self, port):
        sock = self.listening.pop(port); sock.shutdown(socket.SHUT_RDWR); sock.close()
    def accept(self, port, sock):
        while True:
            try: c, _ = sock.accept()
            except OSError: return
            with self.lock:
                record = {"port": port, "log": [], "at": time.monotonic()}; self.connections.append(record)
            threading.Thread(target=self.guard, args=(port, Plain(c), record), daemon=True).start()
    def guard(self, port, stream, record):
        try: self.connection(port, stream, record)
        except (EOFError, OSError, ssl.SSLError) as error:
            if isinstance(error, ssl.SSLError): record["log"].append(f"TLS broke: {error}")
        except Exception: self.world.note("the fake server broke: " + traceback.format_exc())
    def context(self):
        c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); c.load_cert_chain(f"/tmp/net/{self.cert}.pem", f"/tmp/net/{self.cert}.key")
        c.set_alpn_protocols(["h2", "http/1.1"] if self.world.offers_h2 else ["http/1.1"])
        if self.tls12: c.maximum_version = ssl.TLSVersion.TLSv1_2
        return c
    def connection(self, port, stream, record):
        if port in (TLS_PROXY, MCP_TLS, 443): stream = self.secure(stream, record)
        reader = Reader(stream)
        if port in (PROXY, TLS_PROXY):
            head = reader.until(b"\r\n\r\n"); record["log"].append(text_of(head))
            if not head.startswith(b"CONNECT"): return stream.sendall(b"HTTP/1.1 400 No\r\ncontent-length: 0\r\n\r\n")
            answer = self.proxy_answer
            if answer is None: return self.wait_for_end(stream)
            stream.sendall(answer)
            if b" 200" not in answer[:13]: return stream.close("eof")
            if self.world.silent_tls: return self.wait_for_end(stream)
            stream = self.secure(stream, record); reader = Reader(stream)
        while self.answer(port, stream, reader, reader.until(b"\r\n\r\n"), record): pass
    def secure(self, stream, record):
        if self.world.offers_h2 is None: raise EOFError
        try: tls = Tls(stream, self.context())
        except ssl.SSLError as error: record["log"].append(f"TLS failed: {error.reason}"); raise EOFError
        record["log"].append(hello(tls.hello) + f" -> {tls.tls.version()} {tls.tls.selected_alpn_protocol()}")
        return tls
    def wait_for_end(self, stream):
        """The client closes the connection, or the case ends."""
        try:
            while stream.recv(65536): pass
        except (OSError, ssl.SSLError): pass
    def answer(self, port, stream, reader, head, connection):
        line, *headers = text_of(head).split("\r\n")
        fields = {k.lower(): v.strip() for k, _, v in (h.partition(":") for h in headers)}
        request = {"port": port, "line": line, "headers": headers, "reused": connection["at"] < self.world.fresh if self.world.fresh else None, "session": fields.get("session-id", ""), "body": None, "log": [], "at": time.monotonic()}
        self.world.fresh = None; early = None
        if line.startswith("POST") and port not in (MCP, MCP_TLS):
            with self.lock:
                queue = self.queue("model", request["session"])
                if queue and queue[0].read not in ("all", "slow"): early = queue.popleft()
        if early:
            with self.lock: self.requests.append(request)
            request["kind"], request["log"] = "model", [f"answered after {early.read} bytes of the body"]
            reader.exactly(early.read) if early.read else None
            for part in early.wire(): stream.sendall(part)
            if early.end == "keep":
                try: self.body(reader, fields, 0)
                except (EOFError, OSError, ssl.SSLError): pass
            stream.close("notify" if early.end == "keep" else early.end)
            return False
        with self.lock: slow = any(q and q[0].read == "slow" for q in self.replies.values())
        request["body"] = self.body(reader, fields, 0.002 if slow else 0)
        if line.startswith("HEAD"): reply = Reply([], framing="length"); request["kind"] = "head"
        elif port in (MCP, MCP_TLS): request["kind"] = "mcp"; reply = self.handlers["mcp"](request, fields)
        else: request["kind"], reply = self.world.route(request)
        with self.lock: self.requests.append(request)
        self.world.changed()
        if not reply: stream.close("eof"); return False
        for mark in reply.before:
            if not self.mark(mark, stream, request): return False
        for part in reply.wire():
            if isinstance(part, bytes):
                try: stream.sendall(part)
                except (OSError, ssl.SSLError): request["log"].append("the client went away"); return False
            elif not self.mark(part, stream, request): return False
        if reply.framing == "close" or reply.end != "keep":
            if reply.end == "later": time.sleep(0.05); self.world.idle_closed.set(); stream.close("notify")
            else: stream.close("eof" if reply.end == "keep" else reply.end)
            return False
        return True
    def mark(self, mark, stream, request):
        """Does what the mark says. False when the connection is done."""
        kind = mark[0]
        if kind == "hold": self.world.hold(mark[1])
        elif kind == "sleep": time.sleep(mark[1])
        elif kind == "gate":
            if not mark[1].wait(WAIT): self.world.note("nobody opened the gate")
        elif kind == "hang": self.wait_for_end(stream); return False
        elif kind == "cut": stream.close(mark[1]); return False
        return True
    def body(self, reader, fields, pause):
        def take(n):
            if not pause: return reader.exactly(n)
            parts = []
            while n > 0: parts.append(reader.exactly(min(n, 16384))); n -= 16384; time.sleep(pause)
            return b"".join(parts)
        if "content-length" in fields: return take(int(fields["content-length"]))
        if fields.get("transfer-encoding", "").lower() != "chunked": return b""
        parts = []
        while size := int(reader.until(b"\r\n").split(b";")[0], 16): parts.append(take(size)); reader.exactly(2)
        while reader.until(b"\r\n"): pass
        return b"".join(parts)
    def queue(self, kind, session):
        return self.replies[kind, session] if (kind, session) in self.replies else self.replies[kind]

def text_of(data): return data.decode("utf-8", "surrogateescape")

def hello(data):
    """What a TLS client offers, without what rustls draws at random, the order of its extensions and its keys, and without the
    2 extensions that tell whether the server's session ticket had arrived before."""
    try:
        body = b""
        while data: size = struct.unpack(">H", data[3:5])[0]; body += data[5:5 + size]; data = data[5 + size:]
        body = body[:4 + int.from_bytes(body[1:4], "big")]; at = 4 + 2 + 32; at += 1 + body[at]
        size = struct.unpack(">H", body[at:at + 2])[0]; ciphers = body[at + 2:at + 2 + size].hex(" ", 2); at += 2 + size; at += 1 + body[at] + 2
        extensions = {}
        while at + 4 <= len(body): kind, size = struct.unpack(">HH", body[at:at + 4]); extensions[kind] = body[at + 4:at + 4 + size]; at += 4 + size
        name = extensions.get(0, b"")[5:].decode() or "no name"
        shown = {k: extensions[k].hex() for k in (10, 13, 16, 43) if k in extensions}
        return f"TLS to {name}, ciphers {ciphers}, extensions {sorted(set(extensions) - {35, 41})}, {shown}"
    except (IndexError, struct.error): return "TLS hello not understood"

# ---------------------------------------------------------------------------------------------------------------------
# cielR's side
# ---------------------------------------------------------------------------------------------------------------------

class Agent:
    """A running `cielr acp`. Its lines are read by a thread, which answers its requests with the world's `policy`."""
    def __init__(self, world, args, env, cwd=WORK):
        self.world, self.lines, self.next, self.number = world, [], 1 << 30, len(world.agents)
        self.paused = threading.Event(); self.paused.set()
        self.errors = open(f"/tmp/net/stderr{self.number}", "w+b"); self.heard = time.monotonic(); self.closed = False
        self.p = subprocess.Popen([str(ROOT / "cielr"), *args], env=env, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.errors, start_new_session=True)
        self.exit = None; world.agents.append(self)
        self.reader = threading.Thread(target=self.read, daemon=True); self.reader.start()
    def read(self):
        while True:
            self.paused.wait()
            line = self.p.stdout.readline()
            if not line: break
            try: message = json.loads(line)
            except ValueError: message = {"broken": text_of(line)}
            with self.world.news:
                self.lines.append((line, message)); self.heard = time.monotonic(); self.world.news.notify_all()
            if isinstance(message, dict) and "method" in message and "id" in message: self.world.asked(self, message)
        self.closed = True; self.world.changed()
    def write(self, data):
        try: self.p.stdin.write(data); self.p.stdin.flush()
        except (OSError, ValueError): self.world.note("cielR closed its stdin")
    def send(self, *messages): self.write(b"".join(json.dumps(m, ensure_ascii=False).encode("utf-8", "surrogatepass") + b"\n" for m in messages))
    def request(self, method, params): self.next += 1; return {"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}
    def call(self, method, params):
        message = self.request(method, params); self.send(message); return self.answer(message)
    def answer(self, message):
        found = self.wait(lambda m: m.get("id") == message["id"] and "method" not in m, f"the answer to {message['method']}")
        return found or {}
    def wait(self, wanted, what, since=0, limit=WAIT):
        """The first message from number `since` on that `wanted` accepts. `None` after a note when none comes."""
        end = time.monotonic() + limit
        with self.world.news:
            while True:
                for _, m in self.lines[since:]:
                    if isinstance(m, dict) and wanted(m): return m
                since = len(self.lines)
                if self.closed or not self.world.news.wait(max(0, end - time.monotonic())):
                    if self.closed and since == len(self.lines): self.world.note(f"process {self.number} ended before {what}"); return None
                    if time.monotonic() >= end: self.world.note(f"process {self.number}: {what} never came"); raise Lost
    def quiet(self, pause=0.06):
        while time.monotonic() - self.heard < pause and not self.closed: time.sleep(0.005)
    def end(self, how="eof"):
        """Ends the process, and notes how it ended and what it left running."""
        if self.exit is not None: return
        if how == "eof": self.p.stdin.close()
        elif how == "term": self.p.terminate()
        elif how == "kill": self.p.kill()
        started = time.monotonic()
        try: self.exit = self.p.wait(WAIT)
        except subprocess.TimeoutExpired: self.world.note(f"process {self.number} did not end"); self.p.kill(); self.exit = self.p.wait()
        if how != "kill" and time.monotonic() - started > 5: self.world.note(f"process {self.number} took more than 5 s to end")
        self.reader.join(5)
        if how != "eof":
            try: self.p.stdin.close()
            except OSError: pass
        self.left = running()
    def update(self, m): return ((m.get("params") or {}).get("update") or {})

class Lost(Exception): """The play cannot go on, and its trace says why."""

def running():
    """The processes that are left once the ones that were just killed are gone."""
    seen, since = None, time.monotonic()
    while True:
        now = []
        for entry in os.listdir("/proc"):
            if not entry.isdigit() or entry == "1": continue
            try: state = Path("/proc", entry, "stat").read_text().rpartition(")")[2].split(); command = Path("/proc", entry, "cmdline").read_bytes()
            except OSError: continue
            if state[0] != "Z": now.append((int(entry), text_of(command.replace(b"\0", b" ")).strip()))
        if now != seen: seen, since = now, time.monotonic()
        elif not now or time.monotonic() - since > 0.15: return seen
        time.sleep(0.02)

def kill_all():
    for pid, _ in running():
        try: os.kill(pid, signal.SIGKILL)
        except OSError: pass

class World:
    def __init__(self, seed, name, route=None):
        self.rng = random.Random(f"{name}/{seed}"); self.seed = seed; self.name = name
        self.route_id = route or self.rng.choice(["chatgpt"] * 3 + ["openai", "anthropic"])
        self.news, self.notes, self.agents, self.sessions, self.groups = threading.Condition(), [], [], [], {}
        self.alone, self.fresh = set(ALONE), None
        self.offers_h2, self.silent_tls, self.idle_closed = False, False, threading.Event()
        self.answers, self.env, self.answered, self.reviews, self.holds = 0, {}, [], True, True
        self.policy = lambda agent, message: self.decide(message)
        self.started = time.time()
        for d in (HOME, USER, WORK, OTHER, BIN, TLS): d.mkdir(parents=True)
        HOME.chmod(0o700)
        self.sign_in(); self.server = Server(self)
    def note(self, text):
        with self.news: self.notes.append(text)
    def changed(self):
        with self.news: self.news.notify_all()

    # What cielR needs to start.
    def sign_in(self, expires=90000, refresh="refresh-1", **more):
        tokens = {"access_token": "token-1", "refresh_token": refresh, "expires_at": int(time.time()) + expires, **more}
        registration = {"id": 1, "client_id": "oaiapp_1", "subject": "user1", "email": "user1@test", "id_token": None, "tokens": tokens, "scopes": ["chatgpt.tokens.use.direct"]}
        auth = {"chatgpt": {"host_id": "urn:uuid:00000000-0000-4000-8000-000000000000", "current": 1, "registrations": [registration]}}
        (HOME / "auth.json").write_text(json.dumps(auth)); (HOME / "auth.json").chmod(0o600)
        version = subprocess.run([ROOT / "cielr", "--version"], capture_output=True, text=True).stdout.split()[-1]
        efforts = {"chatgpt": ["low", "medium", "high", "xhigh"], "openai": ["low", "medium", "high"], "anthropic": ["low", "medium", "high", "max"]}[self.route_id]
        models = [{"id": m, "label": m.upper(), "default": i == 0, "contextWindow": self.window, "efforts": efforts[:4 - i], "defaultEffort": "medium", "images": True} for i, m in enumerate(MODELS[self.route_id])]
        status = {"format": 1, "version": version, "route": self.route_id, "builtAtMs": 0, "state": "ready", "claude": {"claudePath": None, "configDir": None}, "detail": "", "checkedAt": "2026-12-01T12:00:00Z", "models": models}
        (HOME / "status").mkdir(mode=0o700, exist_ok=True); (HOME / f"status/{self.route_id}.json").write_text(json.dumps(status)); (HOME / f"status/{self.route_id}.json").chmod(0o600)
    window = 272000
    def environment(self, **more):
        env = {"HOME": str(USER), "CIELR_HOME": str(HOME), "PATH": f"{BIN}:/usr/bin:/bin", "LANG": "C.UTF-8", "TZ": "UTC", "HTTPS_PROXY": f"http://127.0.0.1:{PROXY}", "CIEL_THREAD_ID": "thread-7"}
        if self.route_id in KEYS: env[KEYS[self.route_id]] = "sk-differ-0123456789"
        return {k: v for k, v in {**env, **self.env, **more}.items() if v is not None}
    def run(self, *args, stdin=b"", cwd=WORK, limit=60, **env):
        """Runs a command of cielR to its end. Its output is part of the trace."""
        p = subprocess.Popen([str(ROOT / "cielr"), *args], env=self.environment(**env), cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
        try: out, err = p.communicate(stdin, limit)
        except subprocess.TimeoutExpired: self.note(f"{args} did not end"); p.kill(); out, err = p.communicate()
        self.commands.append([f"$ cielr {' '.join(args)}", f"exit {p.returncode}", *("out " + l for l in text_of(out).split("\n")), *("err " + l for l in text_of(err).split("\n")), f"left {running()}"])
        return p.returncode, out, err
    commands = ()

    # What the client does.
    def agent(self, capabilities=None, cwd=WORK, **env):
        a = Agent(self, ["acp", "--route", self.route_id], self.environment(**env), cwd)
        if capabilities is None: capabilities = {"session": {"notices": {}, "compaction": {}}, "elicitation": {"form": {}}}
        a.call("initialize", {"protocolVersion": 1, "clientCapabilities": capabilities}); return a
    def new(self, a, cwd=WORK, servers=(), mode="full"):
        answer = a.call("session/new", {"cwd": str(cwd), "mcpServers": list(servers)}); sid = (answer.get("result") or {}).get("sessionId", "none")
        self.sessions.append(sid)
        if mode != "ask": self.option(a, sid, "mode", mode)
        return sid
    def option(self, a, sid, option, value): return a.call("session/set_config_option", {"sessionId": sid, "configId": option, "value": value})
    def resume(self, a, sid, cwd=WORK, servers=()): return a.call("session/resume", {"sessionId": sid, "cwd": str(cwd), "mcpServers": list(servers)})
    def fork(self, a, sid, cwd=WORK, turn=None, servers=()):
        meta = {"_meta": {"cielr": {"turnId": turn}}} if turn else {}
        answer = a.call("session/fork", {"sessionId": sid, "cwd": str(cwd), "mcpServers": list(servers), **meta}); made = (answer.get("result") or {}).get("sessionId")
        if made: self.sessions.append(made)
        return made
    def prompt(self, a, sid, content=None, typed=None, request=True):
        """The line of a prompt. `content` is a text, or a list of content blocks."""
        content = content if content is not None else self.prose(self.rng.randrange(5, 300))
        blocks = [{"type": "text", "text": content}] if isinstance(content, str) else content
        words = typed or next((b["text"] for b in blocks if b["type"] == "text"), "")
        meta = {"_meta": {"cielr": {"request": {"from": "user", "text": words}}}} if request else {}
        return a.request("session/prompt", {"sessionId": sid, "prompt": blocks, **meta})
    def turn(self, a, sid, replies=(), content=None, **more):
        """A prompt, the model's answers to it and its end. After the last of `replies` the model says that it is done."""
        self.script(replies); message = self.prompt(a, sid, content, **more); self.settle(a); a.send(message)
        answer = a.answer(message); self.script([]); return answer
    def settle(self, a):
        """Lets the connection of the last answer become free. Only the next request then says whether it came on a connection
        that was there before: a request that follows an answer at once finds one free or not by chance, in the release too."""
        a.quiet(); self.fresh = time.monotonic()
    def script(self, replies, kind="model", session=None):
        with self.server.lock:
            queue = self.server.replies[(kind, session) if session else kind]; queue.clear(); queue.extend(replies)
    def route(self, request):
        """The kind of a request to a provider, and its answer."""
        line, body = request["line"], text_of(request["body"])
        if "/oauth/token" in line: kind = "token"
        elif line.startswith("GET"): kind = "models"
        elif "You review one action" in body: kind = "review"
        elif "You are a context summarization assistant" in body: kind = "summary"
        else: kind = "model"
        with self.server.lock:
            queue = self.server.queue(kind, request["session"]); reply = queue.popleft() if queue else None
        if callable(reply) and not isinstance(reply, Reply): reply = reply(request)
        if reply: return kind, reply
        if kind == "token": return kind, json_reply(200, {"access_token": "token-2", "refresh_token": "refresh-2", "expires_in": 3655, "scope": "chatgpt.tokens.use.direct"})
        if kind == "models": return kind, json_reply(404, {"error": {"message": "no list"}})
        words = {"review": '{"decision":"allow"}', "summary": "## Goal\nThe summary of it all.", "model": "Done."}[kind]
        return kind, self.says([("text", words)], plain=True)

    # What the client answers.
    def asked(self, agent, message):
        answer = self.policy(agent, message)
        if answer is not None: agent.send({"jsonrpc": "2.0", "id": message["id"], **answer})
    def decide(self, message, weights=(50, 20, 20, 0)):
        """An answer that depends only on what is asked, and how often it was: requests may come in any order."""
        params = message["params"]; subject = json.dumps(params.get("toolCall", {}).get("title") or params.get("requestedSchema"), sort_keys=True)
        with self.news: self.answered.append(subject); count = self.answered.count(subject)
        rng = random.Random(f"{self.name}/{self.seed}/{count}/{subject}")
        if message["method"] == "session/request_permission":
            pick = rng.choices(["allow_once", "allow_always", "reject_once", "cancelled"], weights)[0]
            options = {o["kind"]: o["optionId"] for o in params["options"]}
            if pick == "cancelled": return {"result": {"outcome": {"outcome": "cancelled"}}}
            return {"result": {"outcome": {"outcome": "selected", "optionId": options.get(pick, pick)}}}
        if message["method"] == "elicitation/create":
            if rng.random() < 0.15: return {"result": {"action": rng.choice(["decline", "cancel"])}}
            content = {}
            for name, field in params["requestedSchema"]["properties"].items():
                if "oneOf" in field: content[name] = rng.choice(field["oneOf"])["const"]
                elif field["type"] == "array": content[name] = [o["const"] for o in field["items"]["anyOf"] if rng.random() < 0.5]
                else: content[name] = rng.choice(["", "free text é", "no, do not push"])
            return {"result": {"action": "accept", "content": content, "_meta": {"cielr": {"answer": {"from": rng.choice(["user"] * 5 + ["other"])}}}}}
        return {"error": {"code": -32601, "message": "unknown"}}

    # Points at which nothing moves.
    def hold(self, label):
        """Waits until cielR has said all it has to say before the server goes on, and marks the place. An update that a binary
        keeps back until after the next request, or text it does not pass on, moves over this mark."""
        if not self.holds or not self.agents: return
        a = self.agents[-1]; time.sleep(0.02); a.quiet()
        with self.news: a.lines.append((None, label))

    # What the model says. `items` are ("text", t), ("think", t), ("refuse", t), ("call", name, arguments), ("raw", item).
    def says(self, items, end="completed", plain=False, hold=None, usage=None, cuts=None, more=()):
        self.answers += 1; n = self.answers; rng = self.rng if not plain else random.Random(0)
        write = write_anthropic if self.route_id == "anthropic" else write_responses
        ids, group = [], None
        for i, item in enumerate(items):
            if item[0] != "call": ids.append(None); continue
            ids.append(f"call_{n}_{i}")
            if item[1] not in self.alone:
                group = group or f"{n}_{i}"; self.groups[ids[-1]] = (group, i)
            else: group = None
        usage = usage or [rng.randrange(1000, 9000), rng.randrange(0, 1000), rng.randrange(1, 500), rng.randrange(0, 100)]
        events = write(items, ids, n, end, usage, rng, plain)
        last = next((i for i, e in enumerate(events) if e["type"] in LAST), len(events))
        parts = [write_event(e, rng, plain) for e in events[:last]]
        if not plain and rng.random() < 0.25: parts = join_some(parts, rng)
        if hold is None: hold = not plain and rng.random() < 0.3
        if hold and len(parts) > 3: parts.insert(rng.randrange(2, len(parts) - 1), ("hold", f"-- in the middle of answer {n}"))
        before = [("hold", f"-- request before answer {n}")] if hold or (not plain and rng.random() < 0.2) else []
        if cuts is None and not plain: cuts = rng.choice([None, None, None, [1 << 14], [rng.randrange(1, 9) for _ in range(7)], [rng.randrange(1, 3000) for _ in range(9)]])
        if cuts and max(cuts) < 40 and sum(len(p) for p in parts if isinstance(p, bytes)) > 20000: cuts = [rng.randrange(100, 3000) for _ in range(9)]
        ends = [b"".join(write_event(e, rng, plain) for e in events[last:])] if last < len(events) else []
        return Reply([*parts, *more, *ends], cuts=cuts, before=before, tail=len(ends))

    # Random words and files.
    def prose(self, n, odd=0.2):
        rng, out = self.rng, []
        nasty = ["é", "日本語", "😀", "👩‍👩‍👧", "\u2028", "\x01", "\x7f", "\\", '"', "/", "</script>", "\t", "\r\n", "\n\n", "\u200b", "\ufeff", "ﬀ", "\u0000", "{}", "```", "\x1b[31m"]
        while n > 0: w = rng.choice(nasty) if rng.random() < odd else rng.choice(WORDS); out.append(w); n -= len(w) + 1
        return " ".join(out)

WORDS = "alpha beta gamma delta sigma store fetch parse token index queue panic width chunk fn let return struct impl".split()

# ---------------------------------------------------------------------------------------------------------------------
# The providers' streams
# ---------------------------------------------------------------------------------------------------------------------

LAST = {"response.completed", "response.done", "response.incomplete", "response.failed", "error", "message_stop"}

def pieces(text, rng, plain):
    if plain or not text: return [text] if text else []
    size, out, at = rng.choice([1, 4, 6, 40, 5000]), [], 0
    if len(text) > 4000: size = max(size, 200)
    while at < len(text): step = rng.randrange(1, 2 * size); out.append(text[at:at + step]); at += step
    if rng.random() < 0.2: out.insert(rng.randrange(len(out) + 1), "")
    return out

def arguments(args): return args if isinstance(args, str) else json.dumps(args)

def usage_of(usage): return {"input_tokens": usage[0], "input_tokens_details": {"cached_tokens": usage[1]}, "output_tokens": usage[2], "output_tokens_details": {"reasoning_tokens": usage[3]}, "total_tokens": usage[0] + usage[2]}

def write_responses(items, ids, n, end, usage, rng, plain):
    odd = lambda chance: not plain and rng.random() < chance
    out, done = [{"type": "response.created", "response": {"id": f"resp_{n}", "status": "in_progress"}}], []
    if odd(0.3): out.append({"type": "response.in_progress", "response": {"id": f"resp_{n}"}})
    for i, item in enumerate(items):
        at = {"output_index": i, "item_id": f"item_{n}_{i}"}; kind = item[0]
        if kind == "text" or kind == "refuse":
            part = {"type": "output_text", "text": item[1], "annotations": []} if kind == "text" else {"type": "refusal", "refusal": item[1]}
            whole = {"type": "message", "id": at["item_id"], "role": "assistant", "status": "completed", "content": [part]}
            if odd(0.3): whole["phase"] = rng.choice(["commentary", "final_answer"])
            out.append({"type": "response.output_item.added", **at, "item": {**whole, "content": [], "status": "in_progress"}})
            if odd(0.5): out.append({"type": "response.content_part.added", **at, "content_index": 0, "part": part})
            name = "response.output_text.delta" if kind == "text" else "response.refusal.delta"
            out += [{"type": name, **at, "content_index": 0, "delta": p} for p in pieces(item[1], rng, plain)]
            if odd(0.5): out.append({"type": "response.output_text.done", **at, "content_index": 0, "text": item[1]})
        elif kind == "think":
            whole = {"type": "reasoning", "id": at["item_id"], "encrypted_content": "Z0FBQUFB" * (3 if plain else rng.randrange(1, 200)), "summary": [{"type": "summary_text", "text": item[1]}]}
            out.append({"type": "response.output_item.added", **at, "item": {**whole, "summary": []}})
            name = "response.reasoning_summary_text.delta" if plain or rng.random() < 0.8 else "response.reasoning_text.delta"
            out += [{"type": name, **at, "summary_index": 0, "delta": p} for p in pieces(item[1], rng, plain)]
            if plain or rng.random() < 0.8: out.append({"type": "response.reasoning_summary_part.done", **at, "summary_index": 0, "part": whole["summary"][0]})
        elif kind == "call":
            namespace, _, name = item[1].rpartition("."); text = arguments(item[2])
            whole = {"type": "function_call", "id": at["item_id"], "call_id": ids[i], "namespace": namespace or "cielr", "name": name, "arguments": text, "status": "completed"}
            if odd(0.8): out.append({"type": "response.output_item.added", **at, "item": {**whole, "arguments": "", "status": "in_progress"}})
            out += [{"type": "response.function_call_arguments.delta", **at, "delta": p} for p in pieces(text, rng, plain)]
            if odd(0.7): out.append({"type": "response.function_call_arguments.done", **at, "arguments": text})
        else: whole = item[1]
        if odd(0.1): out.append(rng.choice([{"type": "response.brand_new", "x": [1, {"y": None}]}, {"type": "keepalive", "sequence_number": 3}, {"type": "response.output_text.annotation.added", "annotation": {"type": "url_citation"}}]))
        out.append({"type": "response.output_item.done", **at, "item": whole}); done.append(whole)
    last = {"id": f"resp_{n}", "status": "completed", "output": done, "usage": usage_of(usage)}
    name, _, detail = end.partition(":")
    if name == "completed": out.append({"type": "response.done" if odd(0.15) else "response.completed", "response": last})
    elif name == "incomplete": out.append({"type": "response.incomplete", "response": {**last, "status": "incomplete", "incomplete_details": {"reason": detail} if detail else None}})
    elif name == "failed": out.append({"type": "response.failed", "response": {**last, "status": "failed", "error": {"code": detail, "message": f"It broke: {detail}"}}})
    elif name == "error": out.append({"type": "error", "code": detail, "message": f"An error: {detail}", "param": None})
    elif name == "bare": out.append({"type": "response.completed"})
    if odd(0.1) and name != "none": out.append({"type": "response.output_text.delta", "delta": "after the end"})
    if odd(0.3):
        for k, e in enumerate(out): e["sequence_number"] = k
    return out

def write_anthropic(items, ids, n, end, usage, rng, plain):
    out = [{"type": "message_start", "message": {"id": f"msg_{n}", "type": "message", "role": "assistant", "content": [], "stop_reason": None, "usage": {"input_tokens": usage[0] - usage[1], "cache_creation_input_tokens": 0, "cache_read_input_tokens": usage[1], "output_tokens": 1}}}]
    if not plain and rng.random() < 0.3: out.append({"type": "ping"})
    for i, item in enumerate(items):
        kind, deltas = item[0], []
        if kind in ("text", "refuse"): block = {"type": "text", "text": ""}; deltas = [{"type": "text_delta", "text": p} for p in pieces(item[1], rng, plain)]
        elif kind == "think":
            block = {"type": "thinking", "thinking": "", "signature": ""}
            deltas = [{"type": "thinking_delta", "thinking": p} for p in pieces(item[1], rng, plain)] + [{"type": "signature_delta", "signature": "c2ln" * 5}]
        elif kind == "call":
            namespace, _, name = item[1].rpartition(".")
            block = {"type": "tool_use", "id": ids[i], "name": f"mcp__{namespace}__{name}" if namespace else name, "input": {}}
            deltas = [{"type": "input_json_delta", "partial_json": p} for p in pieces(arguments(item[2]), rng, plain)]
        else: block = item[1]
        out.append({"type": "content_block_start", "index": i, "content_block": block})
        out += [{"type": "content_block_delta", "index": i, "delta": d} for d in deltas]
        if not plain and rng.random() < 0.1: out.append(rng.choice([{"type": "ping"}, {"type": "brand_new", "x": 1}]))
        out.append({"type": "content_block_stop", "index": i})
    name, _, detail = end.partition(":")
    if name in ("failed", "error"): out.append({"type": "error", "error": {"type": detail, "message": f"It broke: {detail}"}}); return out
    if name == "none": return out
    called = any(item[0] == "call" for item in items)
    reason = {"incomplete": "max_tokens"}.get(name, name) if name not in ("completed", "bare") else "tool_use" if called else "end_turn"
    out.append({"type": "message_delta", "delta": {"stop_reason": reason, "stop_sequence": None}, "usage": {"output_tokens": usage[2], "output_tokens_details": {"thinking_tokens": usage[3]}}})
    out.append({"type": "message_stop"}); return out

def write_event(event, rng, plain):
    """An event as a provider may write it: any JSON of the same value, any fields around it, any line ends."""
    if isinstance(event, bytes): return event
    if plain: return b"event: %s\ndata: %s\n\n" % (event["type"].encode(), json.dumps(event).encode())
    if rng.random() < 0.2: event = {k: event[k] for k in sorted(event, key=lambda _: rng.random())}
    separators = rng.choice([None, (",", ":"), (" , ", " : ")]); wide = rng.random() < 0.3
    text = json.dumps(event, ensure_ascii=not wide, separators=separators)
    if rng.random() < 0.1: text = text.replace("/", "\\/")
    if rng.random() < 0.05: text = text.replace('"type": "response.', '"type": "respons\\u0065.')
    end = rng.choice(["\n"] * 6 + ["\r\n", "\r"]); lines = [f"data:{rng.choice([' ', ' ', ''])}{text}"]
    if rng.random() < 0.05 and separators is None and '", "' in text:
        a, b = text.split('", "', 1); lines = [f'data: {a}",', f'data: "{b}']
    if rng.random() < 0.8: lines.insert(0, f"event: {event['type']}")
    if rng.random() < 0.05: lines.insert(0, rng.choice([": keep-alive", "id: 7", "retry: 3000", ":", "data", "unknown: x"]) if separators else ": ping")
    if lines[0] == "data": lines[0] = ":"
    before = rng.choice([":\n\n", "\n\n", "data:\n\n", ": ping\n\n"]) if rng.random() < 0.04 else ""
    return (before + end.join(lines) + end + end).encode("utf-8", "surrogatepass")

def join_some(parts, rng):
    out = []
    for p in parts:
        if out and rng.random() < 0.6: out[-1] += p
        else: out.append(p)
    return out

# ---------------------------------------------------------------------------------------------------------------------
# The workspace and the calls of tools in it
# ---------------------------------------------------------------------------------------------------------------------

def png(rng, size):
    """A valid PNG file of about `size` bytes."""
    chunk = lambda kind, data: struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(b"\0\1\2\3")) + chunk(b"tEXt", rng.randbytes(size)) + chunk(b"IEND", b"")

def images(rng, size=300):
    return {"png": png(rng, size), "jpeg": b"\xff\xd8\xff\xe0" + rng.randbytes(size) + b"\xff\xd9", "gif": b"GIF89a" + rng.randbytes(size) + b"\0;", "webp": b"RIFF" + struct.pack("<I", size + 4) + b"WEBP" + rng.randbytes(size)}

def make_files(w):
    """Fills the workspace with ordinary files and with all that a tool can stumble over."""
    rng = w.rng
    def code(n, end="\n"): return end.join(f'{"    " * rng.randrange(3)}let {rng.choice(WORDS)}_{rng.randrange(999)} = {rng.choice(WORDS)}("{w.prose(12, 0.1)}");'.replace("\r", " ").replace("\n", " ").replace("\0", "") for _ in range(n))
    def put(path, data, mode=None):
        p = WORK / path; p.parent.mkdir(parents=True, exist_ok=True); p.write_bytes(data.encode() if isinstance(data, str) else data)
        if mode is not None: p.chmod(mode)
    for i in range(rng.randrange(4, 25)):
        end = rng.choice(["\n"] * 4 + ["\r\n"]); text = code(rng.choice([1, 5, 60, 400]), end) + rng.choice([end, end, ""])
        put(f"{rng.choice(['', 'src/', 'src/deep/er/', 'docs/', 'Up Case/'])}{rng.choice(WORDS)}{i}.{rng.choice(['rs', 'ts', 'md', 'txt', 'TXT', 'json'])}", text)
    put("many.txt", "\n".join(f"line {i} {rng.choice(WORDS)}" for i in range(5000)) + "\n"); put("wide.min.js", "x=1;" * 20000 + "needle;" + "y=2;" * 1000 + "\nsecond needle\n")
    put("mixed.txt", "one\r\ntwo\nthree\rfour\r\nfive"); put("empty.txt", ""); put("latin.txt", "caf\xe9 na\xefve\nneedle\n".encode("latin-1")); put("bom.txt", "\ufeffneedle first\nsecond\n")
    put("wide16.txt", "needle in utf-16\n".encode("utf-16")); put("binary.bin", b"needle\0" + rng.randbytes(500)); put("late.bin", b"needle\n" * 12000 + b"\0needle\n"); put("locked.txt", "needle\n", 0o000); put("run.sh", "#!/bin/sh\necho ran $1\n", 0o755)
    put(".hidden/secret.txt", "needle hidden\n"); put(".env", "TOKEN=needle\n"); put("build/out.txt", "needle ignored\n"); put("build/keep.txt", "needle kept\n"); put("logs/a.log", "needle log\n"); put("logs/b.txt", "needle text\n")
    put(".gitignore", "build/*\n!build/keep.txt\n*.log\n/only-root.txt\n\\#odd\nsp ace \n"); put("only-root.txt", "needle\n"); put("src/only-root.txt", "needle\n"); put("src/.gitignore", "gen/\n!*.log\n"); put("src/gen/x.rs", "needle\n"); put("src/x.log", "needle\n"); put(".ignore", "ignored-by-ignore.txt\n"); put("ignored-by-ignore.txt", "needle\n")
    for i in range(rng.choice([3, 620])): put(f"crowd/{i:03}.t", f"n{i}\n")
    put("na me/with \"quotes\" 'and' $x.txt", "needle\n"); put("uni/日本語 é.txt", "needle ünï\n"); put("new\nline.txt", "needle\n")
    (WORK / "uni" / os.fsdecode(b"bad\xffname.txt")).write_bytes(b"needle\n")
    for name, data in images(rng).items(): put(f"img/ok.{name}", data); put(f"img/short.{name}", data[:-9] if name != "webp" else data[:50])
    put("img/named.txt", images(rng)["png"]); put("outside.txt", "needle\n"); (OTHER / "far.txt").write_text("needle far\n"); (OTHER / "sub").mkdir()
    for link, to in [("link.txt", "many.txt"), ("dir-link", "src"), ("dangling", "nowhere"), ("loop", "loop"), ("far-link", str(OTHER / "far.txt")), ("far-dir", str(OTHER)), ("src/up", ".."), ("home-link", str(HOME))]: (WORK / link).symlink_to(to)
    os.mkfifo(WORK / "pipe"); (WORK / "sock.d").mkdir()
    git = rng.random()
    if git < 0.6: put(".git/HEAD", rng.choice(["ref: refs/heads/main\n", "ref: refs/heads/feat/x é\n", "1234567890abcdef1234567890abcdef12345678\n", "junk", ""])); put(".git/config", "needle\n"); put(".git/info/exclude", "crowd/\n")

def some_path(w):
    rng = w.rng
    everywhere = sorted(str(p.relative_to(WORK)) for p in WORK.rglob("*") if p.is_file() and p.name.isprintable() and "crowd" not in p.parts)
    pick = rng.random()
    if pick < 0.6: return rng.choice(everywhere)
    if pick < 0.8: return rng.choice(["many.txt", "wide.min.js", "mixed.txt", "empty.txt", "latin.txt", "bom.txt", "late.bin", "locked.txt", "link.txt", "dangling", "loop", "far-link", "pipe", "src", "src/up/many.txt", "home-link/auth.json", "img/ok.png", "img/short.png", "img/ok.webp", "img/named.txt"])
    return rng.choice(["", ".", "..", "/", "~", "~/x", "missing.txt", "missing/dir/x.txt", "./src/../many.txt", f"{WORK}/many.txt", "many.txt/", "many.txt/x", "/proc/self/environ", "/proc/1/cmdline", "/dev/null", "/dev/stdin", "/etc/passwd-", f"{HOME}/auth.json", f"{USER}/.codex/auth.json", "a" * 300, "a/" * 2100, "nul\0byte", "@many.txt", " many.txt", "Many.txt", "uni/日本語 é.txt", "new\nline.txt", "file://many.txt"])

def number(rng, usual): return rng.choice([usual] * 8 + [0, -1, 1.0, 2.5, 1e30, -0.0, 10**25, 1e-9])

def broken(w, args):
    """Arguments the tool may not read: fields that are missing, unknown or of another type, and text that is not JSON."""
    rng = w.rng; text = json.dumps(args); key = rng.choice([*args, "extra"]); pick = rng.randrange(9)
    if pick == 0: return {k: v for k, v in args.items() if k != key}
    if pick == 1: return {**args, key: rng.choice([None, 5, [], {}, True, "5"])}
    if pick == 2: return {**args, "extra": {"a": [1, 2.50, "\u2028"]}}
    if pick == 3: return text[:-1]
    if pick == 4: return rng.choice(["", " ", "null", "[]", "[\"a\"]", "\"x\"", "{", "{}x", "{'a':1}", "NaN"])
    if pick == 5: return text[:-1] + "," + text[1:]  # each key twice
    if pick == 6: return "\n " + text.replace(": ", " :\t") + " \n"
    if pick == 7: return text[:-1] + ', "half": "\\ud800"}'
    return text[:-1] + ', "deep": ' + "[" * 150 + "]" * 150 + "}"

def lines_of(path):
    try: return path.read_bytes().decode().splitlines(True) if path.is_file() and path.stat().st_size < 1 << 20 else []
    except (OSError, ValueError): return []

def edit_call(w):
    rng = w.rng; files = sorted(p for p in WORK.rglob("*") if p.suffix in (".rs", ".ts", ".md", ".txt", ".json") and "crowd" not in p.parts and p.name.isprintable())
    path = rng.choice(files); have = lines_of(path) or ["none\n"]; edits = []
    for _ in range(rng.choice([1, 1, 1, 2, 3])):
        at = rng.randrange(len(have)); old = "".join(have[at:at + rng.randrange(1, 4)]); pick = rng.random()
        if pick < 0.2: old = old.replace("\r\n", "\n")
        elif pick < 0.3: old = old.replace("\n", "\r\n")
        elif pick < 0.4: old = old.strip()[1:]
        elif pick < 0.45: old = "not in there"
        elif pick < 0.5: old = rng.choice(["", "\n", "let ", " "])
        new = rng.choice([old, "", w.prose(40), old + "// more\n", old.replace("let", "var"), "a\r\nb\r\n", "a\nb\n"]); edits.append({"oldText": old, "newText": new})
    args = {"path": rng.choice([str(path.relative_to(WORK)), str(path)]), "edits": edits}
    if rng.random() < 0.05: args["edits"] = json.dumps(edits)
    elif rng.random() < 0.05: return ("call", "edit", {"path": args["path"], "edits": '[{"oldText">' + edits[0]["oldText"], "newText": edits[0]["newText"]})
    elif rng.random() < 0.05: args["edits"] = []
    return ("call", "edit", args)

COMMANDS = ["echo hi", "printf 'no end'", "true", "exit 3", "echo out; exit 1", "seq 1 5000", "head -c 200000 /dev/zero | tr '\\0' x", "yes ünï | head -n 9000", "printf 'caf\\351 \\377\\n'", "printf 'a\\r\\nb\\rc\\n'",
    "echo err >&2", "echo out; sleep 0.1; echo err >&2", "cat", "read x; echo \"got $?\"", "pwd; ls -a | head -5", "env | sort", "echo $CIEL_THREAD_ID $OPENAI_API_KEY-", "no-such-command", "kill -9 $$", "kill -TERM $$", "if", "echo 'un",
    "cat many.txt | wc -l", "printf '%s' 'é' | od -c", "printf '\\0\\1\\2'", "for i in 1 2 3; do echo $i; sleep 0.03; done", "echo a > made.txt; cat made.txt", "rm -rf src/deep", "mkdir -p x/y && echo z > x/y/z", "umask; id -u", "tail -c 300 wide.min.js",
    "sleep 0.2 & echo started", "(sleep 0.1; echo late) & echo first", "nohup sleep 0.4 >/dev/null 2>&1 & echo gone", "printf '\\033[31mred\\033[0m\\n'", "echo $0 $# \"$BASH_VERSION\" | cut -c1-40", "ulimit -n", "cd src && pwd", "seq 1 1999; echo", "seq 1 2001", "head -c 51200 /dev/zero | tr '\\0' y", "head -c 51201 /dev/zero | tr '\\0' y",
    "printf 'one\\ntwo' ; exec 1>&-", "trap 'echo bye' EXIT; echo work", "cat run.sh; ./run.sh now", "echo {a,b}{1,2}; [[ a == a ]] && echo bash", "sleep 5"]

def bash_call(w, commands=None):
    rng = w.rng; command = rng.choice(commands or COMMANDS); args = {"command": command}
    if command == "sleep 5": args["timeout"] = rng.choice([0.2, 0.3])
    elif rng.random() < 0.15: args["timeout"] = rng.choice([5, 10.5, 0, -1, 1e12, 2147483, 2147484, "5", None])
    if rng.random() < 0.05: args["background"] = False
    return ("call", "bash", args)

def tool_call(w, writes=True):
    rng = w.rng; pick = rng.random(); path = some_path(w)
    if pick < 0.25:
        args = {"path": path}
        if rng.random() < 0.4: args["offset"] = number(rng, rng.choice([1, 2, 100, 4990, 5000, 5001]))
        if rng.random() < 0.4: args["limit"] = number(rng, rng.choice([1, 3, 2000, 3000]))
        call = ("call", "read", args)
    elif pick < 0.45:
        args = {"pattern": rng.choice(["needle", "NEEDLE", "let", "^line 4\\d\\d", "(", "a|b", "\\bfn\\b", "é", "ü", "$", "", "one\\r?$", "[", "x=1", "\\p{L}+ay", "(?i)LET", "hidden|ignored|kept", "four", "."])}
        if rng.random() < 0.5: args["path"] = rng.choice([path, ".", "src", "uni", "many.txt", "dir-link", str(OTHER)])
        if rng.random() < 0.3: args["glob"] = rng.choice(["*.rs", "*.{ts,md}", "!*.txt", "src/**", "**/deep/**", "[", "*.TXT", "/many.txt", "", "crowd/00?.t"])
        if rng.random() < 0.2: args["ignoreCase"] = rng.random() < 0.7
        if rng.random() < 0.3: args["literal"] = rng.random() < 0.7
        if rng.random() < 0.4: args["context"] = number(rng, rng.choice([1, 2, 60]))
        if rng.random() < 0.3: args["limit"] = number(rng, rng.choice([1, 5, 1000]))
        call = ("call", "grep", args)
    elif pick < 0.57:
        args = {"pattern": rng.choice(["*.rs", "*.txt", "*", "**", "src/**/*.rs", "*.TXT", "/src/*", "crowd/*", "[", "{a,b}*", "**/deep", ".*", "日本*", "bad*", "dir-link/*", "*.{log,ignore}", "Up*", "up*", "", "a\\*"])}
        if rng.random() < 0.4: args["path"] = rng.choice([path, "src", "..", str(OTHER), "uni", "dir-link"])
        if rng.random() < 0.3: args["limit"] = number(rng, rng.choice([1, 5, 600]))
        call = ("call", "find", args)
    elif pick < 0.67:
        args = {}
        if rng.random() < 0.8: args["path"] = rng.choice([path, ".", "src", "crowd", "uni", "..", "img", "dir-link", "sock.d", ".hidden"])
        if rng.random() < 0.3: args["limit"] = number(rng, rng.choice([1, 5, 700]))
        call = ("call", "ls", args)
    elif not writes: call = ("call", "read", {"path": path})
    elif pick < 0.82: call = bash_call(w)
    elif pick < 0.92: call = edit_call(w)
    else:
        path = rng.choice([path, f"new/{rng.randrange(99)}/a.txt", "fresh.txt", "locked.txt", "link.txt", "run.sh", "src", "pipe"])
        call = ("call", "write", {"path": path, "content": rng.choice([w.prose(100), "", "a\r\nb\n", "no end", "x" * 70000, "nul \0 é\n"])})
    if rng.random() < 0.06: call = ("call", call[1], broken(w, call[2]))
    elif rng.random() < 0.02: call = ("call", rng.choice(["nope", "Read", "ciel.nope", "mcp.find_tools", ""]), call[2])
    return call

def answer_with_calls(w, calls=None, writes=True):
    """1 to 10 calls of 1 answer. A command that ends on its own runs next to nothing, so its output is always the same."""
    rng = w.rng; calls = calls or [tool_call(w, writes) for _ in range(rng.choice([1, 1, 1, 2, 3, 10]))]; items = []
    if rng.random() < 0.6: items.append(("think", w.prose(rng.randrange(1, 300))))
    if rng.random() < 0.4: items.append(("text", w.prose(rng.randrange(1, 200))))
    return items + calls

# ---------------------------------------------------------------------------------------------------------------------
# The cases
# ---------------------------------------------------------------------------------------------------------------------

def slow(case): case.slow = True; return case
def manual(case): case.manual = True; return case

def case_tools(w):
    """All tools with ordinary and odd arguments, 1 to 10 calls in an answer, in mode full."""
    make_files(w); a = w.agent(); sid = w.new(a)
    for _ in range(w.rng.randrange(2, 5)):
        w.turn(a, sid, [w.says(answer_with_calls(w)) for _ in range(w.rng.randrange(1, 5))] + [w.says([("text", w.prose(200))])])

def case_stream(w):
    """Streams in every form and with every end, cut at random places."""
    rng = w.rng; a = w.agent(); sid = w.new(a); (WORK / "a.txt").write_text("a\n")
    ends = ["completed"] * 5 + ["incomplete:max_output_tokens", "incomplete:content_filter", "incomplete:", "bare"]
    if w.route_id == "anthropic": ends = ["completed"] * 4 + ["max_tokens", "refusal", "pause_turn", "pause_turn", "stop_sequence", "model_context_window_exceeded", "brand_new"]
    for _ in range(rng.randrange(3, 7)):
        replies = []
        for _ in range(rng.randrange(1, 4)):
            items = []
            for _ in range(rng.randrange(0, 5)):
                kind = rng.choice(["text", "text", "think", "refuse", "call", "raw"]); size = rng.choice([0, 1, 30, 400, 400, 20000])
                if kind == "call": items.append(("call", "read", {"path": "a.txt", "offset": 1}))
                elif kind == "raw": items.append(("raw", {"type": "web_search_call", "id": "ws", "status": "completed", "action": {"type": "search", "query": w.prose(20)}} if w.route_id != "anthropic" else {"type": "redacted_thinking", "data": "b3BhcXVl"}))
                elif kind == "refuse" and rng.random() < 0.6: continue
                else: items.append((kind, w.prose(size) if size else ""))
            replies.append(w.says(items, rng.choice(ends)))
        w.turn(a, sid, replies)

# ---------------------------------------------------------------------------------------------------------------------
# The trace of a play, and its comparison
# ---------------------------------------------------------------------------------------------------------------------

UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-([0-9a-f])[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}")

def play(case, seed, binary):
    """Plays a case and returns its trace: a list of lines for each thing that is compared."""
    ROOT.mkdir(parents=True); (ROOT / "cielr").write_bytes(binary); (ROOT / "cielr").chmod(0o755)
    w = World(seed, case.__name__[5:], getattr(case, "route", None)); w.commands = []
    try: case(w)
    except Lost: pass
    except Exception: w.note("the case broke: " + traceback.format_exc())
    for a in w.agents:
        if a.exit is None: a.end()
    trace = {}
    for a in w.agents:
        trace[f"process {a.number}"] = [f"exit {a.exit}", *(f"left running: {c}" for _, c in a.left)]
        a.errors.seek(0); trace[f"stderr of process {a.number}"] = text_of(a.errors.read()).split("\n")
        for sid, lines in by_session(a.lines).items():
            trace[f"messages of process {a.number}" + (f", session {w.sessions.index(sid) + 1}" if sid in w.sessions else "")] = shown_lines(lines, w.groups)
    trace["commands"] = [l for c in w.commands for l in c]
    trace["notes"] = list(w.notes)
    for r in in_order(w.server.requests, w.groups):
        name = r["kind"] + " requests" + (f" of session {w.sessions.index(r['session']) + 1}" if r["session"] in w.sessions else "")
        body = "(not read)" if r["body"] is None else text_of(r["body"])
        trace.setdefault(name, []).append("\n".join([r["line"] + ({True: " on a kept connection", False: " on a connection of its own", None: ""}[r["reused"]]), *r["headers"], *r["log"], "", body]))
    # Requests that follow each other at once need 1 connection or 2 by chance (`settle`), and the second may be given up
    # while it opens. So each kind of connection counts once, and the start of another one not at all.
    logs = list(dict.fromkeys(f"to port {c['port']}: " + " | ".join(c["log"]) for c in w.server.connections))
    trace["connections"] = [l for l in logs if not any(o != l and o.startswith(l) for o in logs)]
    trace["cielR's folder"] = tree(HOME); trace["workspace"] = tree(WORK) + tree(OTHER) + tree(USER)
    return normal(trace, w)

def by_session(lines):
    """Sessions of 1 process run at once, so only the order within each is fixed. A line without one goes to None."""
    out = {None: []}; asked = {}
    for raw, m in lines:
        sid = None
        if raw and isinstance(m, dict):
            sid = (m.get("params") or {}).get("sessionId")
        out.setdefault(sid, []).append((raw, m))
    return {k: v for k, v in out.items() if v}

def shown_lines(lines, groups):
    """The messages in order. Text that streams counts as 1 message however it was cut, and the updates of calls that ran at
    once are put in the order of the calls."""
    out, block, group = [], [], None
    def close():
        block.sort(key=lambda x: x[0]); out.extend(line for _, line in block); block.clear()
    for raw, m in lines:
        if raw is None: close(); group = None; out.append(m); continue
        line = text_of(raw).rstrip("\n"); update = (m.get("params") or {}).get("update") or {} if isinstance(m, dict) else {}
        kind = update.get("sessionUpdate")
        if kind in ("agent_message_chunk", "agent_thought_chunk") and update.get("content", {}).get("type") == "text":
            close(); group = None; text = update["content"]["text"]; update["content"]["text"] = None; shape = json.dumps(m)
            if out and isinstance(out[-1], list) and out[-1][0] == shape: out[-1][1] += text
            else: out.append([shape, text])
            continue
        now = groups.get(update.get("toolCallId")) if kind == "tool_call_update" else None
        if not now or now[0] != group: close()
        group = now and now[0]
        if now: block.append((now[1], line))
        else: out.append(line)
    close()
    return [l if isinstance(l, str) else f"{l[0]} text {l[1]!r}" for l in out]

def in_order(requests, groups): return requests

def tree(root):
    """Every entry under `root` with its type, mode and content."""
    out = []
    for path in [root, *sorted(root.rglob("*"), key=os.fsencode)]:
        info = path.lstat(); name = text_of(os.fsencode(path)); mode = oct(info.st_mode & 0o7777)
        if stat.S_ISLNK(info.st_mode): out.append(f"{name} -> {os.readlink(path)}")
        elif stat.S_ISDIR(info.st_mode): out.append(f"{name}/ {mode}")
        elif not stat.S_ISREG(info.st_mode): out.append(f"{name} {mode} special")
        else:
            data = path.read_bytes(); text = text_of(data)
            if path.suffix == ".jsonl": out.append(f"{name} {mode}"); out += [f"{name}: {l}" for l in text.split("\n")]
            elif len(data) < 3000: out.append(f"{name} {mode} {text}")
            else: out.append(f"{name} {mode} {len(data)} bytes {hashlib.sha256(data).hexdigest()} {text[:300]}")
    return out

def normal(trace, w):
    """The trace without what no 2 runs of a binary have in common."""
    ids, now = {}, time.time()
    tasks = set(re.findall(r'"taskId":"([0-9a-f]{8})"', "\n".join(l for k, v in trace.items() if k.startswith("messages") for l in v)))
    task = re.compile("|".join(tasks)) if tasks else None
    def number(m):  # Random ids count by their first appearance, and keep their version.
        if m[0].startswith("00000000"): return m[0]
        return ids.setdefault(m[0], f"<id {len(ids) + 1}{'' if m[1] == '4' else ' version ' + m[1]}>")
    def moment(m):  # Times of this run. Any other time, such as a reset time a server gave, stays.
        text = m[0]
        if text[0:2] == "20" and "T" in text: at = calendar_time(text)
        else: at = float(text) / (1000 if len(text) == 13 else 1)
        if at is not None and w.started - 5 <= at <= now + 5: return "<now>"
        if at is not None and w.started + 3600 <= at <= now + 3660: return "<now + 1 h>"
        if at is not None and w.started + 80000 <= at <= now + 90005: return "<signed in until>"
        return text
    out = {}
    for name in sorted(trace, key=lambda n: (not n.startswith("messages"), n)):
        lines = []
        for line in trace[name]:
            line = UUID.sub(number, line)
            if task: line = task.sub(lambda m: ids.setdefault(m[0], f"<task {len(ids) + 1}>"), line)
            line = re.sub(r"\b20\d\d-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z|\b1[789]\d{8}(?:\d{3})?\b", moment, line)
            if '"review":{' in line: line = re.sub(r'"ms":\d+', '"ms":<ms>', line)  # how long the review took
            lines.append(line)
        out[name] = lines
    return out

def calendar_time(text):
    import calendar
    try: return calendar.timegm(time.strptime(text[:19], "%Y-%m-%dT%H:%M:%S"))
    except ValueError: return None

def around(a, b):
    """Where 2 lines start to differ, with what is around it."""
    at = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b))); start = max(0, at - 70)
    cut = lambda s: ("…" if start else "") + s[start:at + 130].replace("\n", "⏎").replace("\r", "␍") + ("…" if len(s) > at + 130 else "")
    return [f"  A {cut(a)}", f"  B {cut(b)}"]

def differences(a, b, most=4):
    out = []
    for name in [*a, *(k for k in b if k not in a)]:
        x, y = a.get(name, []), b.get(name, [])
        if x == y: continue
        out.append(f"{name} ({len(x)} and {len(y)} lines):"); shown = 0
        for kind, i1, i2, j1, j2 in difflib.SequenceMatcher(None, x, y, autojunk=False).get_opcodes():
            if kind == "equal": continue
            for k in range(max(i2 - i1, j2 - j1)):
                shown += 1
                if shown > most: continue
                left, right = x[i1 + k] if i1 + k < i2 else None, y[j1 + k] if j1 + k < j2 else None
                if left is None: out.append("  only B " + around(right, "")[0][4:])
                elif right is None: out.append("  only A " + around(left, "")[0][4:])
                else: out += around(left, right)
        if shown > most: out.append(f"  and {shown - most} more")
    return out

# ---------------------------------------------------------------------------------------------------------------------
# The run
# ---------------------------------------------------------------------------------------------------------------------

def play_all(plays, jobs, files):
    """Runs (key, case, seed, binary) plays, `jobs` at once, and gives (key, trace) as each ends."""
    waiting, running_, chooser = collections.deque(plays), {}, selectors.DefaultSelector()
    while waiting or running_:
        while waiting and len(running_) < jobs:
            key, case, seed, binary = waiting.popleft()
            out, pid = in_child(lambda: play(case, seed, binary), files)
            chooser.register(out, selectors.EVENT_READ); running_[out] = (key, pid, [])
        for event, _ in chooser.select():
            key, pid, parts = running_[event.fd]; data = os.read(event.fd, 1 << 20)
            if data: parts.append(data); continue
            chooser.unregister(event.fd); os.close(event.fd); os.waitpid(pid, 0); del running_[event.fd]
            yield key, pickle.loads(b"".join(parts)) if parts else {"broken": ["the play ended without a trace"]}

def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("a", nargs="?"); p.add_argument("b", nargs="?"); p.add_argument("--seeds", type=int, default=1); p.add_argument("--seed", type=int, default=1); p.add_argument("--only")
    p.add_argument("--jobs", type=int, default=1); p.add_argument("--list", action="store_true"); p.add_argument("--keep", type=Path); args = p.parse_args()
    cases = {name[5:]: f for name, f in globals().items() if name.startswith("case_")}
    if args.list:
        for name, f in cases.items(): print(f"{name:14} {'slow   ' if getattr(f, 'slow', 0) else 'manual ' if getattr(f, 'manual', 0) else '       '}{inspect.getdoc(f)}")
        return 0
    if not args.b: p.error("2 binaries are needed")
    picked = [n for n in cases if (any(fnmatch.fnmatch(n, x) for x in args.only.split(",")) if args.only else not hasattr(cases[n], "manual"))]
    if not picked: p.error("no such case, see --list")
    binaries, files, began = [Path(args.a).read_bytes(), Path(args.b).read_bytes()], certificates(), time.monotonic()
    todo = [(seed, name) for seed in range(args.seed, args.seed + args.seeds) for name in picked if seed == args.seed or args.only or not hasattr(cases[name], "slow")]
    plays = [((seed, name, side), cases[name], seed, binaries[side]) for seed, name in todo for side in (0, 1)]
    seen, bad, unsteady, broke = collections.defaultdict(lambda: ([], [])), 0, 0, 0
    def add(key, trace): seen[key[:2]][key[2]].append(trace)
    for key, trace in play_all(plays, args.jobs, files):
        add(key, trace); a, b = seen[key[:2]]
        if not (a and b): continue
        seed, name, _ = key; where = f"seed {seed}, case {name}"
        problems = [l for t in (a[0], b[0]) for l in t.get("broken", []) + [n for n in t.get("notes", []) if "broke" in n]]
        if problems: broke += 1; print(f"BROKEN {where}\n{problems[0]}"); continue
        if a[0] == b[0]:
            if args.keep: args.keep.mkdir(exist_ok=True, parents=True); (args.keep / f"{name}-{seed}.json").write_text(json.dumps(a[0], indent=1))
            del seen[key[:2]]; continue
        while any(t not in a for t in b) and len(a) < TRIES:
            again = [((seed, name, side), cases[name], seed, binaries[side]) for side in (0, 1)]
            for k, t in play_all(again, min(args.jobs, 2), files): add(k, t)
        new = [t for t in b if t not in a]
        if new and (all(t == a[0] for t in a) or len(new) == len(b)): bad += 1; label = "DIFFERENT"
        else: unsteady += 1; label = "UNSTEADY"
        kinds = f"{len(a)} plays each: A had {sum(t not in a[:i] for i, t in enumerate(a))} outcomes, B {sum(t not in b[:i] for i, t in enumerate(b))}, and {len(new)} plays of B went as none of A"
        print(f"{label} {where} (route {route_of(a[0])}; {kinds})"); print("\n".join("  " + l for l in differences(a[0], (new or [t for t in b if t != a[0]] or [a[1]])[0]))); sys.stdout.flush()
        if args.keep:
            args.keep.mkdir(exist_ok=True, parents=True)
            for side, traces in zip("AB", (a, b)):
                for i, t in enumerate(traces): (args.keep / f"{name}-{seed}-{side}{i}.json").write_text(json.dumps(t, indent=1))
    print(f"{len(todo)} sessions in {time.monotonic() - began:.0f} s: {bad} different, {unsteady} unsteady, {broke} broken")
    return 1 if bad else 2 if broke else 0

def route_of(trace): return next((n for n in ("anthropic",) if any("x-api-key" in l for v in trace.values() for l in v)), "Responses API")

if __name__ == "__main__": sys.exit(main())
