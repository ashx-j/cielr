"""stress.py <binary> <minutes> [workers]: real cielr processes under changing load, at low CPU.

Worker 0 keeps 1 process for the whole run. The others end and restart theirs, resume and fork.
Every request must repeat the one before it byte for byte (as JSON) unless a compaction came
between, and every read, grep and MCP result must hold the expected text, so a damaged heap shows."""
import collections, json, os, random, shutil, sys, tempfile, threading, time, traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
sys.path.insert(0, str(Path(__file__).parent))
import chatgpt as route, run
from chatgpt import want

COUNT = collections.Counter(); LOCK = threading.Lock(); FAILS = []
def count(k, n=1):
    with LOCK: COUNT[k] += n
def fail(text):
    with LOCK: FAILS.append(text[-700:]); print("FAIL", text[-700:], flush=True)

def serve(handler):
    s = ThreadingHTTPServer(("127.0.0.1", 0), handler); s.daemon_threads = True
    threading.Thread(target=s.serve_forever, daemon=True).start(); return s

class Mcp(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"; disable_nagle_algorithm = True
    def log_message(self, *_): pass
    def reply(self, code, value=None, **h):
        b = json.dumps(value).encode() if value is not None else b""
        self.send_response(code)
        for k, v in h.items(): self.send_header(k.replace("_", "-"), v)
        if b: self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_DELETE(self): self.reply(200)
    def do_GET(self): self.reply(405)
    def do_POST(self):
        m = json.loads(self.rfile.read(int(self.headers["content-length"]))); name = m["method"]
        ok = lambda r, **h: self.reply(200, {"jsonrpc": "2.0", "id": m["id"], "result": r}, **h)
        if name == "initialize":
            ok({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}, mcp_session_id="s1")
        elif name == "tools/list":
            ok({"tools": [{"name": f"tool_{i}", "description": "word " * 60, "inputSchema": {"type": "object", "properties": {"n": {"type": "integer", "description": "x" * 200}}}} for i in range(20)]})
        elif name == "tools/call":
            n = m["params"]["arguments"]["n"]; count("mcp calls")
            ok({"content": [{"type": "text", "text": mcp_text(n)}]})
        else: self.reply(202)
def mcp_text(n): return f"mcp {n} " + "".join(f"{n * i} " for i in range(n % 6000))

class Model:
    """The fake model of 1 process. `plan(round)` gives the calls or None to answer with text."""
    def __init__(self, rng, prose, shared):
        self.rng, self.prose, self.shared = rng, prose, shared
        self.last, self.expected, self.rounds, self.full, self.compacted, self.number = None, {}, 0, False, False, 0
        self.pace, self.plan = 0.05, None
        me = self
        class H(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"; disable_nagle_algorithm = True
            read_body = None
            def log_message(self, *_): pass
            def do_HEAD(self):
                self.send_response(200); self.send_header("content-length", "0"); self.end_headers()
            def do_POST(self):
                body = bytearray()
                try:
                    if "content-length" in self.headers: body = self.rfile.read(int(self.headers["content-length"]))
                    else:
                        while size := int(self.rfile.readline(), 16):
                            body += self.rfile.read(size); self.rfile.readline()
                        self.rfile.readline()
                    self.send_response(200); self.send_header("content-type", "text/event-stream")
                    self.send_header("transfer-encoding", "chunked"); self.end_headers()
                    try: events = me.answer(json.loads(body))
                    except Exception: fail("request: " + traceback.format_exc()); events = []
                    for e in events:
                        if isinstance(e, float): time.sleep(e); continue
                        d = f"data: {json.dumps(e)}\n\n".encode(); self.wfile.write(b"%x\r\n%s\r\n" % (len(d), d))
                    self.wfile.write(b"0\r\n\r\n")
                except (BrokenPipeError, ConnectionResetError, ValueError): self.close_connection = True; count("cut connections")
        self.server = serve(H)
    def answer(self, body):
        count("requests")
        items = body["input"]; self.number += 1; n = f"{id(self):x}_{self.number}"
        if "context summarization assistant" in json.dumps(items[0]):
            count("compactions"); self.compacted, self.full = True, False
            return self.events([route.answer_item(n, s := self.prose(3000))], [s], 5000)
        items = [route.plain(i) for i in items]
        if self.last is not None and not self.compacted:
            want(items[:len(self.last)] == self.last, f"history changed: {len(items)} items after {len(self.last)}")
        self.compacted, self.last = False, items
        for item in items:
            if item.get("type") == "function_call_output" and item["call_id"] in self.expected:
                held = item["output"] if isinstance(item["output"], str) else "".join(p.get("text", "") for p in item["output"])
                texts = self.expected.pop(item["call_id"])
                if "abort" in held.lower() or "interrupt" in held.lower() or "cancel" in held.lower(): count("cut calls"); continue
                for t in texts: want(t in held, f"{item['call_id']} lacks {t[:80]!r}: {held[:300]!r}")
                count("results checked")
        out = [route.reasoning_item(n, "c2VjcmV0" * self.rng.choice([10, 100, 2000]))]
        if self.rounds > 0:
            self.rounds -= 1
            for i, (tool, args, texts) in enumerate(self.plan()):
                space, tool = tool if isinstance(tool, tuple) else ("cielr", tool)
                item = route.call_item(f"call_{n}_{i}", tool, args); item["namespace"] = space
                out.append(item); self.expected[f"call_{n}_{i}"] = texts; count(f"tool {tool.split('_')[0]}")
            return self.events(out, [], 1000)
        text = [self.prose(self.rng.choice([20, 60, 400])) for _ in range(self.rng.choice([5, 40, 150]))]
        return self.events([*out, route.answer_item(n, "".join(text))], text, 262000 if self.full else 1000)
    def events(self, items, pieces, used):
        yield self.pace
        yield {"type": "response.created", "response": {"id": "resp", "status": "in_progress"}}
        for p in pieces:
            yield 0.004
            yield {"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": p}
        for i, item in enumerate(items): yield {"type": "response.output_item.done", "output_index": i, "item": item}
        yield {"type": "response.completed", "response": {"id": "resp", "status": "completed", "usage": {
            "input_tokens": used, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 50,
            "output_tokens_details": {"reasoning_tokens": 10}, "total_tokens": used + 50}}}

def anon(pid):
    for line in open(f"/proc/{pid}/smaps_rollup"):
        if line.startswith("Anonymous:"): return int(line.split()[1]) / 1024

class Worker(threading.Thread):
    def __init__(self, binary, number, until, mcp, scratch):
        super().__init__(); self.binary, self.number, self.until, self.mcp, self.root = binary, number, until, mcp, scratch
        self.rng = random.Random(f"w{number}-4"); self.prose = run.prose(self.rng); self.series = []
    def run(self):
        try:
            while time.time() < self.until and len(FAILS) < 10: self.life()
        except Exception: fail(f"worker {self.number}: " + traceback.format_exc())
    def calls(self):
        r, w = self.rng, self.work; out = []
        for _ in range(r.choice([1, 1, 2, 4, 8])):
            kind = r.choice(["read", "read", "grep", "grepbig", "bash", "bashbig", "write", "edit", "find", "ls", "mcp", "mcp"])
            if kind == "read":
                p = r.choice(list(w.files)); out.append(("read", {"path": p}, [w.files[p][:1500].strip()]))
            elif kind == "grep":
                p = r.choice([p for p in w.files if p.startswith("src/")]); l = r.choice(w.files[p].splitlines()[:-1]).strip()
                out.append(("grep", {"pattern": l, "literal": True}, [p, l]))
            elif kind == "grepbig": out.append(("grep", {"pattern": r"let \w+", "limit": 3000, "context": r.randrange(9)}, ["let "]))
            elif kind == "bash": n = r.randrange(1, 9000); out.append(("bash", {"command": f"seq 1 {n}"}, [str(n)]))
            elif kind == "bashbig": out.append(("bash", {"command": "cat src/*.rs src/*.rs; echo the-end"}, ["the-end"]))
            elif kind == "write": out.append(("write", {"path": f"new/{r.getrandbits(32)}.rs", "content": self.prose(r.choice([100, 9000, 70000]))}, []))
            elif kind == "edit":
                p = "scratch_" + str(r.getrandbits(32)); (w.folder / p).write_text("one\ntwo\n" * 1 + self.prose(5000))
                out.append(("edit", {"path": p, "edits": [{"oldText": "one\ntwo", "newText": "three"}]}, []))
            elif kind == "find": out.append(("find", {"pattern": "**/*.rs"}, [".rs"]))
            elif kind == "ls": out.append(("ls", {}, ["src"]))
            else: n = r.randrange(1, 9000); out.append((("ciel", f"tool_{r.randrange(20)}"), {"n": n}, [mcp_text(n)[:2000].strip()]))
        return out
    def start_process(self, folder, model):
        acp = run.Acp(self.binary, folder, model); acp.initialize(); count("processes"); return acp
    def servers(self): return [{"type": "http", "name": "ciel", "url": f"http://127.0.0.1:{self.mcp.server_port}/mcp", "headers": []}]
    def new(self, acp):
        s = acp.call("session/new", {"cwd": str(self.work.folder), "mcpServers": self.servers()})[2]["sessionId"]; return s
    def full(self, acp, s): acp.call("session/set_config_option", {"sessionId": s, "configId": "mode", "value": "full"})
    def prompt(self, acp, s, model, text=None, cancel=None):
        model.rounds, model.plan = self.rng.choice([0, 1, 3, 6]), self.calls
        model.full = self.rng.random() < 0.12
        acp.updates.clear(); timer = None
        if cancel is not None:
            line = json.dumps({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": s}}).encode() + b"\n"
            timer = threading.Timer(cancel, lambda: (acp.process.stdin.write(line), acp.process.stdin.flush())); timer.start()
        try: end = acp.call("session/prompt", {"sessionId": s, "prompt": [{"type": "text", "text": text or self.prose(300)}]})[2]["stopReason"]
        except ValueError as e:
            if "nothing to compact" in str(e): return count("nothing to compact")
            raise
        if end == "cancelled": model.last = None  # a prompt the model had not answered yet leaves the history
        if timer: timer.join()
        want(end == "end_turn" or cancel is not None and end == "cancelled", f"turn ended with {end}")
        count(f"turns {end}")
    def life(self):
        folder = Path(tempfile.mkdtemp(prefix=f"w{self.number}-", dir=self.root))
        for f in "home", "user", "work": (folder / f).mkdir()
        route.sign_in(folder / "home", VERSION)
        self.work = run.Workspace(folder / "work", self.rng, self.prose)
        model = Model(self.rng, self.prose, None)
        acp = self.start_process(folder, model); s = self.new(acp); self.full(acp, s)
        turns = 0
        while time.time() < self.until and len(FAILS) < 10:
            r = self.rng.random()
            if r < 0.06 and turns: self.prompt(acp, s, model, "/compact")
            else: self.prompt(acp, s, model, cancel=self.rng.random() if r > 0.92 else None)
            turns += 1; time.sleep(self.rng.choice([0.2, 1, 2]))
            if turns % 10 == 0:
                for d in "new",: shutil.rmtree(self.work.folder / d, ignore_errors=True)
                for f in self.work.folder.glob("scratch_*"): f.unlink()
            if self.number == 0:
                self.series.append(anon(acp.process.pid)); continue
            if turns % 7 == 0:  # a fork in a second process while this one goes on
                fork_model = Model(self.rng, self.prose, None); other = self.start_process(folder, fork_model)
                self.new(other)
                f = other.call("session/fork", {"sessionId": s, "cwd": str(self.work.folder), "mcpServers": self.servers()})[2]["sessionId"]
                self.full(other, f); count("forks")
                for _ in range(2): self.prompt(other, f, fork_model); self.prompt(acp, s, model)
                other.end(); fork_model.server.shutdown(); fork_model.server.server_close()
            if turns % 5 == 0:  # release and resume
                acp.end(); err = (folder / "stderr").read_text()
                if "panic" in err: fail(err)
                acp = self.start_process(folder, model); run.resume(acp, s, self.work); count("resumes"); self.full(acp, s)
                acp.call("session/resume", {"sessionId": s, "cwd": str(self.work.folder), "mcpServers": self.servers()})
                self.full(acp, s)
            if turns >= 25: break
        if self.number == 0: time.sleep(13); self.series.append(anon(acp.process.pid)); print("long process idle anon", self.series[-1])
        acp.end(); err = (folder / "stderr").read_text()
        if err.strip(): print(f"stderr of worker {self.number}:", err[-400:], flush=True)
        model.server.shutdown(); model.server.server_close(); shutil.rmtree(folder)

binary, minutes, workers = os.path.abspath(sys.argv[1]), float(sys.argv[2]), int((sys.argv + ["3"])[3])
sys.setswitchinterval(0.0005)
VERSION = os.popen(f"{binary} --version").read().split()[1]
root = Path(tempfile.mkdtemp(prefix="cielr-stress-", dir="/dev/shm")); mcp = serve(Mcp)
own = shutil.copy(binary, root / "cielr"); until = time.time() + minutes * 60; ws = []
for i in range(workers): w = Worker(own, i, until, mcp, root); w.start(); ws.append(w)
started = time.time()
while any(w.is_alive() for w in ws):
    time.sleep(5)
    if int(time.time() - started) % 300 < 5: print(int(time.time() - started), dict(COUNT), flush=True)
for w in ws: w.join()
shutil.rmtree(root)
s = ws[0].series
print(json.dumps({"minutes": round((time.time() - started) / 60, 1), "counts": dict(COUNT), "fails": len(FAILS),
    "long_process_anon": [round(x, 2) for x in s[:: max(1, len(s) // 30)]] + [round(s[-1], 2) if s else None]}, indent=1))
sys.exit(bool(FAILS))
