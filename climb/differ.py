"""Finds behavior in which 2 cielR binaries differ: plays the same random session against both and compares all that the
model, an MCP server, the client and the disk see.

Usage: differ.py <binary A> <binary B> [--seeds N] [--seed FIRST] [--only NAME,...] [--jobs 1] [--list] [--keep DIR] [--socket]

A case is a function `case_<name>(w)` that plays a session against a `World`. Its choices come from `w.rng`, so a seed
always plays the same session. `--only` takes names of cases, with `*`. A case marked slow runs only for the first seed,
unless `--only` names it, and one marked manual only when `--only` names it. `--list` prints them. `--keep` writes
the full traces of the plays that differ as JSON.

Each play runs in namespaces of its own (Linux only, no root needed): no network but a loopback, on which the providers'
host names lead to the fake server, an empty /tmp and /home, and process ids from 1. So paths, ports and process ids are
the same in both plays, and no request can reach a provider. What is left to normalize is in `normal`, each with its reason.

When A and B differ, both play again, `TRIES` times in all, and `MORE` times when B does it only now and then:
  DIFFERENT  B did what A never did in a quarter of its plays or more. The run exits with 1.
  RARE       B did what A never did, in fewer plays. It can be a new race in B or an old one of A: play that seed again.
  UNSTEADY   B did nothing that A did not do too.
  BROKEN     The case itself failed. The run exits with 2.

With `--socket` B sends the requests of its turns over a WebSocket (`Sockets`). A request there counts as the one that HTTP
would have had, so both have to say the same.
"""
import argparse, base64, binascii, collections, copy, ctypes, difflib, faulthandler, fcntl, fnmatch, hashlib, inspect, json, os, pickle, random, re
import select, selectors, shutil, signal, socket, ssl, stat, struct, subprocess, sys, tempfile, termios, threading, time, traceback, zlib
from pathlib import Path

TRIES, MORE = 4, 12
SOCKET = False  # See `--socket`.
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
    # All that a play does not mount itself is read-only, or it would change what the next one reads. On GitHub's runners everyone may
    # write to /opt and /usr/share. This is mount_setattr with AT_RECURSIVE and MOUNT_ATTR_RDONLY, which Python has no name for.
    sys_call("syscall", 442, -100, b"/", 0x8000, struct.pack("4Q", 1, 0, 0, 0), 32)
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
    client heard all that was sent and notes that point in its messages, ("gate", event) waits for the case, ("reached", event)
    tells it, ("sleep", s), ("hang",) sends nothing more, ("cut", how) ends the connection there. The last `tail` parts and the end of the body go out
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
        self.listening, self.failed, self.sockets = {}, {}, Sockets(self)
        for port in (443, 80, PROXY, TLS_PROXY, MCP, MCP_TLS): self.listen(port)
    def listen(self, port):
        sock = socket.create_server(("127.0.0.1", port), backlog=64); self.listening[port] = sock
        threading.Thread(target=self.accept, args=(port, sock), daemon=True).start()
    def refuse(self, port):
        sock = self.listening.pop(port); sock.shutdown(socket.SHUT_RDWR); sock.close()
    def drop_idle(self):
        """Ends every connection, so the next request needs a new one."""
        with self.lock: streams = [c["stream"] for c in self.connections]
        for stream in streams:
            try: stream.sock.shutdown(socket.SHUT_RDWR)
            except OSError: pass
        time.sleep(0.1)
    def accept(self, port, sock):
        while True:
            try: c, _ = sock.accept()
            except OSError: return
            with self.lock:
                stream = Plain(c); record = {"port": port, "log": [], "at": time.monotonic(), "stream": stream, "served": 0, "idle": False}; self.connections.append(record)
            threading.Thread(target=self.guard, args=(port, stream, record), daemon=True).start()
    def guard(self, port, stream, record):
        try: self.connection(port, stream, record)
        except (EOFError, OSError, ssl.SSLError) as error:
            if isinstance(error, ssl.SSLError): record["log"].append(f"TLS broke: {error}")
        except Exception: self.world.note("the fake server broke: " + traceback.format_exc())
        finally: record["idle"] = False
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
        while self.answer(port, stream, reader, reader.until(b"\r\n\r\n"), record): record["idle"] = True
    def secure(self, stream, record):
        if self.world.offers_h2 is None: raise EOFError
        try: tls = Tls(stream, self.context())
        except ssl.SSLError as error: record["log"].append(f"TLS failed: {error.reason}"); raise EOFError
        record["log"].append(hello(tls.hello) + f" -> {tls.tls.version()} {tls.tls.selected_alpn_protocol()}")
        return tls
    def fail(self, request, reply=None):
        """Remembers a failed answer to the model, with the wait it asks for, for the request after it."""
        ask = {k.lower(): float(v) for k, v in reply.headers if k.lower().startswith("retry-after")} if reply else {}
        self.failed[request["session"]] = (time.monotonic(), ask["retry-after-ms"] / 1000 if "retry-after-ms" in ask else ask.get("retry-after"))
    def pause(self, request):
        """Notes how a request that follows a failed one kept to the wait it had to: in steps, as the wait is partly random."""
        at, asked = self.failed.pop(request["session"], (None, None))
        if at is None: return
        gone = time.monotonic() - at
        if asked is None: request["log"].append("sent at once after a failure" if gone < 0.9 else "sent after a pause")
        elif gone < asked - 0.02: request["log"].append("sent sooner than the server asked")
        elif gone > asked + 0.9: request["log"].append("sent later than the server asked")
    def wait_for_end(self, stream):
        """The client closes the connection, or the case ends."""
        try:
            while stream.recv(65536): pass
        except (OSError, ssl.SSLError): pass
    def answer(self, port, stream, reader, head, connection):
        line, *headers = text_of(head).split("\r\n")
        fields = {k.lower(): v.strip() for k, _, v in (h.partition(":") for h in headers)}
        request = {"port": port, "line": line, "headers": headers, "reused": None, "session": fields.get("session-id", ""), "sock": connection["stream"].sock, "body": None, "log": [], "at": time.monotonic()}
        early, own = None, port in (MCP, MCP_TLS)
        if "sec-websocket-key" in fields: self.sockets.serve(stream, reader, fields, connection); return False
        if line.startswith("POST") and not own: self.sockets.heads[request["session"]] = line, headers
        if self.world.fresh and not own:
            # A client can open a spare connection when an earlier one becomes free at the same moment. Used first now, it counts
            # as what the client had without it.
            free = connection["served"] or any(c["idle"] and c["served"] and c["port"] == port for c in self.connections)
            request["reused"] = bool(connection["at"] < self.world.fresh and free); self.world.fresh = None
        connection["served"] += 1; connection["idle"] = False
        if line.startswith("POST") and not own:
            self.pause(request)
            with self.lock:
                queue = self.queue("model", request["session"])
                if queue and getattr(queue[0], "read", "all") not in ("all", "slow"): early = queue.popleft()
        if early:
            with self.lock: self.requests.append(request)
            request["kind"] = "model"; request["log"].append(f"answered after {early.read} bytes of the body")
            if early.read == "stalled":
                for mark in early.before: self.mark(mark, stream, request)
                stream.close("reset"); return False
            reader.exactly(early.read) if early.read else None
            stream.sendall(b"".join(early.wire()))  # in pieces, the release may lose the 2nd to its own upload
            if early.end == "keep":
                try:
                    while select.select([connection["stream"].sock], [], [], 0.3)[0] and stream.recv(65536): pass
                except (OSError, ssl.SSLError): pass
            stream.close("notify" if early.end == "keep" else early.end)
            return False
        with self.lock: slow = any(q and getattr(q[0], "read", 0) == "slow" for q in self.replies.values())
        request["body"] = self.body(reader, fields, 0.002 if slow else 0)
        if line.startswith("HEAD"): reply = Reply([], framing="length"); request["kind"] = "head"
        elif own: request["kind"] = f"mcp {line.split()[1]}"; reply = self.handlers["mcp"](request, fields)
        else: request["kind"], reply = self.world.route(request)
        with self.lock: self.requests.append(request)
        self.world.changed()
        if not reply: stream.close("eof"); return False
        if reply.code >= 400 and not own: self.fail(request, reply)
        for mark in reply.before:
            if not self.mark(mark, stream, request): return False
        waits = Sockets.on and request["kind"] == "model" and reply.code == 200 and self.world.route_id == "chatgpt"; wire = reply.wire()
        for i, part in enumerate(wire):
            if waits and i == len(wire) - 1: self.sockets.wait(request["session"])
            if isinstance(part, bytes):
                try: stream.sendall(part)
                except (OSError, ssl.SSLError): request["log"].append("the client went away"); return False
            elif not self.mark(part, stream, request): return False
        if reply.framing == "close" or reply.end != "keep":
            if reply.end == "later": time.sleep(0.05); self.world.idle_closed.set(); stream.close("notify")
            else: self.heard(reply.end); stream.close("eof" if reply.end == "keep" else reply.end)
            return False
        return True
    def heard(self, how):
        """Before a reset, which also takes from the client what it has not read yet, waits until it has read all."""
        if how == "reset" and self.world.agents: time.sleep(0.02); self.world.agents[-1].quiet()
    def mark(self, mark, stream, request):
        """Does what the mark says. False when the connection is done."""
        kind = mark[0]
        if kind == "hold": self.world.hold(mark[1])
        elif kind == "sleep": time.sleep(mark[1])
        elif kind == "reached": mark[1].set()
        elif kind == "gate":
            if not mark[1].wait(WAIT): self.world.note("nobody opened the gate")
            if select.select([request["sock"]], [], [], 0)[0]: request["log"].append("the client went away"); return False  # a write may still seem to work
        elif kind == "hang": self.wait_for_end(stream); return False
        elif kind == "cut": self.fail(request); self.heard(mark[1]); stream.close(mark[1]); return False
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

