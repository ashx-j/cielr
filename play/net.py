from rev import *
from concurrent.futures import ThreadPoolExecutor
begin(); b = sys.argv[1]; only = sys.argv[2].split(",") if len(sys.argv) > 2 else None
SAYS = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "lab", "version": "1"}}
class Tools(http.server.BaseHTTPRequestHandler):
    protocol_version, disable_nagle_algorithm, wait = "HTTP/1.1", True, 0
    def do_POST(self):
        q = json.loads(self.rfile.read(int(self.headers["content-length"]))); time.sleep(Tools.wait)
        if "id" not in q: return self.say(202, b"")
        self.say(200, b"event: message\ndata: " + json.dumps({"jsonrpc": "2.0", "id": q["id"], "result": {"initialize": SAYS, "tools/list": {"tools": []}}[q["method"]]}).encode() + b"\n\n")
    def do_DELETE(self): self.say(200, b"")
    def say(self, status, body):
        self.send_response(status); self.send_header("content-type", "text/event-stream"); self.send_header("mcp-session-id", "lab"); self.send_header("content-length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 8931), Tools); srv.daemon_threads = True; threading.Thread(target=srv.serve_forever, daemon=True).start()
CIEL = {"type": "http", "name": "ciel", "url": "http://127.0.0.1:8931/mcp", "headers": []}
def notes(x, k=0): return [str(u[1]["params"].get("update", {}).get("title") or u[1]["params"].get("update", {}).get("error") or "")[:120] for u in x.ups[k:] if u[1]["params"].get("update", {}).get("sessionUpdate") in ("notice", "retry")]
def case(name, f):
    if only and not any(o in name for o in only): return
    h = Home(b); hosts("127.0.0.1")
    try: print(f"{name:36} {b:8}", f(h), flush=True)
    except Exception as e: import traceback; print(f"{name:36} {b:8} EXC {e!r} {traceback.format_exc()[-300:]}", flush=True)
    finally: subprocess.run(["pkill", "-KILL", "-f", str(h.home)]) if 0 else None; h.drop()
def one(h, p=None, servers=(), limit=200, **env):
    x = h.start(**env); x.new(servers); t = time.monotonic(); r = x.ask(limit=limit); time.sleep(.1); e = x.end(); return r, "exit", e, brief(p.ev, t) if p else "", notes(x)
# ---- dns
sink = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); sink.bind(("127.0.0.9", 53)); 
def dnshang(h): hosts(dns="127.0.0.9"); return one(h)
def nxdomain(h): hosts(dns="127.0.0.8"); return one(h)
def dns_other(n):
    """n sessions prompt while the name lookup hangs. How long does a further session/new take, a cancel, and the exit?"""
    def f(h):
        hosts(dns="127.0.0.9"); x = h.start(); s = [x.new() for _ in range(n)]; ids = []
        for q in s: x.write(x.prompt(sid=q)); ids.append(x.id); time.sleep(.02)
        time.sleep(.1); t = time.monotonic(); x.new(); new = round((time.monotonic() - t) * 1e3, 1); t = time.monotonic(); x.write(*[x.cancel(q) for q in s]); c = [round((x.wait(i)[0] - t) * 1e3, 1) for i in ids]; return "session/new", new, "cancels", c, "exit", x.end(30)
    return f
def dns_again(h):
    """The user sends and stops 6 times while the lookup hangs, then sends again after DNS is back."""
    hosts(dns="127.0.0.9"); x = h.start(); x.new(); out = []
    for _ in range(6): x.write(x.prompt()); i = x.id; time.sleep(.05); t = x.write(x.cancel()); at, j = x.wait(i); out.append((round((at - t) * 1e3, 1), got(j)))
    p = Provider(); hosts("127.0.0.1"); r = x.ask(); p.close(); return out, "after", r, x.end(30)
case("dns hangs", dnshang); case("dns refuses", nxdomain); case("dns hangs, 1 session", dns_other(1)); case("dns hangs, 3 sessions", dns_other(3)); case("dns hangs, 5 sessions", dns_other(5)); case("dns hangs, stops", dns_again)
# ---- providers
def prov(f=None, pre=None, **k):
    def g(h):
        p = Provider(**k)
        try:
            if pre: pre(p)
            return (f or one)(h, p)
        finally: p.close()
    return g
