"""Times of turns with a provider that is far away, on a link of its own with packets of 1,500 bytes.

Usage: far.py <round trip in ms> <none | seconds the MCP server takes for each answer> <rounds> <out> <binary>...
Each round and binary: a first turn, a 2nd one on the kept connection, a resume by a new process, a turn of the first process 2 minutes
later whose connection the provider closed, and meanwhile the resume of a long thread and its 2nd turn. The binaries take turns.
"""
from rev import *
import random, statistics
begin(); RTT, MCP, N, OUT, BS = float(sys.argv[1]), None if sys.argv[2] == "none" else float(sys.argv[2]), int(sys.argv[3]), open(sys.argv[4], "w"), sys.argv[5:]
def sh(c): subprocess.run(c.split(), check=True)
NS = f"far{os.getpid()}"; sh(f"ip netns add {NS}"); sh(f"ip link add v0 type veth peer name v1 netns {NS}"); sh("ip addr add 10.9.0.10/24 dev v0"); sh("ip link set v0 up"); sh(f"ip -n {NS} addr add 10.9.0.1/24 dev v1"); sh(f"ip -n {NS} link set v1 up")
sh(f"tc qdisc add dev v0 root netem delay {RTT / 2}ms limit 100000"); sh(f"ip netns exec {NS} tc qdisc add dev v1 root netem delay {RTT / 2}ms limit 100000")
for ns in ("", f"ip netns exec {NS} "): sh(ns + "sysctl -qw net.ipv4.tcp_no_metrics_save=1")
hosts("10.9.0.1"); subprocess.run(["ping", "-c", "2", "-q", "10.9.0.1"], stdout=subprocess.DEVNULL)
W = "alpha beta gamma delta sigma store fetch parse token index queue panic width chunk".split(); rng = random.Random(1)
def words(n): return " ".join(rng.choice(W) for _ in range(n // 6))
class Far(Provider):
    IDLE = 60
    def serve(self, c, n):
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); c = self.ctx.wrap_socket(c, server_side=True); c.settimeout(Far.IDLE); f = c.makefile("rb", 1 << 16)
        while True:
            try: line = f.readline()
            except (OSError, ssl.SSLError): return
            if not line: return
            h = {}
            while (l := f.readline().strip()): k, _, v = l.decode().partition(":"); h[k.lower()] = v.strip()
            if "content-length" in h: body = f.read(int(h["content-length"]))
            else:
                parts = []
                while (m := int(f.readline().split(b";")[0], 16)): parts.append(f.read(m)); f.readline()
                f.readline(); body = b"".join(parts)
            self.reqs.append((time.monotonic(), len(body), n)); step = self.script.pop(0) if self.script else {"text": "Done. It works."}; i = len(self.reqs); at = {"output_index": 0, "item_id": f"m{i}"}
            if "text" in step: w = {"type": "message", "id": f"m{i}", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": step["text"], "annotations": []}]}; mid = [{"type": "response.output_item.added", **at, "item": {**w, "content": []}}, {"type": "response.output_text.delta", **at, "content_index": 0, "delta": step["text"]}]
            else: w = {"type": "function_call", "id": f"m{i}", "call_id": f"c{i}", "namespace": "cielr", "name": step["call"], "arguments": json.dumps(step["args"]), "status": "completed"}; mid = []
            out = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"
            for ev in ({"type": "response.created", "response": {"id": f"r{i}", "status": "in_progress"}}, *mid, {"type": "response.output_item.done", "output_index": 0, "item": w}, {"type": "response.completed", "response": {"id": f"r{i}", "status": "completed", "output": [w], "usage": {"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 10}, "total_tokens": 1050}}}):
                d = f"event: {ev['type']}\ndata: {json.dumps(ev)}\n\n".encode(); out += b"%x\r\n%s\r\n" % (len(d), d)
            c.sendall(out + b"0\r\n\r\n")
here, there = os.open("/proc/self/ns/net", os.O_RDONLY), os.open(f"/run/netns/{NS}", os.O_RDONLY)
os.setns(there, 0x40000000); p = Far(); os.setns(here, 0x40000000)
def tool(name): return {"name": name, "description": f"The tool {name}. " + "It says when to call it and what it returns. " * 12, "inputSchema": {"type": "object", "properties": {k: {"type": "string", "description": f"The {k} of the call."} for k in ("query", "thread", "reason")}, "required": ["query"]}}
class Tools(http.server.BaseHTTPRequestHandler):
    protocol_version, disable_nagle_algorithm = "HTTP/1.1", True
    def do_POST(self):
        q = json.loads(self.rfile.read(int(self.headers["content-length"]))); time.sleep(MCP or 0)
        if "id" not in q: return self.say(202, b"")
        r = {"initialize": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "lab", "version": "1"}}, "tools/list": {"tools": [tool(n) for n in ("tool_search", "task_status", "delegate_task", "link_pull_request")]}}[q["method"]]
        self.say(200, b"event: message\ndata: " + json.dumps({"jsonrpc": "2.0", "id": q["id"], "result": r}).encode() + b"\n\n")
    def do_DELETE(self): self.say(200, b"")
    def say(self, status, body):
        self.send_response(status); self.send_header("content-type", "text/event-stream"); self.send_header("mcp-session-id", "lab"); self.send_header("content-length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 8931), Tools); srv.daemon_threads = True; threading.Thread(target=srv.serve_forever, daemon=True).start()
SERVERS = [] if MCP is None else [{"type": "http", "name": "ciel", "url": "http://127.0.0.1:8931/mcp", "headers": []}]
TOLD, ASKS = words(12000), words(250)
def turn(row, b, x, told, began=None):
    c = [{"type": "text", "text": f"<t3_code_instructions>\n{TOLD}\n</t3_code_instructions>\n\n<user_request>\n{ASKS}\n</user_request>"}, {"type": "text", "text": f"<runtime_info>{TOLD[:600]}</runtime_info>"}] if told else [{"type": "text", "text": ASKS}]
    k, u, n = len(p.reqs), len(x.ups), p.n; s = x.write(x.line("session/prompt", {"sessionId": x.sid, "prompt": c, "_meta": {"cielr": {"request": {"from": "user", "text": ASKS}}}})); at, j = x.wait(x.id)
    if got(j) != "end_turn" or len(p.reqs) != k + 1: print("ODD", row, b, got(j), len(p.reqs) - k, flush=True); return
    text = next(t for t, y in x.ups[u:] if y["params"].get("update", {}).get("sessionUpdate") == "agent_message_chunk")
    OUT.write(json.dumps({"rtt": RTT, "mcp": MCP, "row": row, "bin": b, "request": (p.reqs[k][0] - s) * 1e3, "text": (text - s) * 1e3, "all": (p.reqs[k][0] - began) * 1e3 if began else None, "bytes": p.reqs[k][1], "opened": p.n - n}) + "\n"); OUT.flush()
def resume(h, sid): x = h.start(); x.sid = sid; r = x.call("session/resume", {"sessionId": sid, "cwd": str(h.work), "mcpServers": SERVERS})[1]; assert "result" in r, r; return x
def new(h): x = h.start(); x.new(SERVERS); assert x.sid, x.made; return x
# A long thread, which the first binary wrote. Each play starts from the same copy, in the same folder.
long = Home(BS[0]); (long.work / "a.rs").write_text("".join(f'    let {rng.choice(W)}_{i} = {rng.choice(W)}("{rng.getrandbits(60)}");\n' for i in range(700)))
x = new(long); far = RTT
for i in range(16): p.script = [{"call": "read", "args": {"path": "a.rs", "offset": 1 + i, "limit": 500}}, {"text": words(900)}]; r = x.ask(words(300)); assert r[1] == "end_turn", r
LONG = x.sid; x.end(); kept = long.dir / "kept"; shutil.copytree(long.home, kept)
alive = []; t0 = time.monotonic()
for i in range(N):
    for b in BS[i % len(BS):] + BS[:i % len(BS)]:
        h = Home(b); s = time.monotonic(); x = new(h); turn("first", b, x, True, s); time.sleep(.35); turn("second, kept", b, x, False); alive.append((time.monotonic(), h, x, b))
        time.sleep(.05)
print("first part", round(time.monotonic() - t0), "s", flush=True)
for i in range(N):
    for b in BS[i % len(BS):] + BS[:i % len(BS)]:
        # the threads that have waited 2 minutes come first
        while alive and time.monotonic() - alive[0][0] > 120:
            _, h, x, c = alive.pop(0); turn("2 minutes later, closed", c, x, False); sid = x.sid; x.end(); s = time.monotonic(); y = resume(h, sid); turn("resume", c, y, True, s); y.end(); h.drop()
        shutil.rmtree(long.home); shutil.copytree(kept, long.home); long.bin = BIN / b; s = time.monotonic(); x = resume(long, LONG); turn("resume, long", b, x, True, s); time.sleep(.35); turn("second, kept, long", b, x, False); x.end()
while alive:
    at, h, x, c = alive.pop(0); time.sleep(max(0, 120 - (time.monotonic() - at))); turn("2 minutes later, closed", c, x, False); sid = x.sid; x.end(); s = time.monotonic(); y = resume(h, sid); turn("resume", c, y, True, s); y.end(); h.drop()
print("all", round(time.monotonic() - t0), "s", flush=True); long.drop(); sh(f"ip netns del {NS}")