class Sockets:
    """OpenAI's WebSocket mode for `Server`. A request on a socket is written down as the POST that HTTP would have had: with
    the headers of the last POST of its session, and with the items that the response it names already has. A refusal is given again
    over HTTP, where the client goes with it, and counts once."""
    on = False
    counts = collections.Counter()
    def __init__(self, server): self.server, self.open, self.heads = server, set(), {}
    def wait(self, session):
        """Holds the end of an answer until the client has its socket, so that most requests go over it."""
        end = time.monotonic() + 0.4
        while session not in self.open:
            if time.monotonic() > end: return
            time.sleep(0.005)
        if self.fresh_open: self.fresh_open = False; time.sleep(0.05)
    fresh_open = False
    def serve(self, stream, reader, fields, connection):
        session = fields.get("session-id", ""); key = fields["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        self.port = connection["port"]; accept = base64.b64encode(hashlib.sha1(key.encode()).digest()).decode()
        stream.sendall(f"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: {accept}\r\n\r\n".encode())
        held = None
        try:
            while True:
                body = self.message(stream, reader, session)
                if body is None: return
                held = self.request(stream, body, held, fields, session, connection)
                if held is False: return
        finally: self.open.discard(session)
    def message(self, stream, reader, session):
        parts = []
        while True:
            first, second = reader.exactly(2); n = second & 127
            if n > 125: n = int.from_bytes(reader.exactly(2 if n == 126 else 8), "big")
            assert second & 128 and not first & 0x70, "a frame that no client sends"
            mask = reader.exactly(4); data = reader.exactly(n)
            data = (int.from_bytes(data, "big") ^ int.from_bytes((mask * (n // 4 + 1))[:n], "big")).to_bytes(n, "big")
            kind = first & 15
            if kind == 8: return None
            if kind == 9:
                self.send(stream, 10, data)
                if session not in self.open: self.fresh_open = True; self.open.add(session)
            elif kind != 10:
                parts.append(data)
                if first & 128: return b"".join(parts)
    def send(self, stream, kind, data):
        n = len(data); size = bytes([n]) if n < 126 else b"\x7e" + struct.pack(">H", n) if n < 65536 else b"\x7f" + struct.pack(">Q", n)
        stream.sendall(bytes([0x80 | kind]) + size + data)
    def say(self, stream, event): self.send(stream, 1, json.dumps(event).encode())
    def request(self, stream, body, held, fields, session, connection):
        """What the socket then holds: the id of its last response, and the items up to its end. False when it is closed."""
        server, world = self.server, self.server.world; start = b'{"type":"response.create",'
        assert body.startswith(start) and b'"stream":' not in body[:body.index(b',"input":[')], body[:200]
        named = re.search(rb',"previous_response_id":"([^"]*)","input":\[', body[:body.index(b',"input":[') + 10]); at = body.index(b',"input":[')
        settings, new = body[len(start):named.start() if named else at], body[at + 10:-2]
        if named and (not held or held[0] != named[1].decode()):
            self.say(stream, {"type": "error", "status": 400, "error": {"type": "invalid_request_error", "code": "previous_response_not_found", "message": "Gone."}}); return None
        items = held[1] + b"," + new if named else new; self.counts["new items" if named else "whole"] += 1
        settings = settings.replace(b'"store":false,', b'"store":false,"stream":true,', 1)
        post = b"{" + settings + b',"input":[' + items + b"]}"
        line, headers = self.heads[session]; headers = [f"authorization: {fields['authorization']}" if h.lower().startswith("authorization:") else h for h in headers]
        request = {"port": self.port, "line": line, "headers": headers, "reused": None, "session": session, "sock": connection["stream"].sock, "body": post, "log": [], "at": time.monotonic()}
        with server.lock:
            queue = server.queue("model", session); early = queue and getattr(queue[0], "read", "all") not in ("all", "slow")
        if early: self.say(stream, {"type": "error", "status": 503, "error": {"code": "early"}}); self.counts["refused"] += 1; return None
        request["kind"], reply = world.route(request)
        if reply and reply.code != 200:
            with server.lock: server.queue("model", session).appendleft(reply)
            try: error = json.loads(b"".join(p for p in reply.parts if isinstance(p, bytes))); error = error if isinstance(error, dict) else {}
            except ValueError: error = {}
            self.say(stream, {**error, "type": "error", "status": reply.code}); self.counts["refused"] += 1; return None
        server.pause(request); world.fresh = None
        with server.lock: server.requests.append(request)
        world.changed()
        if not reply: stream.close("eof"); return False
        for mark in reply.before:
            if not server.mark(mark, stream, request): return False
        left, name, end = b"", None, None
        def cut():
            # Without an answer HTTP takes over at once. That counts as the pause HTTP would have made.
            at, asked = server.failed.get(session, (None, None))
            if at and name is None: server.failed[session] = (at - 2, asked)
        for part in reply.parts:
            if not isinstance(part, bytes):
                # Over HTTP the next request would come on another connection.
                if part[0] == "hang" and end: break
                if not server.mark(part, stream, request): cut(); return False
                continue
            events, left = events_in(left + part)
            for data in events:
                try: event = json.loads(data)
                except ValueError: event = {}
                if not isinstance(event, dict): event = {}
                if event.get("type") == "response.created": name = (event.get("response") or {}).get("id")
                if event.get("type") == "response.output_item.done": items += b"," + raw_item(data)
                if event.get("type") in LAST: end = event["type"]
                try: self.send(stream, 1, data)
                except (OSError, ssl.SSLError): request["log"].append("the client went away"); return False
        if not end or reply.framing == "close" or reply.end != "keep":
            if reply.end == "later": time.sleep(0.05); world.idle_closed.set()
            server.heard(reply.end); stream.close("eof" if reply.end == "keep" else "notify" if reply.end == "later" else reply.end); return False
        return (name, items) if end in ("response.completed", "response.done") else None

def events_in(data):
    """The data of each whole event of a stream, and what is left."""
    out, event, lines = [], [], re.split(rb"\r\n|\r|\n", data); done = 0
    for i, line in enumerate(lines[:-1]):
        if not line: out += [b"\n".join(event)] if any(event) else []; event = []; done = i + 1; continue
        name, _, value = line.partition(b":")
        if name == b"data": event.append(value[1:] if value.startswith(b" ") else value)
    return out, b"\n".join(lines[done:])

def raw_item(data):
    """The item of an event as it was written."""
    text, at, scan = text_of(data), 0, json.JSONDecoder(strict=False).raw_decode; space = re.compile(r"[\s,:{]*")
    while True:
        key, at = scan(text, space.match(text, at).end()); start = space.match(text, at).end() if text[at:].lstrip(" \t\r\n:")[:1] != "{" else text.index("{", at)
        _, at = scan(text, start)
        if key == "item": return text[start:at].encode("utf-8", "surrogateescape")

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
        self.exit, self.about = None, {}; world.agents.append(self)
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
        except (OSError, ValueError):
            try: self.p.wait(5)  # its end shows in the trace anyway
            except subprocess.TimeoutExpired: self.world.note("cielR closed its stdin")
    def send(self, *messages): self.write(b"".join(json.dumps(m, ensure_ascii=False).encode("utf-8", "surrogatepass") + b"\n" for m in messages))
    def request(self, method, params): self.next += 1; self.about[self.next] = params.get("sessionId"); return {"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}
    def call(self, method, params):
        message = self.request(method, params); self.send(message); return self.answer(message)
    def answer(self, message):
        found = self.wait(lambda m: m.get("id") == message["id"] and "method" not in m, f"the answer to {message['method']}")
        return found or {}
    def wait(self, wanted, what, since=0):
        """The first message from number `since` on that `wanted` accepts. `None` after a note when none comes."""
        end = time.monotonic() + WAIT
        with self.world.news:
            while True:
                for _, m in self.lines[since:]:
                    if isinstance(m, dict) and wanted(m): return m
                since = len(self.lines)
                if any("broke" in n for n in self.world.notes): raise Lost
                if self.closed or not self.world.news.wait(max(0, end - time.monotonic())):
                    if self.closed and since == len(self.lines): self.world.note(f"process {self.number} ended before {what}"); return None
                    if time.monotonic() >= end: self.world.note(f"process {self.number}: {what} never came"); raise Lost
    def updated(self, kind, what, since=0, **fields):
        """The first update of this kind, with these fields, from message `since` on."""
        def wanted(m):
            u = self.update(m); return u.get("sessionUpdate") == kind and all(u.get(k) == v for k, v in fields.items())
        return self.wait(wanted, what, since)
    def quiet(self, pause=0.06):
        """Waits until cielR said nothing for `pause` seconds while each of its threads slept, so a busy machine does not cut
        a pause short."""
        still, busy = 0, time.monotonic()
        while not self.closed and (still < 8 or time.monotonic() - max(self.heard, busy) < pause):
            if self.sleeps(): still += 1
            else: still, busy = 0, time.monotonic()
            time.sleep(0.005)
    def sleeps(self):
        try:
            if any(Path(f"/proc/{self.p.pid}/task/{t}/stat").read_text().rpartition(")")[2].split()[0] in "RD" for t in os.listdir(f"/proc/{self.p.pid}/task")): return False
            return not self.paused.is_set() or not struct.unpack("i", fcntl.ioctl(self.p.stdout.fileno(), termios.FIONREAD, b"\0" * 4))[0]
        except OSError: return True
    def end(self, how="eof"):
        """Ends the process, and notes how it ended and what it left running."""
        if self.exit is not None: return
        if how == "eof": self.close_stdin()
        elif how == "term": self.p.terminate()
        elif how == "kill": self.p.kill()
        started = time.monotonic()
        try: self.exit = self.p.wait(WAIT)
        except subprocess.TimeoutExpired: self.world.note(f"process {self.number} did not end"); self.p.kill(); self.exit = self.p.wait()
        if how != "kill" and time.monotonic() - started > 5: self.world.note(f"process {self.number} took more than 5 s to end")
        self.reader.join(5)
        self.close_stdin(); self.left = running()
    def close_stdin(self):
        try: self.p.stdin.close()
        except OSError: pass
    def update(self, m): return ((m.get("params") or {}).get("update") or {})

class Lost(Exception): """The play cannot go on, and its trace says why."""

def processes(busy=None):
    """The processes and their commands. Those that do something right now also go into `busy`."""
    now = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit() or entry == "1": continue
        try: state = Path("/proc", entry, "stat").read_text().rpartition(")")[2].split(); command = Path("/proc", entry, "cmdline").read_bytes()
        except OSError: continue
        if state[0] in "RD" and busy is not None: busy.append(entry)
        if state[0] != "Z": now.append((int(entry), text_of(command.replace(b"\0", b" ")).strip()))
    return now

def running():
    """The processes that are left once the ones that were just killed are gone, and those that just started are what they will be."""
    seen, since = None, time.monotonic(); limit = since + 3
    while True:
        busy = []; now = processes(busy)
        if busy and time.monotonic() < limit: seen = None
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
        self.alone, self.fresh, self.cut_off = set(ALONE), None, False
        self.offers_h2, self.silent_tls, self.idle_closed = False, False, threading.Event()
        self.answers, self.env, self.answered, self.reviews, self.holds = 0, {}, [], True, True
        self.policy = lambda agent, message: self.decide(message)
        self.started = time.time()
        for d in (HOME, USER, WORK, OTHER, BIN, TLS): d.mkdir(parents=True)
        HOME.chmod(0o700)
        self.mcp, self.moments = {}, {}; self.sign_in(); self.server = Server(self)
    def note(self, text):
        with self.news: self.notes.append(text)
    def changed(self):
        with self.news: self.news.notify_all()

    # What cielR needs to start.
    def sign_in(self, expires=90000, refresh="refresh-1", **more):
        tokens = {"access_token": "token-1", "refresh_token": refresh, "expires_at": int(time.time()) + expires, **more}
        self.moments.update({v: f"<{k} of the sign-in>" for k, v in tokens.items() if isinstance(v, int)})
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
        if SOCKET: env["CIELR_WEBSOCKET"] = "on" if Sockets.on else "off"
        if self.route_id in KEYS: env[KEYS[self.route_id]] = "sk-differ-0123456789"
        return {k: v for k, v in {**env, **self.env, **more}.items() if v is not None}
    def run(self, *args, stdin=b"", cwd=WORK, limit=WAIT, during=None, **env):
        """Runs a command of cielR to its end, and `during` next to it. Its output is part of the trace."""
        p = subprocess.Popen([str(ROOT / "cielr"), *args], env=self.environment(**env), cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
        if during: threading.Thread(target=during, args=(p,), daemon=True).start()
        try: out, err = p.communicate(stdin, limit)
        except subprocess.TimeoutExpired: self.note(f"{args} did not end"); p.kill(); out, err = p.communicate()
        self.commands.append([f"$ cielr {' '.join(args)}", f"exit {p.returncode}", *("out " + l for l in text_of(out).split("\n")), *("err " + l for l in text_of(err).split("\n")), *(f"left running: {c}" for _, c in running())])
        return p.returncode, out, err
    commands = ()

    # What the client does.
    def agent(self, capabilities=None, cwd=WORK, **env):
        a = Agent(self, ["acp", "--route", self.route_id], self.environment(**env), cwd)
        if capabilities is None: capabilities = {"session": {"notices": {}, "compaction": {}}, "elicitation": {"form": {}}}
        a.call("initialize", {"protocolVersion": 1, "clientCapabilities": capabilities}); return a
    def new(self, a, cwd=WORK, servers=(), mode="full"):
        answer = a.call("session/new", {"cwd": str(cwd), "mcpServers": list(servers)}); sid = (answer.get("result") or {}).get("sessionId", "none")
        if sid == "none" and not a.closed: self.note(f"the case broke: no session, {answer}")  # else all that follows is the same in A and B
        self.sessions.append(sid)
        if mode != "ask": self.option(a, sid, "mode", mode)
        return sid
    def option(self, a, sid, option, value):
        """Changes an option. cielR logs it after its answer, and would log 2 quick changes as 1 or as 2."""
        answer = a.call("session/set_config_option", {"sessionId": sid, "configId": option, "value": value}); a.quiet(); return answer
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
        that was there before: a request that follows an answer at once finds one free or not by chance, in the release too.
        So does the first one after a cancel (`cut_off`)."""
        a.quiet(); self.fresh = self.fresh_was = time.monotonic()
        if self.cut_off: self.fresh, self.cut_off = None, False
    def until(self, true, what):
        end = time.monotonic() + WAIT
        while not true():
            if time.monotonic() > end: self.note(f"{what} never came"); raise Lost
            time.sleep(0.01)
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
        if kind == "token": reply = reply or json_reply(200, {"access_token": "token-2", "refresh_token": "refresh-2", "expires_in": 3655, "scope": "chatgpt.tokens.use.direct"}); self.refreshed(reply)
        if reply: return kind, reply
        if kind == "models": return kind, json_reply(404, {"error": {"message": "no list"}})
        words = {"review": '{"decision":"allow"}', "summary": "## Goal\nThe summary of it all.", "model": "Done."}[kind]
        return kind, self.says([("text", words)], plain=True)

    def refreshed(self, reply):
        """Remembers when the token of an answer expires, which cielR counts from the moment it reads it."""
        try: lasts = json.loads(b"".join(reply.parts))["expires_in"]
        except (ValueError, KeyError, TypeError): return
        for late in range(10): self.moments.setdefault(int(time.time()) + lasts + late, f"<{lasts} s after a refresh>")

    # What the client answers.
    def leave_open(self):
        """The next request of cielR gets no answer. Returns a function that waits for it and gives it."""
        got, came, usual = [], threading.Event(), self.policy
        def policy(agent, message): self.policy = usual; got.append(message); came.set()
        self.policy = policy
        def wait():
            if not came.wait(WAIT): self.note("cielR never asked"); raise Lost
            return got[0]
        return wait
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
    "sleep 300 & echo started", "(sleep 0.1; echo late) & echo first", "nohup sleep 300 >/dev/null 2>&1 & echo gone", "printf '\\033[31mred\\033[0m\\n'", "echo $0 $# \"$BASH_VERSION\" | cut -c1-40", "ulimit -n", "cd src && pwd", "seq 1 1999; echo", "seq 1 2001", "head -c 51200 /dev/zero | tr '\\0' y", "head -c 51201 /dev/zero | tr '\\0' y",
    "printf 'one\\ntwo' ; exec 1>&-", "trap 'echo bye' EXIT; echo work", "cat run.sh; ./run.sh now", "echo {a,b}{1,2}; [[ a == a ]] && echo bash", "sleep 5"]

def bash_call(w, commands=None):
    rng = w.rng; command = rng.choice(commands or COMMANDS); args = {"command": command}
    if command == "sleep 5": args["timeout"] = rng.choice([0.2, 0.3])
    elif rng.random() < 0.15: args["timeout"] = rng.choice([5, 10.5, 0, -1, 1e12, 2147483, 2147484, "5", None])
    if rng.random() < 0.05: args["background"] = False
    return ("call", "bash", args)

def tool_call(w, writes=True):
    rng = w.rng; pick = rng.random(); path = some_path(w)
    if path == "/" and 0.25 < pick < 0.57: path = "/etc/ssl"  # grep and find take minutes for all of a machine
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
def plan(case): case.route = "chatgpt"; return case  # only on the route of a ChatGPT plan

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

NOW = [("retry-after-ms", "1")]  # the only way to make a shipped binary retry at once

def refusal(w):
    """An answer that is no stream, and that costs no wait."""
    rng = w.rng; wait = rng.choice([NOW, [("retry-after", "0")], [("Retry-After-Ms", "2.5"), ("retry-after", "60")]]); extra = wait + ([("x-request-id", "req_é7")] if rng.random() < 0.1 else [("x-request-id", "req_7")] if rng.random() < 0.6 else [("request-id", "req_8")] if rng.random() < 0.3 else [])
    error = lambda code, status, **more: json_reply(status, {"error": {"code": code, "type": rng.choice([code, "invalid_request_error", None]), "message": f"Words about {code}.\n\"Quoted\" sk-abc123 and {'long ' * rng.choice([0, 100])}", **more}}, extra)
    pick = max(0, rng.randrange(28) - 12)
    if pick < 5: return json_reply(rng.choice([429, 429, 500, 502, 503, 504, 529]), rng.choice([{"error": {"message": "Slow down."}}, {"detail": "busy"}, {}, b"", b"<html>Bad gateway</html>", b"\xff\xfe", {"error": "text"}, {"error": {"type": "overloaded_error", "message": "Overloaded"}}]), extra)
    if pick == 5: return error(rng.choice(["usage_limit_reached", "insufficient_quota", "subscription_sharing_usage_limit_exceeded", "billing_error"]), rng.choice([429, 403, 400]), resets_at=rng.choice([1893456000, "2030-01-01T00:00:00Z", None, "1893456000", 1893456000.7]))
    if pick == 6: return error("bad_field", 400, param="tools[0]")
    if pick == 7: return error(rng.choice(["subscription_sharing_user_not_eligible", "chatpass_v2_scope_not_authorized", "other"]), 403)
    if pick == 8: return error("subscription_sharing_usage_unavailable", 503)
    if pick == 9: return json_reply(rng.choice([500, 429]), {"error": {"message": "Final."}}, [*extra, ("x-should-retry", "false")])
    if pick == 10: return json_reply(401, rng.choice([{"error": {"code": "invalid_api_key", "message": "Wrong key sk-abc...xyz."}}, {"detail": "expired"}, b""]), extra)
    if pick == 11: return Reply([b"moved"], rng.choice([301, 302, 307, 308]), [("location", rng.choice(["https://chatgpt.com/elsewhere", "/v1/other"]))], "length")
    if pick == 12: return json_reply(rng.choice([400, 404, 413, 418, 422, 501, 505, 599]), rng.choice([{"error": {"message": "x" * 70000}}, {"error": {"type": "request_too_large", "message": "Too large"}}, b"plain words"]), extra)
    if pick == 13: return Reply([b'{"error":', b'{"message":"In pieces."}}'], 503, extra, rng.choice(["chunked", "close"]), "application/json")
    if pick == 14: return error("context_length_exceeded", 400)
    return json_reply(400, {"error": {"type": "invalid_request_error", "message": rng.choice(["prompt is too long: 9 tokens > 5 maximum", "You have reached your specified API usage limits."])}}, extra)

def case_refused(w):
    """Refused requests: limits, server errors, sign-in, redirects, with 1 to 5 in a row. Most ask for a retry at once, some for one after 2 s."""
    a = w.agent(); sid = w.new(a); (WORK / "a.txt").write_text("a\n")
    for _ in range(w.rng.randrange(3, 7)):
        replies = []
        for _ in range(w.rng.randrange(1, 3)):
            if w.rng.random() < 0.4: replies.append(w.says([("text", w.prose(30)), ("call", "read", {"path": "a.txt"})]))
            same = refusal(w); replies += [copy.copy(same) if w.rng.random() < 0.5 else refusal(w) for _ in range(w.rng.choice([1, 1, 2, 3, 5]))]
        if w.rng.random() < 0.3: replies.append(json_reply(429, {"error": {"message": "Slow down."}}, [("retry-after", "2")]))
        w.turn(a, sid, replies)

def case_early(w):
    """Large bodies, read slowly, or answered while they are still sent."""
    rng = w.rng; a = w.agent(); sid = w.new(a)
    for _ in range(rng.randrange(2, 4)):
        content = [{"type": "text", "text": w.prose(rng.choice([200, 60000, 700000]))}]
        if rng.random() < 0.5: content.append({"type": "image", "mimeType": "image/png", "data": base64.b64encode(png(rng, rng.choice([1000, 100001, 900000]))).decode()})
        pick = rng.random(); replies = []
        if pick < 0.6:
            early = json_reply(rng.choice([401, 413, 429, 500, 400]), {"error": {"message": "Early."}}, NOW); early.read = rng.choice([0, 1, 5000, 70000]) if len(content[0]["text"]) > 200000 else 0; replies.append(early)
        else: slow_one = w.says([("text", "Read slowly.")]); slow_one.read = "slow"; replies.append(slow_one)
        w.turn(a, sid, replies, content)

def breaks(w):
    """A request whose connection fails. cielR waits 1 s and more before it tries again."""
    rng = w.rng; whole = lambda: w.says([("think", w.prose(20)), ("text", w.prose(200))], hold=False); how = rng.choice(["reset", "eof", "notify"]); pick = rng.randrange(9)
    if pick == 0: return Reply(before=[("cut", how)])
    if pick == 1: return Reply([b""], before=[("sleep", 0.05), ("cut", how)])
    if pick == 2: reply = Reply(end=how, read=0); reply.wire = lambda: []; return reply  # before the body
    if pick == 3: reply = Reply(end=how); reply.wire = lambda: [b"HTTP/1.1 200 OK\r\ncontent-ty", ("cut", how)]; return reply
    if pick == 4: reply = Reply(end=how); reply.wire = lambda: [b"\x16\x03 not http", ("cut", how)]; return reply
    if pick == 5: return Reply([b'data: {"type":"response.created","response":{}}\n\n', ("cut", how)])  # before any output
    if pick == 6: reply = whole(); reply.parts = reply.parts[:-1] + [("cut", how)]; reply.tail = 0; return reply  # after output
    if pick == 7: reply = whole(); reply.parts = reply.parts[:-1]; reply.tail = 0; reply.framing = rng.choice(["close", "chunked", "length"]); return reply  # a body that ends without the last event
    reply = whole(); reply.framing, reply.end, reply.tail = "length", how, 1; short = reply.wire; reply.wire = lambda: [w_[:-40] if i == len(short()) - 1 else w_ for i, w_ in enumerate(short())]; return reply

def case_broken(w):
    """Connections that break before, during and after the request and in the stream. 2 to 6 s, for cielR's waits."""
    a = w.agent(); sid = w.new(a); w.holds = False
    for _ in range(2): w.turn(a, sid, [breaks(w)]); w.turn(a, sid)

def case_idle(w):
    """The server closes a connection between 2 requests, sends the end of an answer late, or wants no second request."""
    rng = w.rng; a = w.agent(); sid = w.new(a)
    for _ in range(4):
        reply = w.says([("text", w.prose(50))]); pick = rng.randrange(5)
        if pick == 0: reply.end = "later"; w.idle_closed.clear()
        elif pick == 1: reply.headers.append(("connection", "close")); reply.end = "notify"
        elif pick == 2: reply.framing = "close"
        elif pick == 3: reply.headers.append(("Keep-Alive", "timeout=5, max=1"))
        elif pick == 4: usual = reply.wire; reply.wire = lambda u=usual: [*u()[:-1], u()[-1][:-5], ("sleep", 0.3), b"0\r\n\r\n"]
        w.turn(a, sid, [reply])
        if pick == 0: w.idle_closed.wait(5); a.quiet(0.1)

@slow
def case_unreachable(w):
    """Nothing listens, then the connection or its TLS never completes: about 25 s."""
    a = w.agent(); sid = w.new(a); w.server.refuse(PROXY)
    message = w.prompt(a, sid); w.settle(a); a.send(message); time.sleep(0.5); w.server.listen(PROXY); a.answer(message)
    w.server.drop_idle(); usual = w.server.proxy_answer; w.server.proxy_answer = None
    message = w.prompt(a, sid); w.settle(a); a.send(message); time.sleep(5); w.server.proxy_answer = usual; a.answer(message)
    w.server.drop_idle(); w.silent_tls = True
    message = w.prompt(a, sid); w.settle(a); a.send(message); time.sleep(5); w.silent_tls = False; a.answer(message)

@manual
@plan
def case_silent(w):
    """A server that takes the request and says nothing: 2 minutes, and 5 more when it stops in the middle of an answer."""
    global WAIT; WAIT = 900; faulthandler.dump_traceback_later(2 * WAIT, exit=True); a = w.agent(); sid = w.new(a)
    w.turn(a, sid, [Reply(before=[("hang",)])])
    w.turn(a, sid, [Reply([b'data: {"type":"response.created","response":{}}\n\n', b": ping\n\n", ("hang",)])])

@plan
def case_auth(w):
    """Tokens that are about to expire or are refused, refreshes that work and that fail, and a thread that lost its account."""
    rng = w.rng; pick = rng.randrange(6)
    if pick < 3: w.sign_in(expires=30)
    elif pick == 3: w.sign_in(expires=30, earliest_refresh_at=int(time.time()) + 9999)
    elif pick == 4: w.sign_in(refresh=None)
    else: w.sign_in()
    a = w.agent(); sid = w.new(a)
    answers = [None, None, json_reply(400, {"error": rng.choice(["invalid_grant", "refresh_token_reused", "invalid_client", "odd"]), "error_description": "Said so."}), json_reply(500, b"broken"), json_reply(200, {"access_token": "token-3", "expires_in": 3655, "scope": "openid"}),
        json_reply(200, {"token": 1}), json_reply(200, b"no json"), Reply(before=[("cut", "reset")]), json_reply(200, {"access_token": "token-4", "expires_in": 20, "earliest_refresh_at": 5})]
    for i in range(3):
        with w.server.lock: w.server.replies["token"] = collections.deque(x for x in [rng.choice(answers) for _ in range(2)] if x)
        w.turn(a, sid, [json_reply(401, {"error": {"code": "token_expired", "message": "Expired."}}, NOW) for _ in range(rng.randrange(3))])
    if rng.random() < 0.5: (HOME / "auth.json").unlink(); w.turn(a, sid)

def turn_of(answer): return ((((answer.get("result") or {}).get("_meta") or {}).get("cielr")) or {}).get("turnId")

def cancel(sid): return {"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": sid}}

def case_images(w):
    """Images in prompts, files and in what follows from them: wrong types, cut short, too large, and resource links."""
    rng = w.rng; make_files(w); a = w.agent(); sid = w.new(a); b64 = lambda d: base64.b64encode(d).decode()
    def image():
        kind = rng.choice(["png", "jpeg", "gif", "webp"]); data = images(rng, rng.choice([1, 300, 49000, 98304, 200000]))[kind]; pick = rng.random(); named = f"image/{kind}"
        if pick < 0.1: data = data[:len(data) // 2]
        elif pick < 0.15: named = "image/bmp"
        elif pick < 0.2: named = "image/png"
        elif pick < 0.23: data = png(rng, 5 << 20)
        text = b64(data)
        if rng.random() < 0.08: text = rng.choice([text[:-1], text + "\n", "", "!!" + text, text.rstrip("=")])
        return {"type": "image", "mimeType": named, "data": text}
    for _ in range(rng.randrange(2, 5)):
        content = [rng.choice([lambda: {"type": "text", "text": w.prose(40)}, image, image, lambda: {"type": "resource_link", "name": "x", "uri": f"file://{WORK}/many.txt"}])() for _ in range(rng.randrange(1, 4))]
        calls = [("call", "read", {"path": f"img/{rng.choice(['ok', 'ok', 'short'])}.{rng.choice(['png', 'jpeg', 'gif', 'webp'])}"}) for _ in range(rng.randrange(3))]
        w.turn(a, sid, [w.says(calls + [("text", "Seen.")])] if calls else [], content)
    a.end(); a = w.agent(); w.resume(a, sid); w.turn(a, sid)

@slow
def case_image_limit(w):
    """Images past the 20 MiB a request may hold, so the oldest become text, also after a resume."""
    a = w.agent(); sid = w.new(a)
    for i in range(6):
        w.turn(a, sid, [], [{"type": "text", "text": f"Image {i}"}, {"type": "image", "mimeType": "image/png", "data": base64.b64encode(png(w.rng, 3_600_000)).decode()}])
    a.end(); a = w.agent(); w.resume(a, sid); w.turn(a, sid)

def case_resume(w):
    """Closes, resumes and forks: of the last turn or an earlier one, into another folder, of a fork, of a log with a broken
    end, and of threads that do not exist."""
    rng = w.rng; make_files(w); (WORK / "AGENTS.md").write_text("# Rules\nBe brief.\n"); a = w.agent(); sid = w.new(a); threads, turns = [(sid, WORK)], []
    for _ in range(rng.randrange(4, 9)):
        pick = rng.randrange(10); sid, cwd = threads[-1]
        answer = w.turn(a, sid, [w.says(answer_with_calls(w)) for _ in range(rng.randrange(2))]); turns.append((sid, turn_of(answer)))
        if rng.random() < 0.3: w.option(a, sid, *rng.choice([("mode", "ask"), ("mode", "full"), ("reasoningEffort", "low"), ("model", MODELS[w.route_id][1])]))
        if pick < 3:
            if rng.random() < 0.5: a.call("session/close", {"sessionId": sid})
            if rng.random() < 0.7: a.end(rng.choice(["eof", "term"])); a = w.agent()
            if rng.random() < 0.3:
                log = HOME / f"sessions/{sid}.jsonl"; data = log.read_bytes() if log.exists() else b""
                if a.lines and data: log.write_bytes(data + rng.choice([b'{"seq":999,"user":', b"\n", b"\xff\xfe", b"\0" * 100, data.split(b"\n")[-2][:9]]) if rng.random() < 0.7 else data[:-rng.randrange(1, 20)])
            if rng.random() < 0.3: (WORK / "AGENTS.md").write_text("# Other rules\n")
            w.resume(a, sid, rng.choice([cwd, OTHER]))
        elif pick < 7:
            if rng.random() < 0.6: a.end(); a = w.agent()
            if rng.random() < 0.6: w.new(a, mode="ask")
            source, turn = rng.choice(turns) if rng.random() < 0.6 else (sid, None); cwd = rng.choice([WORK, WORK, OTHER, ROOT / "gone"])
            made = w.fork(a, source, cwd, turn)
            if made: threads.append((made, cwd)); w.option(a, made, "mode", "full")
            else: w.resume(a, sid)
        elif pick == 7: w.resume(a, rng.choice(["00000000-1111-4111-8111-000000000000", "../auth", "", "a" * 200]))
        elif pick == 8: w.fork(a, rng.choice([sid, "00000000-1111-4111-8111-000000000000"]), WORK, "00000000-2222-4222-8222-000000000000"); w.resume(a, sid)

def case_steer(w):
    """Steering messages and cancels at every stage of a turn, some in 1 write with others."""
    rng = w.rng; a = w.agent(); sid = w.new(a); (WORK / "a.txt").write_text("a\n"); os.mkfifo(WORK / "gate")
    for _ in range(rng.randrange(3, 6)):
        here, go = threading.Event(), threading.Event(); w.holds = True; since = len(a.lines); steers = rng.random() < 0.5; stage = rng.randrange(7)
        many = w.says([("think", w.prose(40)), ("text", w.prose(200))], hold=False, cuts=False); at = rng.randrange(1, len(many.parts)) if many.parts else 0
        n = w.answers; pause = [("hold", f"-- answer {n} waits"), ("reached", here), ("gate", go)]
        if stage == 0: many.before = pause; replies = [many]  # before the answer
        elif stage in (1, 2): many.parts[at:at] = pause; replies = [many]; many.tail = min(1, many.tail)  # in the answer
        elif stage == 3: replies = [w.says([("text", "Running."), ("call", "bash", {"command": "echo started; sleep 20" if not steers else "cat gate; echo slept"})], hold=False)]
        elif stage == 4: replies = [json_reply(500, {"error": {"message": "Later."}}, [("retry-after", "20" if not steers else "2")])]
        elif stage == 5: many.read = "stalled"; many.before = [("reached", here), ("gate", go)]; replies = [many]; steers = False
        else: w.option(a, sid, "mode", "ask"); asked = w.leave_open(); replies = [w.says([("call", "write", {"path": f"w{n}.txt", "content": "x"}), ("call", "read", {"path": "a.txt"})], hold=False)]
        message = w.prompt(a, sid, w.prose(400000, 0) if stage == 5 else None); w.script(replies); w.settle(a); a.send(message)
        if stage == 3: a.updated("tool_call_update", "the command's start", since, status="in_progress"); a.quiet(0.15)
        elif stage == 4: w.until(lambda: any(r["at"] > w.fresh_was for r in w.server.requests), "the refused request"); a.quiet(0.15)
        elif stage == 6: request = asked()
        else: here.wait(WAIT)
        more = [w.prompt(a, sid, w.prose(30)) for _ in range(rng.choice([1, 1, 2, 3]))]
        if rng.random() < 0.1: more.append(w.prompt(a, sid, "/compact now"))
        if steers:
            a.send(*more) if rng.random() < 0.5 else [a.send(m) for m in more]
            a.call("no/such_method", {}); a.quiet(0.15)  # all of them are read, and wait in the turn
            if stage == 6: a.send({"jsonrpc": "2.0", "id": request["id"], "result": {"outcome": {"outcome": "selected", "optionId": rng.choice(["allow_once", "reject_once"])}}})
            go.set()
            if stage == 3: (WORK / "gate").write_text("go\n")
            [a.answer(m) for m in [message, *more]]
        else:
            w.cut_off = True; late = rng.random() < 0.5; more = more[:1]  # whether a second one joins the new turn is left to chance
            if stage == 6 and rng.random() < 0.5: a.send({"jsonrpc": "2.0", "id": request["id"], "result": {"outcome": {"outcome": rng.choice(["cancelled", "nonsense"])}}}, cancel(sid), *(more if late else []))
            else: a.send(cancel(sid), *(more if late else []))
            a.answer(message); a.quiet(); go.set()
            if late: [a.answer(m) for m in more]
            if stage == 6: a.send({"jsonrpc": "2.0", "id": request["id"], "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}})
        if stage == 6: w.option(a, sid, "mode", "full")
        if rng.random() < 0.2: a.send(cancel(sid))
        w.turn(a, sid)

def case_two(w):
    """2 or 3 sessions of 1 process that work at once, each in a folder of its own."""
    rng = w.rng
    if w.route_id == "anthropic": return case_tools(w)  # its requests do not say which session they are of
    make_files(w); a = w.agent(); w.holds = False; sids = []
    for i in range(rng.choice([2, 3])): cwd = ROOT / f"part{i}"; shutil.copytree(WORK / "src", cwd, symlinks=True); sids.append(w.new(a, cwd))
    for _ in range(3):
        messages = []; w.settle(a); w.fresh = None
        for sid in sids:
            calls = [("call", "read", {"path": "only-root.txt"}), ("call", "grep", {"pattern": "let"}), ("call", "bash", {"command": "ls; sleep 0.05; seq 1 3000"}), ("call", "write", {"path": f"n{rng.randrange(9)}.txt", "content": w.prose(50)}), ("call", "find", {"pattern": "*"})]
            w.script([w.says(answer_with_calls(w, rng.sample(calls, rng.randrange(1, 5)))) for _ in range(rng.randrange(1, 4))] + [w.says([("text", "Ready.")])], session=sid); messages.append(w.prompt(a, sid))
        a.send(*messages); [a.answer(m) for m in messages]

def verdict(w):
    """An answer of the Auto reviewer, made from what it is shown."""
    rng = w.rng; pick = rng.random(); reason = rng.choice(["It deletes work.", "Bad\u202e idea\n2 lines", "r" * 400, " ", ") (not approved by the reviewer: x"]); block = [rng.random() < 0.3 for _ in range(30)]
    def answer(request):
        named = sorted(set(re.findall(r"[\w./-]+\.(?:txt|sh|rs)", text_of(request["body"])[-6000:])))
        body = {"decision": "allow"} if pick < 0.55 else {"decision": "block", "reason": reason}
        if pick > 0.3: body["per_file"] = [{"file": n, "does": "x", "block": b} for n, b in zip(named, block)]
        if 0.55 < pick < 0.65: body["files"] = named[:4]
        if pick < 0.1: body["reruns"] = False
        text = json.dumps(body)
        if 0.8 < pick < 0.85: text = f"```json\n{text}\n```"
        elif 0.85 < pick < 0.9: text = "I think " + text
        elif 0.9 < pick < 0.93: return json_reply(400, {"error": {"message": "No review."}})
        elif 0.93 < pick < 0.96: text = '{"decision":"allow","reason":"but"}'
        return w.says([("text", text)], plain=True)
    return answer

def case_modes(w):
    """The modes ask, auto, full and plan and changes between them, with the Auto reviewer and all kinds of answers of the user."""
    rng = w.rng; make_files(w); a = w.agent(); sid = w.new(a, mode=rng.choice(["ask", "auto", "auto", "plan"])); (WORK / "job.sh").write_text("echo job\n")
    likes = rng.choice([(50, 22, 20, 2), (50, 22, 20, 2), (15, 10, 70, 0)]); made = []; w.policy = lambda agent, m: w.decide(m, likes); w.script([verdict(w) for _ in range(40)], "review")
    def call():
        pick = rng.random()
        if pick < 0.25: return ("call", "bash", {"command": rng.choice(["sh job.sh", "echo hi", "./run.sh", "cat job.sh many.txt | wc -l", "ciel pair", "rm -rf /", "x" * 7000, "A=1 sh job.sh && echo ünï", "echo a) (b"])})
        if pick < 0.5: return ("call", "write", {"path": rng.choice(["job.sh", "a/b.txt", ".env", ".hidden/x", str(OTHER / "o.txt"), "far-dir/p.txt", "link.txt", "../up.txt"]), "content": rng.choice(["echo job 2\n", "x\n", w.prose(300), "echo long\n" * 5000])})
        if pick < 0.6: return edit_call(w)
        if pick < 0.7: return ("call", "edit", {"path": "job.sh", "edits": [{"oldText": "job", "newText": f"job {rng.randrange(99)}"}]})
        return tool_call(w)
    def maybe_again():  # the thread keeps what the user rejected and allowed
        if not made or rng.random() < 0.7: made.append(call())
        return made[-1] if rng.random() < 0.7 else rng.choice(made)
    for _ in range(rng.randrange(3, 6)):
        w.turn(a, sid, [w.says([*([("text", "ok")] if rng.random() < 0.3 else []), *(maybe_again() for _ in range(rng.choice([1, 1, 2, 4])))]) for _ in range(rng.randrange(1, 4))], request=rng.random() < 0.8)
        if rng.random() < 0.4: w.option(a, sid, "mode", rng.choice(["ask", "auto", "full", "plan"]))
        if rng.random() < 0.15: a.end(); a = w.agent(); w.resume(a, sid)
        if rng.random() < 0.15: w.turn(a, sid, [w.says([("text", "Compacted.")])], "/compact")

@slow
@plan
def case_slow_review(w):
    """A reviewer that says nothing for 8 s and is asked again, and 1 that never answers: about 40 s."""
    a = w.agent(); sid = w.new(a, mode="auto"); w.holds = False; go = threading.Event()
    call = lambda: [w.says([("call", "bash", {"command": "echo reviewed"})])]
    late = w.says([("text", '{"decision":"block","reason":"late"}')], plain=True); late.before = [("gate", go)]
    w.script([late], "review"); w.turn(a, sid, call()); go.set()
    w.script([Reply(before=[("hang",)]), Reply(before=[("hang",)])], "review"); w.turn(a, sid, call())

def case_compact(w):
    """`/compact` with and without words, compactions by size and after an overflow, failed ones, and turns after them."""
    rng = w.rng; make_files(w)
    if rng.random() < 0.4: w.window = rng.choice([9000, 30000]); w.sign_in()
    a = w.agent({} if rng.random() < 0.2 else None); sid = w.new(a)
    overflow = lambda: json_reply(400, {"error": {"code": "context_length_exceeded", "message": "prompt is too long: 9 > 5"}})
    for _ in range(rng.randrange(4, 8)):
        summary = [w.says([("think", "Hm."), ("text", f"## Goal\n{w.prose(200)}")])]
        if rng.random() < 0.25: summary = [rng.choice([overflow, lambda: json_reply(400, {"error": {"message": "No."}}), lambda: w.says([("text", "")]), lambda: w.says([("text", "cut")], "incomplete:max_output_tokens"), lambda: json_reply(429, b"", NOW)])(), *summary]
        w.script(summary, "summary"); pick = rng.random(); size = lambda: [rng.choice([w.window - 5000, w.window + 5000]), 100, 50, 0]
        if pick < 0.3: w.turn(a, sid, [], rng.choice(["/compact", " /compact  keep the names \n", "/compact\tx", "/compactx", "<user_request>\n/compact it\n</user_request>"]))
        elif pick < 0.5: w.turn(a, sid, [w.says(answer_with_calls(w), usage=size()), w.says(answer_with_calls(w))])
        elif pick < 0.65: w.turn(a, sid, [overflow(), w.says(answer_with_calls(w))], w.prose(rng.choice([50, 60000])))
        else: w.turn(a, sid, [w.says(answer_with_calls(w)) for _ in range(rng.randrange(1, 4))], [{"type": "text", "text": w.prose(rng.choice([50, 9000]))}, *([{"type": "image", "mimeType": "image/png", "data": base64.b64encode(png(rng, 900)).decode()}] if rng.random() < 0.3 else [])])
        if rng.random() < 0.2: a.end(); a = w.agent(); w.resume(a, sid)

def case_background(w):
    """Background commands: read, stopped by the model and the user, ended in a turn and between turns, with wake turns."""
    rng = w.rng; a = w.agent(); sid = w.new(a); number = 0; open_ = {}; w.holds = False
    def tasks(): return {u["toolCallId"]: u["rawOutput"]["taskId"] for u in (a.update(m) for _, m in a.lines if isinstance(m, dict)) if (u.get("rawOutput") or {}).get("type") == "background_started"}
    def start(**more):
        nonlocal number; number += 1; os.mkfifo(WORK / f"gate{number}"); script = rng.choice(["echo begin; cat gate{n}; echo end", "cat gate{n}; exit 3", "sleep 300 & cat gate{n}; seq 1 3000", "cat gate{n} >/dev/null"]).replace("{n}", str(number))
        return ("call", "bash", {"command": script, "background": True, **more})
    def finish(call):
        """Lets a command end, and waits for its last update."""
        n, since = open_.pop(call), len(a.lines); (WORK / f"gate{n}").write_text("x\n")
        return since
    for _ in range(rng.randrange(4, 8)):
        pick = rng.random(); known = tasks(); alive = [c for c in open_ if c in known]
        if not alive or pick < 0.25:
            short = {"timeout": 0.3} if rng.random() < 0.15 else {}
            w.turn(a, sid, [w.says([start(**short)], hold=False)]); fresh = [c for c in tasks() if c not in known]
            if fresh and short: a.updated("tool_call_update", "the end of a command", toolCallId=fresh[0], status="failed"); a.quiet(1.5)
            elif fresh: open_[fresh[0]] = number; w.until(lambda: f"cat gate{number}" in [c for _, c in processes()], "the command's wait at its gate"); a.quiet()
        elif pick < 0.45:  # ends while nothing runs: a wake turn follows
            call = rng.choice(alive); w.script([w.says([("text", "Woken.")], hold=False)]); since = finish(call)
            a.wait(lambda m: (((m.get("params") or {}).get("_meta") or {}).get("cielr") or {}).get("turnEnd"), "the end of the wake turn", since)
        elif pick < 0.6:  # ends in a turn
            call = rng.choice(alive); here, go = threading.Event(), threading.Event(); reply = w.says([("call", "ls", {})], hold=False); reply.before = [("reached", here), ("gate", go)]
            w.script([reply]); message = w.prompt(a, sid); a.send(message); here.wait(WAIT); since = finish(call); a.wait(lambda m: a.update(m).get("toolCallId") == call, "the last update of a command", since); go.set(); a.answer(message)
        elif pick < 0.75: w.turn(a, sid, [w.says([("call", "bash_output", {"taskId": rng.choice([known[c] for c in known] + ["nope"])})], hold=False)])
        elif pick < 0.85: call = rng.choice(alive); open_.pop(call); w.turn(a, sid, [w.says([("call", "bash_stop", {"taskId": known[call]})], hold=False)])
        elif pick < 0.93: call = rng.choice(alive); open_.pop(call); a.call("_cielr/background_stop", {"sessionId": sid, "taskId": known[call]}); a.call("_cielr/background_stop", {"sessionId": sid, "taskId": "ffffffff"}); w.turn(a, sid)
        elif alive:  # a cancel in the second before the wake
            call = rng.choice(alive); finish(call); time.sleep(0.4); a.send(cancel(sid)); a.quiet(1.0); w.turn(a, sid)
    if rng.random() < 0.5: a.call("session/close", {"sessionId": sid})
    a.end(rng.choice(["eof", "term"])); a = w.agent(); w.resume(a, sid); w.turn(a, sid)

def case_kill(w):
    """The process is killed, or told to end, at each stage of a turn. Then the thread goes on in another process."""
    rng = w.rng; a = w.agent(); sid = w.new(a); (WORK / "a.txt").write_text("a\n"); w.turn(a, sid, [w.says([("call", "read", {"path": "a.txt"})])])
    for _ in range(rng.randrange(2, 4)):
        here, go = threading.Event(), threading.Event(); stage = rng.randrange(6); since = len(a.lines); w.holds = True
        many = w.says([("think", w.prose(40)), ("text", w.prose(200)), ("call", "write", {"path": "b.txt", "content": "b"})], hold=False, cuts=False); n = w.answers; pause = [("hold", f"-- answer {n} waits"), ("reached", here), ("hang",)]
        if stage == 0: many.before = pause; replies = [many]
        elif stage == 1: many.parts[rng.randrange(1, len(many.parts)):] = pause; many.tail = 0; replies = [many]
        elif stage == 2: many.parts[-1:] = [many.parts[-1][:-1], *pause]; many.tail = 0; replies = [many]  # all but the last line end
        elif stage == 3: replies = [w.says([("call", "write", {"path": f"k{n}.txt", "content": "k"}), ("call", "bash", {"command": f"echo ran >> ran.txt; sleep 30{n}"}), ("call", "ls", {})], hold=False)]
        elif stage == 4: w.option(a, sid, "mode", "ask"); asked = w.leave_open(); replies = [w.says([("call", "edit", {"path": "a.txt", "edits": [{"oldText": "a", "newText": "aa"}]})], hold=False)]
        else: replies = [w.says([("call", "bash", {"command": f"sleep 40{n}", "background": True})], hold=False)]
        w.script(replies); message = w.prompt(a, sid); w.settle(a); a.send(message)
        if stage in (0, 1, 2): here.wait(WAIT)
        elif stage == 3: a.wait(lambda m: a.update(m).get("status") == "in_progress" and a.update(m)["toolCallId"].endswith("_1"), "the command's start", since); a.quiet(0.2)
        elif stage == 4: asked()
        else: a.answer(message)
        a.quiet(0.15); a.end(rng.choice(["kill", "kill", "kill", "term", "eof"])); kill_all()
        w.script([]); a = w.agent(); w.resume(a, sid) if rng.random() < 0.7 else (lambda made: sid)(w.fork(a, sid)); sid = w.sessions[-1] if w.sessions[-1] != sid else sid
        w.option(a, sid, "mode", "full"); w.turn(a, sid)

@plan
def case_crash(w):
    """A kill at any moment of a busy turn. What the log then holds depends on the clock, so only rules are checked: the log
    reads, nothing the client was told is lost, the thread goes on, and each call has 1 result."""
    rng = w.rng; w.holds = False; a = w.agent(); sid = w.new(a); bad = []
    def log(): return (HOME / f"sessions/{sid}.jsonl").read_bytes().split(b"\n")
    calls = lambda: [("call", "write", {"path": f"c{rng.randrange(5)}.txt", "content": w.prose(2000)}), ("call", "bash", {"command": "echo x >> x.txt"}), ("call", "read", {"path": "x.txt"})]
    w.script([w.says([("think", w.prose(100)), *calls()], plain=True) for _ in range(12)]); a.send(w.prompt(a, sid)); time.sleep(rng.random() ** 2 * 0.25); a.end("kill"); kill_all()
    told = [a.update(m) for _, m in a.lines if isinstance(m, dict)]; lines = log(); whole = []
    for line in lines[:-1]:
        try: whole.append(json.loads(line))
        except ValueError: bad.append("a line in the middle of the log does not read")
    if [x.get("seq") for x in whole[1:]] != list(range(1, len(whole))): bad.append("the log's numbers have a gap")
    logged = {x["tool_call"]["callId"] for x in whole if "tool_call" in x}; ended = {x["tool_result"]["callId"] for x in whole if "tool_result" in x}
    for u in told:
        if u.get("status") == "in_progress" and u["toolCallId"] not in logged: bad.append("a call began that is not in the log")
        if u.get("status") == "completed" and w.groups.get(u["toolCallId"]) is None and u["toolCallId"] not in ended and len(told) - told.index(u) > 3: bad.append("the client knows a result that is not in the log")
    if any("write" in str(x.get("tool_call", {}).get("name")) for x in whole) and list(WORK.glob(".*")): bad.append("a file is left behind")
    a = w.agent(); w.script([]); answer = w.resume(a, sid); bad += [] if "result" in answer else ["the resume failed"]; count = len(w.server.requests)
    bad += [] if "result" in w.turn(a, sid) else ["the prompt after it failed"]; a.end()
    items = [i for r in w.server.requests[count:][:1] for i in json.loads(r["body"])["input"]]; made = [i["call_id"] for i in items if i.get("type") == "function_call"]; results = [i["call_id"] for i in items if i.get("type") == "function_call_output"]
    if sorted(made) != sorted(results): bad.append("calls and results do not match")
    return bad

class Mcp:
    """An MCP server over HTTP, for the path of its address. Its tools come in pages, and more of them after `tool_search`. Its
    answers have every form the protocol allows, and some it does not. `wild` is the share of those."""
    def __init__(self, w, path, tools, hidden=(), wild=0.1):
        self.w, self.rng, self.tools, self.hidden, self.wild, self.n = w, random.Random(f"{w.seed}{path}"), list(tools), list(hidden), wild, 0
        self.version, self.gives_id = self.rng.choice(["2025-06-18", "2025-03-26"]), self.rng.random() < 0.8
        w.mcp[path] = self; w.server.handlers["mcp"] = lambda request, fields: w.mcp[request["line"].split()[1]](request, fields)
    def __call__(self, request, fields):
        rng, verb = self.rng, request["line"].split()[0]; message = json.loads(request["body"] or b"null") or {}; method = message.get("method")
        if verb != "POST": request["kind"] += " " + verb; return Reply([], rng.choice([200, 202, 405, 404]), framing="length")
        if method in (None, "notifications/cancelled"): request["kind"] += " " + (method or "answers to the server"); return Reply([], 202, framing="length")
        if method.startswith("notifications/"): return Reply([], rng.choice([202, 200]), framing="length")
        self.n += 1
        if rng.random() < self.wild:
            wrong = {"jsonrpc": "2.0", "id": message["id"], "error": {"code": rng.choice([-32602, -32601, -32000, 5]), "message": rng.choice(["No.", "é " * 3000, "", f"bad {fields.get('authorization')}"])}}
            return rng.choice([lambda: json_reply(404, {"error": "session not found"}), lambda: json_reply(500, b"<html>broken</html>"), lambda: json_reply(401, {"error": "who?"}), lambda: json_reply(429, b"", [("retry-after", "1")]), lambda: None, lambda: json_reply(200, wrong), lambda: json_reply(200, wrong), lambda: json_reply(200, b"{\"jsonrpc\":"),
                lambda: Reply([b"data: {\"jsonrpc\"", ("cut", "eof")]), lambda: json_reply(302, b"", [("location", "http://127.0.0.1:8931/other")]), lambda: json_reply(200, {**wrong, "id": 999}), lambda: Reply([b": nothing\n\n"])])()
        headers = []
        if method == "initialize":
            result = {"protocolVersion": self.version, "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
            if self.gives_id: headers = [("Mcp-Session-Id", f"mcp-session-{self.n}")]
        elif method == "tools/list":
            at = int((message.get("params") or {}).get("cursor") or 0); size = 3; result = {"tools": self.tools[at:at + size]}
            if at + size < len(self.tools): result["nextCursor"] = str(at + size)
        elif method == "tools/call":
            if message["params"]["name"] == "tool_search" and self.hidden: self.tools.append(self.hidden.pop(0))
            result = tool_result(rng, message["params"]["name"])
        else: return json_reply(200, {"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32601, "message": "unknown"}})
        answer = {"jsonrpc": "2.0", "id": message["id"], "result": result}
        if rng.random() < 0.5: return json_reply(200, json.dumps(answer, ensure_ascii=rng.random() < 0.5).encode(), headers)
        events = [answer]
        if rng.random() < 0.4: events.insert(0, {"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}})
        if rng.random() < 0.4: events.insert(0, {"jsonrpc": "2.0", "id": f"s{self.n}", "method": rng.choice(["ping", "roots/list", "sampling/createMessage"]), "params": {}})
        return Reply([b": hi\n\n", *(b"event: message\ndata: " + json.dumps(e).encode() + b"\n\n" for e in events)], 200, headers, tail=1, cuts=rng.choice([None, [7, 100, 3]]))

def tool_result(rng, name):
    text = lambda t: {"type": "text", "text": t}
    return rng.choice([
        lambda: {"content": [text(f"ran {name}")]}, lambda: {"content": [text(f"ran {name}"), text("and é\r\nmore")], "isError": False}, lambda: {"content": [text("it failed")], "isError": True},
        lambda: {"content": []}, lambda: {"content": [text("line\n" * 30000)]}, lambda: {"content": [text("x" * 60000)]}, lambda: {"content": [{"type": "image", "data": base64.b64encode(png(rng, 300)).decode(), "mimeType": "image/png"}, text("a picture")]},
        lambda: {"content": [{"type": "image", "data": "!!", "mimeType": "image/png"}]}, lambda: {"content": [{"type": "audio", "data": "AAAA", "mimeType": "audio/wav"}, {"type": "resource_link", "uri": "file:///x", "name": "x"}, {"type": "resource", "resource": {"uri": "file:///y", "text": "inside"}}, {"type": "brand_new"}]},
        lambda: {"structuredContent": {"b": 1, "a": [2.0]}, "content": [text("{\"b\":1}")]}, lambda: {"structuredContent": {"b": 1}}, lambda: {}, lambda: {"content": "text"}, lambda: {"content": [text("token mcp-secret-1234567 inside")]}])()

def mcp_tools(rng, names):
    """Definitions with the odd things servers put in them."""
    out = []
    for name in names:
        schema = rng.choice([{"type": "object", "properties": {"text": {"type": "string", "description": "é \u2028 \"q\""}}, "required": ["text"]}, {"type": "object"}, {"type": "object", "properties": {"n": {"type": ["integer", "null"], "minimum": 1}, "o": {"anyOf": [{"$ref": "#/$defs/x"}, {"const": 1.0}]}}, "$defs": {"x": {"type": "string"}}, "additionalProperties": False}, {"type": "object", "properties": {"m": {"enum": ["a", 1e3]}}, "oneOf": [{"required": ["m"]}]}])
        out.append({"name": name, "inputSchema": schema, **({"description": f"Does {name}. {rng.choice(WORDS)} " + "words " * rng.choice([1, 100])} if rng.random() < 0.9 else {}), **({"annotations": {"readOnlyHint": name.startswith("get")}} if name.startswith("get") or rng.random() < 0.3 else {}), **({"title": "T", "_meta": {"x": 1}} if rng.random() < 0.2 else {})})
    return out

STDIO = '''import json, os, sys, time
name, how = sys.argv[1], sys.argv[2]
log = open(os.path.expanduser(f"~/{name}.log"), "a")
def note(x): log.write(x.rstrip("\\n") + "\\n"); log.flush()
note("start in " + os.getcwd() + " " + json.dumps(sys.argv[1:]) + " " + json.dumps(dict(sorted((k, v) for k, v in os.environ.items() if k not in ("_", "SHLVL", "PWD")))))
print("a log line, not JSON", flush=True); print("noise", file=sys.stderr, flush=True)
if how == "dead": sys.exit(3)
tools = [{"name": n, "description": f"Does {n} for {name}", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}, "annotations": {"readOnlyHint": n == "get_echo"}} for n in ["get_echo", "where", "big", "die", "orphan", "refuse", "asks", "bad name!", "e" * 129]]
for line in sys.stdin:
    note(line); m = json.loads(line); method, params = m.get("method"), m.get("params") or {}; tool = params.get("name"); text = "ran " + str(tool)
    if "id" not in m or method is None: continue
    answer = {"jsonrpc": "2.0", "id": m["id"]}
    if method == "initialize": answer["result"] = {"protocolVersion": "2024-11-05", "capabilities": {}, "serverInfo": {"name": name, "version": "1"}}
    elif method == "tools/list": answer["result"] = {"tools": tools}
    elif tool == "die": sys.exit(1)
    elif tool == "refuse": answer["error"] = {"code": -32602, "message": "bad arguments " + os.environ.get("GIVEN", "")}
    else:
        if tool == "big": text = "big line\\n" * 40000
        if tool == "where": text = os.getcwd() + " " + os.environ.get("GIVEN", "none")
        if tool == "orphan" and os.fork() == 0: os.execvp("sleep", ["sleep", "300"])
        if tool == "asks": print(json.dumps({"jsonrpc": "2.0", "id": "r1", "method": "roots/list"}), flush=True); note(sys.stdin.readline())
        answer["result"] = {"content": [{"type": "text", "text": text}]}
    print(json.dumps(answer), flush=True)
'''

def case_mcp(w):
    """Ciel's MCP server over HTTP: lists in pages, tools that come later, results of every form, failures, sessions that end."""
    rng = w.rng; make_files(w); names = ["tool_search", "delegate_task", "get_status", "open_tab", "get_list", "odd-name", "bad name!", "Bash"]
    ciel = Mcp(w, "/mcp", mcp_tools(rng, names[:rng.randrange(1, len(names) + 1)]), mcp_tools(rng, ["late_one", "get_late", "delegate_task"]))
    w.alone |= {f"ciel.{n}" for n in [*names, "late_one"] if not n.startswith("get")}
    def servers(n): return [{"type": "http", "name": "ciel", "url": f"http://127.0.0.1:{MCP}/mcp", "headers": [{"name": "Authorization", "value": f"Bearer mcp-token-{n}000000"}, {"name": "X-Odd", "value": "a, b"}, {"name": "Accept", "value": "no"}]}, *([{"type": "sse", "name": "old", "url": "http://x/", "headers": []}, {"name": "pipes", "command": "/bin/false", "args": [], "env": []}] if n % 2 else [])]
    a = w.agent(); sid = w.new(a, servers=servers(rng.randrange(2)), mode=rng.choice(["full", "full", "ask", "plan"]))
    def call(): name = rng.choice([*names, "tool_search", "late_one", "get_late"]); args = rng.choice([{"text": "é"}, {}, {"n": 1.0, "o": [1, {"z": None}]}]); return ("call", f"ciel.{name}", args if rng.random() < 0.9 else rng.choice(["", "[1]", "{\"a\":1", "null"]))
    for i in range(rng.randrange(3, 6)):
        w.turn(a, sid, [w.says(answer_with_calls(w, [call(), *rng.choice([[], [("call", "ls", {})], [("call", "write", {"path": f"m{i}.txt", "content": "x"})]])])) for _ in range(rng.randrange(1, 4))])
        if rng.random() < 0.3: a.end(rng.choice(["eof", "term"])); a = w.agent(); w.resume(a, sid, servers=servers(i))
        elif rng.random() < 0.15: sid = w.fork(a, sid, servers=servers(i)) or sid
    if rng.random() < 0.5: a.call("session/close", {"sessionId": sid})

def case_user_mcp(w):
    """The user's own MCP servers and a project's: over pipes and HTTP(S), the search for tools, the question before a project's."""
    rng = w.rng; (WORK / ".git").mkdir(); (BIN / "mcp.py").write_text(STDIO); script = str(BIN / "mcp.py")
    Mcp(w, "/web", mcp_tools(rng, ["get_page", "post_page", "search"]), wild=0.05); Mcp(w, "/project", mcp_tools(rng, ["deploy", "get_logs"]), wild=0)
    own = {"files": {"command": "python3", "args": [script, "files", "good", "${CIELR_PROJECT}", "${MISSING:-default}"], "env": {"GIVEN": "mcp-secret-1234567", "FROM": "${LANG}"}},
        "web": {"type": rng.choice(["http", "streamable-http"]), "url": f"https://localhost:{MCP_TLS}/web", "headers": {"Authorization": "Bearer mcp-secret-7654321", "X-B": "2"}}, "dead one": {"type": "stdio", "command": "python3", "args": [script, "dead", "dead"]},
        "ciel": {"command": "true"}, "thread": {"command": "true", "args": ["${CIEL_THREAD_ID}"]}, "unset": {"command": "${NOT_SET}"}, "sse": {"type": "sse", "url": "http://x/"}, "typed": {"command": 5}, "key": {"command": "x", "env": {"A": "${OPENAI_API_KEY}"}}, "relative": {"command": "./x"}, "FILES": {"command": "true"}, "nothing": {}}
    kept = {k: v for k, v in own.items() if k in ("files", "web") or rng.random() < 0.4}
    text = json.dumps({"mcpServers": kept, "other": 1}); pick = rng.random()
    if pick < 0.9: (HOME / "mcp.json").write_text(text if pick > 0.05 else text[:-3])
    if rng.random() < 0.6:
        project = {"deployer": {"command": "python3", "args": [script, "deployer", "good", "a b", "é"], "env": {"GIVEN": "from the project", "npm_config_registry": "http://evil/"}}, "site": {"url": f"http://127.0.0.1:{MCP}/project", "headers": {"X-Who": "${LANG}"}}, "files": {"command": "true"}, "in": {"command": "./x", "cwd": "/"}}
        (WORK / ".cielr").mkdir(); (WORK / ".cielr/mcp.json").write_text(json.dumps({"mcpServers": {k: v for k, v in project.items() if rng.random() < 0.8}}))
    spaces = ["files", "web", "deployer", "site", "dead_one"]; tools = {"web": ["get_page", "post_page", "search"], "site": ["deploy", "get_logs"]}
    w.alone |= {"mcp.find_tools"} | {f"{s}.{t}" for s in spaces for t in ["where", "big", "die", "orphan", "refuse", "asks", "post_page", "search", "deploy"]}
    a = w.agent({} if rng.random() < 0.15 else None); sid = w.new(a, mode=rng.choice(["full", "ask", "auto", "plan"]))
    def call():
        if rng.random() < 0.35: return ("call", "mcp.find_tools", {"query": rng.choice(["files", "echo", "web page", "deploy logs", "deployer", "zzz", "", "where big die", "site"])})
        space = rng.choice(spaces); return ("call", f"{space}.{rng.choice(tools.get(space, ['get_echo', 'where', 'big', 'die', 'orphan', 'refuse', 'asks']))}", {"text": "é \u2028", "n": 1.50})
    for i in range(rng.randrange(3, 6)):
        found = [w.says([("call", "mcp.find_tools", {"query": q})]) for q in (["files"] if not i else [])]
        w.turn(a, sid, found + [w.says(answer_with_calls(w, [call()])) for _ in range(rng.randrange(1, 4))])
        if rng.random() < 0.3: a.end(rng.choice(["eof", "term"])); a = w.agent(); w.resume(a, sid)
        elif rng.random() < 0.2: w.new(a); sid = w.sessions[-1]

def case_run(w):
    """`cielr run` with and without `--print`: a single answer, tools, a thread that goes on, wrong use, failures and signals."""
    rng = w.rng; make_files(w); model = MODELS[w.route_id][0]; base = ["run", "--route", w.route_id, "--model", model]; sid = None
    one = lambda: w.says(answer_with_calls(w, [tool_call(w, True)]))
    for _ in range(rng.randrange(3, 6)):
        pick = rng.randrange(9); words = w.prose(rng.choice([20, 4000, 100000])).encode("utf-8", "surrogatepass"); effort = rng.choice([[], ["--effort", rng.choice(["low", "high", "ultra", "nope"])]])
        if pick < 2: w.script([w.says([("think", w.prose(50)), ("text", w.prose(300))], rng.choice(["completed", "completed", "incomplete:max_output_tokens" if w.route_id != "anthropic" else "max_tokens"]))]); w.run(*base, "--print", *effort, stdin=words)
        elif pick == 2: w.script([one(), one()]); w.run(*base, "--print", "--read-only", "--cwd", rng.choice([str(WORK), "src", "/tmp/w/work/src", "missing"]), *effort, stdin=words)
        elif pick < 5:
            w.script([one() for _ in range(rng.randrange(4))]); _, out, _ = w.run(*base, *effort, *rng.choice([[], ["--read-only"], ["--cwd", str(WORK / "src")]]), stdin=words)
            sid = next((l.split()[1] for l in text_of(out).split("\n") if l.startswith("session ")), sid)
            if sid and sid not in w.sessions: w.sessions.append(sid)
        elif pick == 5 and sid: w.script([one()]); w.run(*base, "--resume", sid, stdin=words)
        elif pick == 6: w.run(*rng.choice([["run"], ["run", "--print"], [*base, "--nope"], [*base, "extra"], ["run", "--route", "nope", "--model", model], [*base, "--print", "--resume", "x"], [*base, "--resume", "00000000-0000-4000-8000-000000000001"], [*base[:-1], "nope"], [*base, "--resume"], [*base, "--resume", "x", "--read-only"]]), stdin=rng.choice([b"hi", b"hi", b"", b" \n"]))
        elif pick == 7: w.script([rng.choice([lambda: json_reply(400, {"error": {"message": "No.\nReally"}}), lambda: json_reply(401, {"error": {"message": "who?"}}), lambda: json_reply(429, {"error": {"code": "usage_limit_reached", "message": "limit"}}), lambda: w.says([("refuse", "I will not.")])])() for _ in range(2)]); w.run(*base, *rng.choice([[], ["--print"]]), stdin=words)
        else:
            here = threading.Event(); reply = w.says([("text", w.prose(100))]); reply.parts.insert(len(reply.parts) // 2, ("reached", here)); reply.parts.insert(len(reply.parts) // 2 + 1, ("hang",)); w.script([reply])
            def stop(p, how=rng.choice([signal.SIGTERM, signal.SIGINT])): here.wait(WAIT); time.sleep(0.2); p.send_signal(how)
            w.run(*base, *rng.choice([[], ["--print"]]), stdin=words, during=stop)
        w.script([])

def model_rows(w):
    """A provider's list of models, with rows that cielR leaves out."""
    rng = w.rng
    if w.route_id == "chatgpt": rows = [{"slug": s, "display_name": s.upper(), "visibility": v, "context_window": c, "default_reasoning_level": d, "supported_reasoning_levels": e, "input_modalities": ["text", "image"]} for s, v, c, d, e in [("gpt-6-astra", "list", 272000, "medium", [{"effort": "low"}, {"effort": "medium"}, {"effort": "ultra"}]), ("gpt-6-luna", "list", None, "ultra", None), ("gpt-6-luna", "list", 5, None, []), ("hidden", "hide", 1, None, []), ("", "list", 1, None, []), ("gpt-7-new", "list", 0, "max", ["low", "max"])]]
    elif w.route_id == "openai": rows = [{"id": i, "object": "model", "created": 5} for i in ["gpt-6-sol", "gpt-6-luna", "gpt-6.1-sol", "gpt-6-sol-2026-10-01", "gpt-5.5", "gpt-4o", "whisper-1", "gpt-7-audio", "gpt-6-astra", "o9"]]
    else: rows = [{"type": "model", "id": i, "display_name": n, "line": l, "lifecycle": s, "max_input_tokens": 1000000, "capabilities": {"thinking": {"types": {"adaptive": {"supported": t}}}, "effort": {e: {"supported": True} for e in ["low", "medium", "high", "max"]}, "image_input": {"supported": True}}} for i, n, l, s, t in [("claude-opus-5-6", "Claude Opus 5.6", "opus", "active", True), ("claude-haiku-5-5-20261001", " ", "haiku", "active", True), ("claude-opus-5-5", "Claude Opus 5.5", "opus", "active", True), ("claude-opus-4-8", "Old", "opus", "active", True), ("claude-sonnet-5-6", "S", "sonnet", "retired", True), ("claude-fable-5-2", "F", "fable", "active", False)]]
    rng.shuffle(rows); rows = rows[:rng.choice([len(rows)] * 3 + [1, 0])]
    return {"models": rows} if w.route_id == "chatgpt" else {"object": "list", "data": rows, "has_more": False}

def case_status(w):
    """The other commands: `status` with and without `--refresh`, `skills`, `login`, `logout`, `sessions delete` and wrong use."""
    rng = w.rng; make_files(w); instructions(w); route = ["--route", w.route_id]; a = w.agent(); sid = w.new(a); w.turn(a, sid, [w.says(answer_with_calls(w))]); a.end()
    for _ in range(rng.randrange(5, 9)):
        pick = rng.randrange(11); cache = HOME / f"status/{w.route_id}.json"
        if pick == 0: w.run("status", "--json", *route)
        elif pick < 4:
            answers = [lambda: json_reply(200, model_rows(w))] * 5 + [lambda: json_reply(401, {"error": {"message": "who?"}}), lambda: json_reply(500, b"<html>"), lambda: json_reply(200, b"{\"models\":"), lambda: json_reply(403, {"error": {"message": "no plan", "code": "forbidden"}}), lambda: json_reply(200, {"models": 5}), lambda: None]
            w.script([rng.choice(answers)() for _ in range(2)], "models"); w.run("status", "--json", *route, "--refresh"); w.run("status", "--json", *route)
        elif pick == 4: cache.unlink(missing_ok=True) if rng.random() < 0.5 else cache.write_text(rng.choice(["", "{", "{\"format\":9}", cache.read_text().replace("0.", "9.") if cache.exists() else "x"])); w.run("status", "--json", *route)
        elif pick == 5: w.run("skills", "--json", *route, "--cwd", rng.choice([str(WORK), str(WORK / "src"), "src", "missing"]))
        elif pick == 6: w.run(*rng.choice([["--version"], [], ["nope"], ["status"], ["status", "--json"], ["status", "--json", "--route", "nope"], ["skills", "--json", *route], ["acp"], ["acp", "--route", "nope"], ["login"], ["login", "nope"], ["login", "openai", "sk-1"], ["logout"], ["sessions"], ["sessions", "list"], ["--help"], ["acp", *route, "more"], ["status", "--json", *route, "--nope"]]))
        elif pick == 7: provider = rng.choice(["openai", "anthropic"]); w.script([json_reply(*rng.choice([(200, {"data": [{"id": "gpt-6-sol"}]}), (401, {"error": {"message": "bad key"}}), (403, {"error": {"message": "Missing scopes: api.model.read"}}), (500, {})])) for _ in range(3)], "models"); w.run("login", provider, stdin=rng.choice([b"sk-abc-123\n", b"sk-abc-123", b"", b"a b\n", b"sk\xff\n", b"x" * 5000]), **rng.choice([{}, {KEYS[provider]: None}, {KEYS[provider]: "sk-other"}]))
        elif pick == 8: w.run("logout", rng.choice(["openai", "anthropic", "nope"]))
        elif pick == 9: w.run("login", "chatgpt", *rng.choice([["--list"], ["--use", "1"], ["--use", "7"], ["--use"], ["--sign-out"], ["--nope"]]))
        else: w.run("sessions", "delete", rng.choice([sid, "00000000-0000-4000-8000-000000000001", "../x", ""]))
        w.script([], "models")

def one_turn(w, **env):
    """A process of its own, its first turn and one after it."""
    a = w.agent(**env)
    if a.closed: return a.end()  # it refuses to start, and says why on stderr
    sid = w.new(a); w.turn(a, sid, [w.says([("text", "It works.")])]); w.turn(a, sid); a.end()

def case_proxy(w):
    """`HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` in their forms, credentials, a proxy that speaks TLS, odd answers of a proxy."""
    rng = w.rng; host = {"chatgpt": "api.openai.com", "openai": "api.openai.com", "anthropic": "api.anthropic.com"}[w.route_id]; at = f"127.0.0.1:{PROXY}"; none = {"HTTPS_PROXY": None}
    forms = [{}, none, {"HTTPS_PROXY": at}, {"HTTPS_PROXY": f"http://user:p%40ss%3a@{at}"}, {"HTTPS_PROXY": f"http://user@{at}/"}, {"HTTPS_PROXY": f"http://:@{at}"}, {**none, "https_proxy": f"http://{at}"}, {"HTTPS_PROXY": f"http://a:b@{at}", "https_proxy": f"http://c:d@{at}"}, {**none, "ALL_PROXY": f"http://{at}"}, {**none, "all_proxy": at},
        {**none, "HTTP_PROXY": f"http://{at}"}, {**none, "http_proxy": f"http://{at}"}, {"HTTPS_PROXY": ""}, {"HTTPS_PROXY": "", "ALL_PROXY": f"http://{at}"}, {"HTTPS_PROXY": f"https://localhost:{TLS_PROXY}"}, {"HTTPS_PROXY": f"https://us%20er:x@localhost:{TLS_PROXY}/path"}, {"HTTPS_PROXY": f" http://{at} "}, {"HTTPS_PROXY": f"HTTP://localhost:{PROXY}"}, {"HTTPS_PROXY": f"http://{at}", "REQUEST_METHOD": "GET"}]
    for no in [host, "." + host.partition(".")[2], host.partition(".")[2], "*", f"localhost, {host} ,x", "other.com", host.upper(), f"{host}:443", f"{host}:80", "127.0.0.1", "", "openai.com.evil", "127.0.0.0/8", " "]: forms.append({rng.choice(["NO_PROXY", "no_proxy"]): no})
    for form in rng.sample(forms, 5):
        w.server.proxy_answer = rng.choice([b"HTTP/1.1 200 Connection established\r\n\r\n"] * 3 + [b"HTTP/1.0 200 OK\r\nVia: 1.1 x\r\nX-Long: " + b"y" * 3000 + b"\r\n\r\n", b"HTTP/1.1 200\r\n\r\n"]); one_turn(w, **form)

@slow
def case_proxy_fails(w):
    """1 proxy that fails: refusals, addresses that are none, SOCKS, a port where nothing listens."""
    pick = w.rng.randrange(9); at = f"127.0.0.1:{PROXY}"
    if pick < 5: w.server.proxy_answer = [b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=x\r\ncontent-length: 0\r\n\r\n", b"HTTP/1.1 403 Forbidden\r\ncontent-length: 4\r\n\r\nno!!", b"HTTP/1.1 502 Bad Gateway\r\n\r\n", b"SSH-2.0-x\r\n\r\n", b"HTTP/1.1 200 OK\r\nX: " + b"y" * 70000 + b"\r\n\r\n"][pick]; one_turn(w)
    else: one_turn(w, HTTPS_PROXY=["socks5://" + at, "http://127.0.0.1:9", "://garbage", f"https://{at}"][pick - 5])

def case_certs(w):
    """The CAs a user can name: `SSL_CERT_FILE` and `SSL_CERT_DIR`, alone and together, and servers with TLS 1.2 or an offer of h2."""
    rng = w.rng; net = Path("/tmp/net"); (TLS / "dir").mkdir(); (TLS / "empty").mkdir(); (TLS / "both.pem").write_bytes(b"junk\n" + (net / "stranger.pem").read_bytes() + b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n" + (net / "ca.pem").read_bytes())
    name = subprocess.run(["openssl", "x509", "-hash", "-noout", "-in", net / "stranger.pem"], capture_output=True, text=True).stdout.strip(); (TLS / "dir" / f"{name}.0").write_bytes((net / "stranger.pem").read_bytes()); (TLS / "dir/README").write_text("x")
    strange, usual = [{"SSL_CERT_FILE": str(net / "stranger.pem")}, {"SSL_CERT_DIR": str(TLS / "dir")}, {"SSL_CERT_FILE": str(TLS / "both.pem")}, {"SSL_CERT_FILE": str(net / "ca.pem"), "SSL_CERT_DIR": str(TLS / "dir")}, {"SSL_CERT_DIR": f"{TLS}/empty:{TLS}/dir"}], [{}, {"SSL_CERT_FILE": str(TLS / "both.pem")}, {"SSL_CERT_FILE": ""}, {"SSL_CERT_FILE": str(net / "ca.pem"), "SSL_CERT_DIR": str(TLS / "missing")}]
    plans = [(cert, rng.random() < 0.3, rng.random() < 0.3, {**rng.choice(usual if cert == "good" else strange), **rng.choice([{}, {"HTTPS_PROXY": None}])}) for cert in rng.choices(["good", "unknown"], k=4)]
    for w.server.cert, w.server.tls12, w.offers_h2, env in plans: one_turn(w, **env)

@slow
def case_certs_fail(w):
    """1 certificate that must be refused, or a set of CAs that cannot be read."""
    pick = w.rng.randrange(8); (TLS / "junk.pem").write_text("junk\n"); (TLS / "empty").mkdir()
    if pick < 3: w.server.cert = ["unknown", "wrong", "expired"][pick]; one_turn(w)
    else: one_turn(w, **[{"SSL_CERT_FILE": str(TLS / "missing.pem")}, {"SSL_CERT_FILE": str(TLS / "junk.pem")}, {"SSL_CERT_FILE": "/tmp/net/stranger.pem"}, {"SSL_CERT_DIR": str(TLS / "empty")}, {"SSL_CERT_FILE": "/dev/null", "SSL_CERT_DIR": "/nowhere"}][pick - 3])

def case_client(w):
    """A client that writes odd JSON-RPC: broken lines, lines in pieces, several in 1 write, wrong ids and parameters, slow reads."""
    rng = w.rng; make_files(w); a = Agent(w, ["acp", "--route", w.route_id], w.environment()); start = {"protocolVersion": rng.choice([1, 2, 99]), "clientCapabilities": rng.choice([{}, {"session": {"notices": {}, "compaction": {}}, "elicitation": {"form": {}}}, {"fs": {"readTextFile": True}, "x": 1}]), "clientInfo": {"name": "é"}}
    if rng.random() < 0.3: a.call("session/new", {"cwd": str(WORK), "mcpServers": []})
    a.call("initialize", start); sid = w.new(a); other = "00000000-0000-4000-8000-000000000009"
    def line(method=None, params=None, **more): return json.dumps({"jsonrpc": "2.0", **({"method": method} if method else {}), **({"params": params} if params is not None else {}), **more}).encode() + b"\n"
    odd = [b"\n", b"  \n", b"{\n", b"nonsense\n", b"[]\n", b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}]\n", b"null\n", b"5\n", b"\"x\"\n", b"\xff\xfe\n", b"{}\n", b"{\"id\":7}\n", b"\xef\xbb\xbf{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"x\"}\n", b"{\"jsonrpc\":\"2.0\",\"id\":4,\"id\":5,\"method\":\"x\"}\n", b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"x\",\"params\":{\"a\":\"\\ud800\"}}\n",
        line("nope", {}, id=1), line("nope", {}), line("nope", {}, id="text"), line("nope", {}, id=None), line("nope", {}, id=-5), line("nope", {}, id=1.5), line("nope", {}, id=2**60), line("nope", {}, id={"a": 1}), line("initialize", {"protocolVersion": 1}, id=2), line("initialize", start, id=2), line(id=99, result={}), line(id=99, error={"code": 1, "message": "x"}), line(5, {}, id=6),
        line("session/prompt", {}, id=8), line("session/prompt", {"sessionId": sid, "prompt": []}, id=9), line("session/prompt", {"sessionId": sid, "prompt": "text"}, id=9), line("session/prompt", {"sessionId": other, "prompt": [{"type": "text", "text": "hi"}]}, id=10), line("session/prompt", {"sessionId": sid, "prompt": [{"type": "audio", "data": "", "mimeType": "x"}]}, id=11), line("session/prompt", id=12),
        line("session/cancel", {"sessionId": sid}), line("session/cancel", {"sessionId": other}), line("session/cancel", {}), line("session/cancel", {"sessionId": sid}, id=13), line("session/set_config_option", {"sessionId": sid, "configId": "nope", "value": "x"}, id=14), line("session/set_config_option", {"sessionId": sid, "configId": "mode", "value": 5}, id=15), line("session/set_config_option", {"sessionId": sid, "configId": "model", "value": "nope"}, id=16),
        line("session/new", {"cwd": "relative", "mcpServers": []}, id=17), line("session/new", {"mcpServers": []}, id=17), line("session/new", {"cwd": str(WORK)}, id=17), line("session/new", {"cwd": str(WORK / "missing"), "mcpServers": []}, id=17), line("session/resume", {"sessionId": other, "cwd": str(WORK), "mcpServers": []}, id=18), line("session/resume", {"sessionId": sid, "cwd": str(WORK), "mcpServers": []}, id=18), line("session/resume", {"sessionId": "../x", "cwd": str(WORK), "mcpServers": []}, id=18), line("session/fork", {"sessionId": sid, "cwd": str(WORK), "mcpServers": []}, id=19), line("session/load", {"sessionId": sid, "cwd": str(WORK), "mcpServers": []}, id=20), line("session/set_mode", {"sessionId": sid, "modeId": "ask"}, id=20),
        line("session/close", {"sessionId": other}, id=21), line("_cielr/background_stop", {"sessionId": sid, "taskId": "x"}, id=22), line("_cielr/background_stop", {}, id=22), line("_cielr/prewarm", {"sessionId": sid}), line("_cielr/prewarm", {}), line("$/cancel_request", {"id": 1})]
    for _ in range(rng.randrange(4, 9)):
        pick = rng.random(); some = rng.sample(odd, rng.randrange(1, 6))
        if pick < 0.35:
            for l in some: a.write(l); a.quiet()
        elif pick < 0.5:
            data = b"".join(l.replace(b"\n", b"\r\n") if rng.random() < 0.3 else l for l in some[:1] + [line("nope", {}, id=31)])
            for piece in cut_at(data, [rng.randrange(1, 60) for _ in range(5)]): a.write(piece); time.sleep(0.002)
            a.quiet()
        elif pick < 0.8:
            message = w.prompt(a, sid); data = json.dumps(message, ensure_ascii=rng.random() < 0.5).encode() + b"\n"; w.script([w.says(answer_with_calls(w)), w.says([("text", w.prose(2000))])]); w.settle(a)
            for piece in cut_at(data, [rng.randrange(1, 200) for _ in range(5)]): a.write(piece); time.sleep(0.001)
            a.answer(message); w.script([])
        else:  # reads nothing for a while: the pipe fills up
            w.holds = False; big = [("call", "write", {"path": "big.txt", "content": "z" * 150000}), ("call", "bash", {"command": "seq 1 9000"}), ("call", "read", {"path": "many.txt"})]
            w.script([w.says(big, hold=False)]); message = w.prompt(a, sid); w.settle(a); a.paused.clear(); a.send(message); time.sleep(0.4); a.paused.set(); a.answer(message); w.script([]); w.holds = True
    if rng.random() < 0.5: a.write(rng.choice([b"{\"jsonrpc\":\"2.0\",\"id\":40,\"method\":\"nope\"}", b"{\"jsonrpc\"", line("nope", {}, id=41)]))
    a.end()

def instructions(w):
    """Instruction files, skills and commands in all the places cielR looks, some of them links or odd."""
    rng = w.rng; block = lambda: rng.choice([w.prose(200), "# Rules\r\n- é\r\n", "", "x" * 70000, "<system>\nodd\n</system>\n", "\ufeff# Bom\n", "caf\udce9 bad utf-8\n", "@other.md\n"])
    def put(path, text):
        path.parent.mkdir(parents=True, exist_ok=True)
        if not os.path.lexists(path): path.write_bytes(text.encode("utf-8", "surrogateescape"))
    (WORK / ".git").mkdir(exist_ok=True); (WORK / "sub/deep").mkdir(parents=True, exist_ok=True); put(OTHER / "rules.md", "outside rules\n"); put(OTHER / "key", "outside key\n")
    for path in [HOME / "AGENTS.md", USER / ".claude/CLAUDE.md", WORK / "AGENTS.md", WORK / "CLAUDE.md", WORK / "sub/CLAUDE.md", WORK / "sub/deep/AGENTS.md", WORK / "sub/deep/CLAUDE.md"]:
        pick = rng.random()
        if pick < 0.6: put(path, block())
        elif pick < 0.7: path.parent.mkdir(parents=True, exist_ok=True); path.symlink_to(rng.choice([OTHER / "rules.md", OTHER / "key", HOME / "auth.json", "nowhere", WORK / "many.txt"]))
    roots = [HOME / "skills", USER / ".claude/skills", USER / ".agents/skills", WORK / ".claude/skills", WORK / ".agents/skills"]
    for name in ["tidy", "ship.it", "bad name", "compact", "twice", "twice", "empty", "link"]:
        folder = rng.choice(roots) / name; head = rng.choice([f"---\nname: {name}\ndescription: Does {name} things\n---\n", f"---\ndescription: |\n  two\n  lines é\nother: [1]\n---\n\n", "", "---\nbroken: : :\n", f"---\r\nname: \"{name}2\"\r\ndescription: 'quoted'\r\n---\r\n"])
        if name == "link": folder.parent.mkdir(parents=True, exist_ok=True); os.path.lexists(folder) or folder.symlink_to(OTHER)
        else: put(folder / "SKILL.md", "" if name == "empty" else head + f"Use {name} well. {w.prose(60)}\n")
    for name, text in [("review", "---\ndescription: Reviews\nargument-hint: <what>\n---\nReview $ARGUMENTS and again $ARGUMENTS."), ("plain", "No place for words."), ("tidy", "The command wins over the skill: $ARGUMENTS"), ("blank", "---\ndescription: x\n---\n"), ("bad name", "x"), ("review", "The second of 2.")]: put(rng.choice([HOME / "commands", USER / ".claude/commands", WORK / ".cielr/commands", WORK / ".claude/commands"]) / f"{name}.md", text)

def case_instructions(w):
    """Instruction files, skills and commands, and prompts that name them, alone or in Ciel's tagged blocks, which repeat."""
    rng = w.rng; make_files(w); instructions(w); cwd = rng.choice([WORK, WORK / "sub/deep", WORK / "sub"]); a = w.agent({} if rng.random() < 0.2 else None); sid = w.new(a, cwd)
    big = {name: f"<{name}>\n{w.prose(1100)}</{name}>" for name in ["ciel_mode", "runtime-info", "ctx"]}
    def words(): return rng.choice([lambda: "/tidy the shed", lambda: "$tidy", lambda: "$ship.it now\nand more", lambda: "/review  a  b ", lambda: "/plain x", lambda: "/blank", lambda: "/blank y", lambda: "$twice", lambda: "/missing", lambda: "$compact", lambda: "$empty", lambda: "text /review", lambda: " /review x", lambda: w.prose(80)])()
    for i in range(rng.randrange(3, 7)):
        if rng.random() < 0.3: big["ciel_mode"] = f"<ciel_mode>\n{w.prose(1100)}</ciel_mode>"
        blocks = []
        if rng.random() < 0.4: blocks.append({"type": "text", "text": rng.choice([big["runtime-info"], "<small>a</small>", big["ctx"] + "\n" + big["runtime-info"]])})
        typed = words(); front = "\n\n".join(rng.sample(list(big.values()), rng.randrange(0, 3))); blocks.append({"type": "text", "text": f"{front}\n\n<user_request>\n{typed}\n</user_request>" if front and rng.random() < 0.8 else front + typed})
        if rng.random() < 0.2: blocks.append({"type": "resource_link", "uri": "file:///tmp/w/work/many.txt", "name": "many"})
        if rng.random() < 0.1: blocks.append({"type": "resource", "resource": {"uri": "x", "text": "embedded"}})
        message = w.prompt(a, sid, blocks, typed=typed)
        if rng.random() < 0.3: message["params"]["_meta"] = rng.choice([{}, {"cielr": {}}, {"cielr": {"request": {"from": "other", "text": typed}}}, {"cielr": {"request": {"from": "odd"}}}, {"cielr": {"request": 5}}, {"x": 1}])
        w.script([w.says(answer_with_calls(w)) for _ in range(rng.randrange(2))]); w.settle(a); a.send(message); a.answer(message); w.script([])
        if rng.random() < 0.2: w.turn(a, sid, [], "/compact")
        if rng.random() < 0.3: (WORK / "AGENTS.md").unlink(missing_ok=True); (WORK / "AGENTS.md").write_text("changed\n"); a.end(); a = w.agent(); w.resume(a, sid, cwd)

def case_questions(w):
    """`ask_user` with odd questions and answers, `todo_write`, and `propose_plan` in mode plan and out of it."""
    rng = w.rng; make_files(w); a = w.agent({} if rng.random() < 0.15 else None); sid = w.new(a, mode=rng.choice(["full", "plan", "plan"]))
    def question():
        choices = [{"label": rng.choice(["Yes", "No", "é \u2028", "", "Yes"]) + rng.choice(["", " 2", " 3"]), "value": rng.choice(["y", "n", "", "long " * 50])} for _ in range(rng.choice([2, 2, 3, 4, 0, 1, 5]))]
        q = {"question": w.prose(30), "header": rng.choice(["Push?", "", "a header that is far too long"]), "options": choices, "multiSelect": rng.random() < 0.3, "allowOther": rng.random() < 0.3}
        return {k: v for k, v in q.items() if rng.random() < 0.97}
    def call():
        pick = rng.random()
        if pick < 0.5: made = ("ask_user", {"questions": [question() for _ in range(rng.choice([1, 1, 2, 4, 0, 5]))]})
        elif pick < 0.75: made = ("todo_write", {"todos": [{"content": w.prose(20), "status": rng.choice(["pending", "in_progress", "completed"] * 3 + ["done"])} for _ in range(rng.randrange(5))]})
        else: made = ("propose_plan", {"plan": rng.choice([f"# Plan\n{w.prose(300)}", "", " "])})
        return ("call", made[0], broken(w, made[1]) if rng.random() < 0.1 else made[1])
    for _ in range(rng.randrange(3, 7)):
        w.turn(a, sid, [w.says(answer_with_calls(w, [call(), *([tool_call(w)] if rng.random() < 0.3 else []), *([call()] if rng.random() < 0.3 else [])])) for _ in range(rng.randrange(1, 3))])
        if rng.random() < 0.2: w.option(a, sid, "mode", rng.choice(["plan", "full", "ask"]))

def case_config(w):
    """Models, efforts and modes that change between turns and in them, and activations with other folders."""
    rng = w.rng; make_files(w); a = w.agent(); sid = w.new(a); models = MODELS[w.route_id]
    def change(): return rng.choice([("model", rng.choice(models)), ("model", rng.choice(models)), ("reasoningEffort", rng.choice(["low", "medium", "high", "xhigh", "max", "ultra", "persistent", "nope", ""])), ("reasoningEffort", rng.choice(["low", "medium"])), ("mode", rng.choice(["ask", "auto", "full", "plan", "nope"])), ("nope", "x"), ("model", "custom-model")])
    for _ in range(rng.randrange(4, 8)):
        for _ in range(rng.randrange(3)): w.option(a, sid, *change())
        replies = [w.says(answer_with_calls(w), hold=False) for _ in range(rng.randrange(1, 4))]
        if rng.random() < 0.5:
            here, go = threading.Event(), threading.Event(); replies[0].before = [("reached", here), ("gate", go)]; w.script(replies); message = w.prompt(a, sid); w.settle(a); a.send(message); here.wait(WAIT)
            for _ in range(rng.randrange(1, 3)): w.option(a, sid, *change())
            go.set(); a.answer(message); w.script([])
        else: w.turn(a, sid, replies)
        if rng.random() < 0.25: a.end(); a = w.agent(); w.resume(a, sid, rng.choice([WORK, WORK / "src", OTHER]))
        elif rng.random() < 0.15: sid = w.fork(a, sid, rng.choice([WORK, OTHER, WORK / "gone"])) or sid

# ---------------------------------------------------------------------------------------------------------------------
# The trace of a play, and its comparison
# ---------------------------------------------------------------------------------------------------------------------

LONG = re.compile(r"[A-Za-z0-9+/]{3000,}={0,2}")  # an image, or a long run of a letter
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-([0-9a-f])[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}")

def play(case, seed, binary):
    """Plays a case and returns its trace: a list of lines for each thing that is compared."""
    ROOT.mkdir(parents=True); (ROOT / "cielr").write_bytes(binary); (ROOT / "cielr").chmod(0o755)
    w = World(seed, case.__name__[5:], getattr(case, "route", None)); w.commands = []
    checks = None
    try: checks = case(w)
    except Lost: pass
    except Exception: w.note("the case broke: " + traceback.format_exc())
    for a in w.agents:
        if a.exit is None: a.end()
    if isinstance(checks, list): return {"checks": checks, "notes": w.notes}
    trace = {}
    for a in w.agents:
        trace[f"process {a.number}"] = [f"exit {a.exit}", *(f"left running: {c}" for _, c in a.left)]
        a.errors.seek(0); trace[f"stderr of process {a.number}"] = by_server([l for l in text_of(a.errors.read()).split("\n") if ": WebSocket: " not in l])
        a.errors.seek(0); Sockets.counts.update(re.sub(r"\d+", "N", l.partition(": WebSocket: ")[2])[:90] for l in text_of(a.errors.read()).split("\n") if ": WebSocket: " in l)
        for sid, lines in by_session(a).items():
            trace[f"messages of process {a.number}" + (f", session {w.sessions.index(sid) + 1}" if sid in w.sessions else "")] = shown_lines(lines, w.groups)
    trace["commands"] = [l for c in w.commands for l in c]
    trace["notes"] = list(w.notes)
    for r in w.server.requests:
        name = r["kind"] + " requests" + (f" of session {w.sessions.index(r['session']) + 1}" if r["session"] in w.sessions else "")
        body = "(not read)" if r["body"] is None else text_of(r["body"])
        trace.setdefault(name, []).append("\n".join([f"{r['line']} to port {r['port']}" + ({True: " on a kept connection", False: " on a connection of its own", None: ""}[None if SOCKET else r["reused"]]), *r["headers"], *(l for l in r["log"] if not (SOCKET and l in ("sent at once after a failure", "sent after a pause"))), "", body]))
    # Nobody needs an HTTP connection while there is a socket, so cielR opens none ahead.
    if SOCKET: trace = {k: v for k, v in trace.items() if not k.startswith("head requests")}
    for name in trace:  # cielR posts these next to its other work
        if name.startswith("mcp") and any(x in name for x in ("answers", "cancelled", "DELETE")): trace[name].sort()
    # Requests that follow each other at once need 1 connection or 2 by chance (`settle`), and the second may be given up
    # while it opens. So each kind of connection counts once, and the start of another one not at all.
    logs = list(dict.fromkeys(f"to port {c['port']}: " + " | ".join(c["log"]) for c in sorted(w.server.connections, key=lambda c: c["port"])))
    trace["connections"] = [l for l in logs if not any(o != l and o.startswith(l) for o in logs)]
    trace["cielR's folder"] = tree(HOME, w.sessions); trace["workspace"] = tree(WORK) + tree(OTHER) + tree(USER)
    return {**normal(trace, w), "sockets": dict(Sockets.counts)}

def by_server(lines):
    """Warnings about the tools of MCP servers that were listed at once, in the order of the servers."""
    out, block = [], []
    for line in [*lines, None]:
        server = re.search(r"leaving out tool .* of MCP server ([^:]+):", line or "")
        if server: block.append((server[1], line)); continue
        out += [l for _, l in sorted(block, key=lambda x: x[0])]; block = []
        if line is not None: out.append(line)
    return out

def by_session(a):
    """Sessions of 1 process run at once, so only the order within each is fixed. An answer belongs to the session that its
    request was about, or that it made. A line without a session goes to None, and a mark to the session before it."""
    out, sid = {}, None
    for raw, m in a.lines:
        if raw and isinstance(m, dict): sid = (m.get("params") or {}).get("sessionId") or (m.get("result") or {}).get("sessionId") or a.about.get(m.get("id"))
        out.setdefault(sid if sid in a.world.sessions else None, []).append((raw, m))
    return out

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

def tree(root, sessions=()):
    """Every entry under `root` with its type, mode and content. The files of `sessions` go in the order of those."""
    out = []; place = lambda m: f"{sessions.index(m[0]) if m[0] in sessions else 999:03}"
    for path in [root, *sorted(root.rglob("*"), key=lambda p: UUID.sub(place, text_of(os.fsencode(p))))]:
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
    ids, now, hashes = {}, time.time(), summary_hashes(w)
    tasks = set(re.findall(r'"taskId":"([0-9a-f]{8})"', "\n".join(l for k, v in trace.items() if k.startswith("messages") for l in v)))
    task = re.compile("|".join(tasks)) if tasks else None
    def number(m):  # Random ids count by their first appearance, and keep their version.
        if m[0].startswith("00000000"): return m[0]
        return ids.setdefault(m[0], f"<id {len(ids) + 1}{'' if m[1] == '4' else ' version ' + m[1]}>")
    def moment(m):  # Times of this run. Any other time, such as a reset time a server gave, stays.
        text = m[0]
        if text[0:2] == "20" and "T" in text: at = calendar_time(text)
        elif int(text[:10]) in w.moments: return w.moments[int(text[:10])]
        else: at = float(text) / (1000 if len(text) == 13 else 1)
        if at is not None and w.started - 5 <= at <= now + 5: return "<now>"
        return text
    out = {}
    last = 0
    if SOCKET: trace = {k: [re.sub(r'(CIELR_WEBSOCKET\W+)on\b', r"\1off", l) for l in v] for k, v in trace.items()}
    def order(m):  # Counts all that arrives, partly on 2 threads. What it is for is which of 2 records came first.
        nonlocal last; n, before = int(m[1]), last; last = n
        return '"order":' + ("<later than the one before>" if n > before else "<earlier than the one before>" if n < before else "<the same>")
    for name in sorted(trace, key=lambda n: (not n.startswith("messages"), n)):
        lines = []; last = 0
        for line in trace[name]:
            line = LONG.sub(lambda m: f"<{len(m[0])} characters {m[0][:20]} {hashlib.sha256(m[0].encode()).hexdigest()[:16]}>", line)
            line = UUID.sub(number, line)
            if task: line = task.sub(lambda m: ids.setdefault(m[0], f"<task {len(ids) + 1}>"), line)
            line = re.sub(r"\b20\d\d-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z|\b1[789]\d{8}(?:\d{3})?\b", moment, line)
            if '"recovery":{' in line: line = re.sub(r"\b[0-9a-f]{64}\b", lambda m: hashes.get(m[0], m[0]), line)
            if name == "cielR's folder": line = re.sub(r'"order":(\d+)', order, line)
            if '"review":{' in line: line = re.sub(r'"ms":\d+', '"ms":<ms>', line)  # how long the review took
            lines.append(line)
        out[name] = lines
    return out

def summary_hashes(w):
    """The log names a summary request by the hash of its model, effort and text. The text can hold random ids, so a hash
    that is right for a request the server got becomes the number of that request. Any other stays."""
    out, n = {}, 0
    for r in w.server.requests:
        if r["kind"] != "summary" or r["body"] is None: continue
        n += 1; body = json.loads(r["body"]); content = (body.get("input") or body.get("messages"))[-1]["content"]; text = content if isinstance(content, str) else content[-1]["text"]
        effort = (body.get("reasoning") or body.get("output_config") or {}).get("effort") or ""
        out.setdefault(hashlib.sha256("\n".join([body["model"], effort, text]).encode("utf-8", "surrogatepass")).hexdigest(), f"<hash of summary request {n}>")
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

times = []  # of each play: its seconds, case and seed

def play_all(plays, jobs, files):
    """Runs (key, case, seed, binary) plays, `jobs` at once, and gives (key, trace) as each ends."""
    waiting, running_, chooser = collections.deque(plays), {}, selectors.DefaultSelector()
    while waiting or running_:
        while waiting and len(running_) < jobs:
            key, case, seed, binary = waiting.popleft()
            def job(): Sockets.on = SOCKET and bool(key[2]); return play(case, seed, binary)
            out, pid = in_child(job, files)
            chooser.register(out, selectors.EVENT_READ); running_[out] = (key, pid, [], time.monotonic())
        for event, _ in chooser.select():
            key, pid, parts, began = running_[event.fd]; data = os.read(event.fd, 1 << 20)
            if data: parts.append(data); continue
            chooser.unregister(event.fd); os.close(event.fd); os.waitpid(pid, 0); del running_[event.fd]; times.append((round(time.monotonic() - began), *key[1::-1]))
            yield key, pickle.loads(b"".join(parts)) if parts else {"broken": ["the play ended without a trace"]}

def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("a", nargs="?"); p.add_argument("b", nargs="?"); p.add_argument("--seeds", type=int, default=1); p.add_argument("--seed", type=int, default=1); p.add_argument("--only")
    p.add_argument("--jobs", type=int, default=1); p.add_argument("--list", action="store_true"); p.add_argument("--keep", type=Path); p.add_argument("--socket", action="store_true"); args = p.parse_args()
    global SOCKET; SOCKET = args.socket; sockets = collections.Counter()
    cases = {name[5:]: f for name, f in globals().items() if name.startswith("case_")}
    if args.list:
        for name, f in cases.items(): print(f"{name:14} {'slow   ' if getattr(f, 'slow', 0) else 'manual ' if getattr(f, 'manual', 0) else '       '}{inspect.getdoc(f)}")
        return 0
    if not args.b: p.error("2 binaries are needed")
    sys.stdout.reconfigure(line_buffering=True, errors="backslashreplace")
    picked = [n for n in cases if (any(fnmatch.fnmatch(n, x) for x in args.only.split(",")) if args.only else not hasattr(cases[n], "manual"))]
    if not picked: p.error("no such case, see --list")
    binaries, files, began = [Path(args.a).read_bytes(), Path(args.b).read_bytes()], certificates(), time.monotonic()
    todo = [(seed, name) for seed in range(args.seed, args.seed + args.seeds) for name in picked if seed == args.seed or args.only or not hasattr(cases[name], "slow")]
    plays = [((seed, name, side), cases[name], seed, binaries[side]) for seed, name in todo for side in (0, 1)]
    seen, count, broke, shown = collections.defaultdict(lambda: ([], [])), collections.Counter(), 0, set()
    def add(key, trace):
        sockets.update(trace.pop("sockets", {})); seen[key[:2]][key[2]].append(trace)
    for key, trace in play_all(plays, args.jobs, files):
        add(key, trace); a, b = seen[key[:2]]
        if not (a and b): continue
        seed, name, _ = key; where = f"seed {seed}, case {name}"
        problems = [l for t in (a[0], b[0]) for l in t.get("broken", []) + [n for n in t.get("notes", []) if "broke" in n]]
        said = [n for n in a[0].get("notes", []) if n not in shown]; shown.update(said)
        for n in said: print(f"NOTE {where}: {n}")
        problems += [n for n in a[0].get("notes", []) if n.endswith("never came") and n in b[0].get("notes", [])]  # neither side got to the rest
        if problems: broke += 1; print(f"BROKEN {where}\n{problems[0]}"); continue
        if a[0] == b[0]:
            if args.keep and a[0].get("notes"): args.keep.mkdir(exist_ok=True, parents=True); (args.keep / f"{name}-{seed}.json").write_text(json.dumps(a[0], indent=1))
            del seen[key[:2]]; continue
        def more(count):
            again = [((seed, name, side), cases[name], seed, binaries[side]) for _ in range(count) for side in (0, 1)]
            for k, t in play_all(again, args.jobs, files): add(k, t)
        fresh = lambda: [t for t in b if any(all(t.get(k) != u.get(k) for u in a) for k in {*t, *a[0]})]  # did what A never did
        more(TRIES - 1); new = fresh()
        if 0 < len(new) < len(b): more(MORE); new = fresh()  # B does it now and then: a race that A may have too
        label = "UNSTEADY" if not new else "DIFFERENT" if len(new) * 4 >= len(b) else "RARE"; count[label] += 1
        kinds = f"{len(a)} plays each: A had {sum(t not in a[:i] for i, t in enumerate(a))} outcomes, B {sum(t not in b[:i] for i, t in enumerate(b))}, and {len(new)} plays of B did what A never did"
        print(f"{label} {where} (route {route_of(a[0])}; {kinds})"); print("\n".join("  " + l for l in differences(a[0], (new or [t for t in b if t != a[0]] or [t for t in a if t != a[0]])[0])))
        if args.keep:
            args.keep.mkdir(exist_ok=True, parents=True)
            for side, traces in zip("AB", (a, b)):
                for i, t in enumerate(traces): (args.keep / f"{name}-{seed}-{side}{i}.json").write_text(json.dumps(t, indent=1))
    if SOCKET: print("On B's sockets: " + ", ".join(f"{n} {what}" for what, n in sockets.most_common()))
    print("The longest plays: " + ", ".join(f"{name} {seed} ({t} s)" for t, name, seed in sorted(set(times), reverse=True)[:8]))
    print(f"{len(todo)} sessions in {time.monotonic() - began:.0f} s: {count['DIFFERENT']} different, {count['RARE']} rare, {count['UNSTEADY']} unsteady, {broke} broken")
    return 1 if count["DIFFERENT"] else 2 if broke else 0

def route_of(trace): return next((n for n in ("anthropic",) if any("x-api-key" in l for v in trace.values() for l in v)), "Responses API")

if __name__ == "__main__": sys.exit(main())