case("nobody listens", lambda h: one(h))
def off(h):
    subprocess.run(["ip", "link", "set", "lo", "down"])
    try: return one(h)
    finally: subprocess.run(["ip", "link", "set", "lo", "up"])
case("no network", off)
case("provider never says hello", prov(hello_wait=300))
def dead(h):
    subprocess.run(["ip", "addr", "add", "10.9.0.2/32", "dev", "lo"], capture_output=True); hosts("10.9.0.1", "10.9.0.2"); subprocess.run(["ip", "route", "add", "10.9.0.1/32", "dev", "lo"], capture_output=True); subprocess.run(["iptables", "-w", "-I", "OUTPUT", "-d", "10.9.0.1", "-j", "DROP"], check=True)
    p = Provider()
    try: return one(h, p)
    finally: p.close(); subprocess.run(["iptables", "-w", "-F", "OUTPUT"])
case("1st address dead", dead)
def prox(answer=None, wait=0):
    def f(h):
        p = Provider(proxy=True, port=0, connect_wait=wait)
        if answer: p.answer_connect = answer
        try: return one(h, p, HTTPS_PROXY=f"http://u:pw@127.0.0.1:{p.port}")
        finally: p.close()
    return f
case("proxy never answers", prox(wait=300)); case("proxy says 407", prox(b"HTTP/1.1 407 No\r\n\r\n")); case("proxy says 502", prox(b"HTTP/1.1 502 No\r\n\r\n")); case("proxy hangs up", prox(b"x 000 "))
def wrong(cert):
    def f(h):
        def o(*a): subprocess.run(["openssl", *a], cwd=C, check=True, capture_output=True)
        s, e = {"past": ("20200101000000Z", "20210101000000Z"), "future": ("20400101000000Z", "20410101000000Z")}[cert]
        o("x509", "-req", "-in", "s.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-out", f"{cert}{b}.pem", "-not_before", s, "-not_after", e, "-extfile", "ext")
        p = Provider(); p.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); p.ctx.load_cert_chain(C / f"{cert}{b}.pem", C / "s.key")
        try: return one(h, p)
        finally: p.close()
    return f
case("certificate over (clock ahead)", wrong("past")); case("certificate not yet (clock behind)", wrong("future"))
def late(h):
    """The provider is away for the first 150 ms of a turn whose MCP server takes 300 ms."""
    Tools.wait = .1; x = h.start(); x.new([CIEL]); i = x.write(x.prompt()); time.sleep(.15); p = Provider(); at, j = x.wait(x.id); r = round((at - i) * 1e3, 1), got(j); Tools.wait = 0; e = brief(p.ev, i); p.close(); return r, e, notes(x), x.end()
case("provider back before the request", late)
def quits(h, p): Tools.wait = .2; r = one(h, p, [CIEL]); Tools.wait = 0; return r
case("provider closes the idle one", prov(quits, idle=.1))
# ---- sign-in
def renewed(h, p):
    Tools.wait = .1; x = h.start(); x.new([CIEL]); t = x.write(x.prompt()); time.sleep(.1); h.auth(token="z"); at, j = x.wait(x.id); Tools.wait = 0; return got(j), brief(p.ev, t), [k.get("auth") for *_, w, k in p.ev if w == "request"], x.end()
case("token renewed by another process", prov(renewed))
def removed(h, p):
    Tools.wait = .1; x = h.start(); x.new([CIEL]); t = x.write(x.prompt()); time.sleep(.1); (h.home / "auth.json").unlink(); at, j = x.wait(x.id); Tools.wait = 0; time.sleep(.1); return got(j), brief(p.ev, t), x.end()
case("sign-in removed during the turn", prov(removed))
def fifo(h, p):
    x = h.start(); x.new(); (h.home / "auth.json").unlink(); os.mkfifo(h.home / "auth.json"); t = x.write(x.prompt()); i = x.id; time.sleep(.3); c = x.write(x.cancel()); at, j = x.wait(i, 5); r = round((at - c) * 1e3, 1), got(j)
    s = time.monotonic(); x.new(); n = round((time.monotonic() - s) * 1e3, 1) if 0 else None
    return "answer to the stop", r, "exit", x.end(10)
