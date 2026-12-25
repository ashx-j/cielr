import sys
src = open("net.py").read(); cut = src.index("# ---- dns"); exec(src[:cut])
def conn(pid): pass
def lag(down, mcp, stop=.001):
    """The provider drops every packet for `down` s after the prompt. The MCP server takes 3 x `mcp` s."""
    def f(h):
        subprocess.run(["ip", "addr", "add", "10.9.0.3/32", "dev", "lo"], capture_output=True); hosts("10.9.0.3"); p = Provider(); Tools.wait = mcp
        rule = ["OUTPUT", "-d", "10.9.0.3", "-j", "DROP"]; subprocess.run(["iptables", "-w", "-I", *rule], check=True)
        try:
            x = h.start(); x.new([CIEL]); t = x.write(x.prompt()); time.sleep(down); subprocess.run(["iptables", "-w", "-D", *rule], check=True); at, j = x.wait(x.id); return got(j), round((at - t) * 1e3), brief(p.ev, t), x.end()
        finally: p.close(); subprocess.run(["iptables", "-w", "-F", "OUTPUT"]); Tools.wait = 0
    return f
case("packets lost 0.5 s, MCP 0.6 s", lag(.5, .2)); case("packets lost 1.2 s, MCP 1.5 s", lag(1.2, .5)); case("packets lost 3.2 s, MCP 3.6 s", lag(3.2, 1.2))
def late(away, mcp):
    def f(h):
        Tools.wait = mcp; x = h.start(); x.new([CIEL]); i = x.write(x.prompt()); time.sleep(away); p = Provider(); at, j = x.wait(x.id); Tools.wait = 0; e = brief(p.ev, i); p.close(); return got(j), round((at - i) * 1e3), e, x.end()
    return f
for i in range(5): case("refused for 0.05 s, MCP 0.3 s", late(.05, .1))
def mandated(name, s, e):
    def f(h):
        def o(*a): subprocess.run(["openssl", *a], cwd=C, check=True, capture_output=True)
        n = f"{name}{b}"; (C / f"{n}.idx").touch(); (C / f"{n}.cnf").write_text(f"[ca]\ndefault_ca=d\n[d]\ndatabase={n}.idx\nnew_certs_dir=.\ndefault_md=sha256\npolicy=p\nrand_serial=yes\nunique_subject=no\n[p]\ncommonName=supplied\n")
        o("ca", "-batch", "-config", f"{n}.cnf", "-in", "s.csr", "-cert", "ca.pem", "-keyfile", "ca.key", "-out", f"{n}.pem", "-notext", "-startdate", s, "-enddate", e, "-extfile", "ext")
        p = Provider(); p.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); p.ctx.load_cert_chain(C / f"{n}.pem", C / "s.key")
        try: x = h.start(); x.new(); t = time.monotonic(); r = x.ask(); return r, x.end(), brief(p.ev, t)
        finally: p.close()
    return f
case("certificate over (clock ahead)", mandated("past", "20200101000000Z", "20210101000000Z")); case("certificate not yet (clock behind)", mandated("future", "20400101000000Z", "20410101000000Z"))
def handshake(h):
    """Bytes and time that a full handshake costs against one with a ticket: the CPU of a prompt whose ticket was used up."""
    p = Provider(idle=.1); x = h.start(); x.new(); x.ask(); out = {"psk": [], "full": []}
    cpu = lambda: time.clock_gettime_ns(((~x.pid) << 3) | 2) / 1e6
    for i in range(24):
        time.sleep(.25)
        if i % 2: p.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); p.ctx.load_cert_chain(C / "s.pem", C / "s.key")
        k = len(p.ev); c = cpu(); s = time.monotonic(); x.ask(); hit = [e for e in p.ev[k:] if e[2] == "tls"]; out["psk" if hit[0][3]["reused"] else "full"].append(cpu() - c)
    p.close(); x.end(); import statistics; return {k: (len(v), round(statistics.median(v), 2)) for k, v in out.items() if v}
case("CPU of a turn, ticket or full", handshake)
def closes(h):
    """close(session) and stdin's end while a lookup hangs behind a stopped prompt"""
    sink = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); sink.bind(("127.0.0.9", 53)); hosts(dns="127.0.0.9"); Tools.wait = .2; x = h.start(); x.new([CIEL]); x.write(x.prompt()); i = x.id; time.sleep(.1); x.write(x.cancel()); r = got(x.wait(i)[1]); Tools.wait = 0; return r, "exit", x.end(30)
for i in range(3): case("exit after a stop, lookup hangs", closes)
def stops(n, hang):
    """The user stops n prompts while MCP servers connect, and the lookup hangs. Then a session is made."""
    def f(h):
        sink = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); sink.bind(("127.0.0.9", 53)); hosts(dns="127.0.0.9"); Tools.wait = .1; x = h.start(); x.new([CIEL]); out = []
        for _ in range(n): t = x.write(x.prompt()); i = x.id; time.sleep(.05); x.write(x.cancel()); at, j = x.wait(i); out.append(round((at - t) * 1e3))
        Tools.wait = 0; s = time.monotonic(); x.new(); return "prompt until stopped", out, "session/new after it", round((time.monotonic() - s) * 1e3, 1), "exit", x.end(30)
    return f
case("5 stops during MCP, lookup hangs", stops(5, True))
def warm(h):
    p = Provider(); x = h.start(); x.new(); x.write(x.line("_cielr/prewarm", {"sessionId": x.sid}, True)); time.sleep(.3); t = time.monotonic(); r = x.ask(); e = brief(p.ev, t); p.close(); return r, e, x.end()
case("prewarm, then a prompt", warm)
