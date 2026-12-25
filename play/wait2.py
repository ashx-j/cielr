from rev import *
import statistics
begin(); 'PIN' in os.environ and os.sched_setaffinity(0, {2, 3}); P = "10.9.0.1"; subprocess.run(["ip", "addr", "add", P + "/32", "dev", "lo"], check=True); hosts(P)
def far(ms):
    subprocess.run(["tc", "qdisc", "del", "dev", "lo", "root"], capture_output=True)
    if not ms: return
    for c in (f"tc qdisc add dev lo root handle 1: prio", f"tc qdisc add dev lo parent 1:3 handle 30: netem delay {ms / 2}ms", f"tc filter add dev lo parent 1: protocol ip prio 1 u32 match ip dst {P} flowid 1:3", f"tc filter add dev lo parent 1: protocol ip prio 1 u32 match ip src {P} flowid 1:3"): subprocess.run(c.split(), check=True)
SAYS = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "lab", "version": "1"}}
TOOL = {"tools": [{"name": "add_note", "description": "Adds.", "inputSchema": {"type": "object"}}]}
class Tools(http.server.BaseHTTPRequestHandler):
    protocol_version, disable_nagle_algorithm, wait = "HTTP/1.1", True, 0
    def do_POST(self):
        q = json.loads(self.rfile.read(int(self.headers["content-length"]))); time.sleep(Tools.wait)
        if "id" not in q: return self.say(202, b"")
        self.say(200, b"event: message\ndata: " + json.dumps({"jsonrpc": "2.0", "id": q["id"], "result": {"initialize": SAYS, "tools/list": TOOL}[q["method"]]}).encode() + b"\n\n")
    def do_DELETE(self): self.say(200, b"")
    def say(self, status, body):
        self.send_response(status); self.send_header("content-type", "text/event-stream"); self.send_header("mcp-session-id", "lab"); self.send_header("content-length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 8931), Tools); srv.daemon_threads = True; threading.Thread(target=srv.serve_forever, daemon=True).start()
CIEL = {"type": "http", "name": "ciel", "url": "http://127.0.0.1:8931/mcp", "headers": []}
p = Provider()
N = int(sys.argv[1]) if len(sys.argv) > 1 else 25
for rtt in map(float, sys.argv[2].split(',')):
    far(rtt)
    for mcp in [None if m == '-' else float(m) for m in sys.argv[3].split(',')]:
        res = {b: [] for b in os.environ.get("BINS", "release,base,head").split(",")}
        for i in range(N):
            for b in res:
                h = Home(b)
                Tools.wait = mcp or 0
                x = h.start(wrap=("taskset", "-c", "0") if "PIN" in os.environ else ()); x.new([] if mcp is None else [CIEL]); k = len(p.ev); t = x.write(x.prompt()); at, j = x.wait(x.id); hit = [e[0] for e in p.ev[k:] if e[2] == "request"]
                if got(j) != "end_turn" or not hit: print('ODD', b, rtt, mcp, round((at - t) * 1e3), got(j), brief(p.ev[k:], t), flush=True)
                if hit: res[b].append(hit[0] - (x.t0 if 'START' in os.environ else t))
                x.end(); h.drop()
        q = lambda v: f"{statistics.median(v) * 1e3:7.2f} ({sorted(v)[len(v) // 4] * 1e3:.2f}-{sorted(v)[3 * len(v) // 4] * 1e3:.2f})"
        print(f"rtt {rtt:5} mcp {mcp!s:5}", *(f"{b} {q(v)}" for b, v in res.items()), flush=True)