case("auth.json hangs, the user stops", prov(fifo))
# ---- tickets
def tickets(h, p):
    x = h.start(); x.new(); x.ask(); x.ask(); out = []
    p.close(); [c for c in ()]; k = len(p.ev); 
    return out
def lost(h):
    """A turn, then the connection ends. 3 prompts find nobody there, then the provider is back."""
    p = Provider(idle=.3); x = h.start(); x.new(); x.ask(); time.sleep(.6); p.close(); bad = []
    for _ in range(3): x.write(x.prompt()); i = x.id; time.sleep(.6); x.write(x.cancel()); bad.append(got(x.wait(i)[1]))
    q = Provider(); q.ctx = p.ctx; t = time.monotonic(); r = x.ask(); ev = brief(q.ev, t); q.close(); return bad, r, ev, x.end()
case("tickets after refused connections", lost)
def many(h, p):
    p.idle = .2; x = h.start(); x.new(); t = time.monotonic()
    for _ in range(6): x.ask(); time.sleep(.4)
    x.end(); hs = [k for *_, w, k in p.ev if w == "hello"]; sh = [s for k in hs for s in k["share"]]; return "randoms", len({k["random"] for k in hs}), "of", len(hs), "shares", len(set(sh)), "of", len(sh), "tickets", [k["psk"] for k in hs], [g for g, _ in hs[0]["share"]]
case("fresh keys and tickets", prov(many))
def cancels(h, p):
    p.idle = .2; x = h.start(); x.new(); x.ask(); time.sleep(.4); t = time.monotonic()
    for _ in range(4): x.write(x.prompt()); i = x.id; time.sleep(.0015); x.write(x.cancel()); x.wait(i); time.sleep(.05)
    k = len(p.ev); r = x.ask(); ev = brief(p.ev, t); x.end(); return r, ev
case("tickets after stops", prov(cancels))
# ---- crowds
def two(h, p):
    x = h.start(); l1 = x.line("session/new", {"cwd": str(h.work), "mcpServers": []}); i1 = x.id; l2 = x.line("session/new", {"cwd": str(h.work), "mcpServers": []}); i2 = x.id; x.write(l1, l2); s = [x.wait(i)[1]["result"]["sessionId"] for i in (i1, i2)]; t = time.monotonic(); ids = []; ls = []
    for q in s: ls.append(x.prompt(sid=q)); ids.append(x.id)
    x.write(*ls); r = [got(x.wait(i)[1]) for i in ids]; time.sleep(.1); return r, brief(p.ev, t), x.end()
case("2 sessions at once", prov(two))
def five(h, p):
    def go(_): x = h.start(); x.new(); r = x.ask(); return r[1], x.end()
    with ThreadPoolExecutor(5) as e: r = list(e.map(go, range(5)))
    return r, "connections", p.n, sorted(q.name[-6:] for q in (h.home / "sessions").glob("*"))
case("5 processes on 1 home", prov(five))
# ---- idle
def state(x):
    pid = x.pid; t = os.listdir(f"/proc/{pid}/task"); f = [os.readlink(f"/proc/{pid}/fd/{k}").split(":")[0].replace(str(x.h.dir), "") for k in os.listdir(f"/proc/{pid}/fd")]; s = Path(f"/proc/{pid}/smaps_rollup").read_text(); g = lambda k: int(re.search(rf"^{k}:\s+(\d+)", s, re.M)[1])
    w = sum(int(re.search(r"^voluntary_ctxt_switches:\s+(\d+)", Path(f"/proc/{pid}/task/{q}/status").read_text(), re.M)[1]) for q in t)
    return f"threads {len(t)} files {len(f)} pss {g('Pss')} own {g('Anonymous')} switches {w}"
def idle(upto):
    def f(h, p):
        if upto == "initialize+": (h.home / "sessions").mkdir(mode=0o700); (h.home / "sessions/.last-prune").touch()
        x = h.start(); out = []
        if upto in ("new", "turn"): x.new()
        if upto == "turn": x.ask()
        for s in (.05, 1, 11): time.sleep(s); out.append(state(x))
        return out, "exit", x.end()
    return f
for u in ("initialize", "initialize+", "new", "turn"): case(f"idle after {u}", prov(idle(u)))
