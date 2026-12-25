from rev import *
begin()
def relay(a, b):
    try:
        while (d := a.recv(65536)): b.sendall(d)
    except OSError: pass
    for s in (a, b):
        try: s.shutdown(socket.SHUT_RDWR)
        except OSError: pass
def tls_proxy(to):
    """An https proxy in front of the plain one at `to`."""
    c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); c.load_cert_chain(C / "s.pem", C / "s.key"); s = socket.create_server(("127.0.0.1", 0))
    def go():
        while True:
            a, _ = s.accept()
            def one(a=a):
                try: a = c.wrap_socket(a, server_side=True)
                except OSError: return
                b = socket.create_connection(("127.0.0.1", to)); a.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); b.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); threading.Thread(target=relay, args=(a, b), daemon=True).start(); relay(b, a)
            threading.Thread(target=one, daemon=True).start()
    threading.Thread(target=go, daemon=True).start(); return s.getsockname()[1]
def case(name, set=None, proxy=None, **k):
    for b in ("release", "base", "head"):
        h = Home(b); p = Provider(proxy=bool(proxy), port=0 if proxy else 443, **k); env = {}
        if set: set(p.ctx)
        if proxy == "http": env = {"HTTPS_PROXY": f"http://127.0.0.1:{p.port}"}
        if proxy == "https": env = {"HTTPS_PROXY": f"https://localhost:{tls_proxy(p.port)}"}
        try:
            x = h.start(**env); x.new(); t = time.monotonic(); r = [x.ask(), x.ask(), x.ask("y" * 300000)]; p.idle = .05; print(f"{name:28} {b:8}", r, x.end(), brief(p.ev, t), [len(q[2]) for q in p.reqs], flush=True)
        except Exception as e: print(name, b, repr(e), flush=True)
        finally: p.close(); h.drop()
def v12(c): c.maximum_version = ssl.TLSVersion.TLSv1_2
def p384(c): c.set_ecdh_curve("secp384r1")
def nalpn(c): pass
case("TLS 1.3"); case("TLS 1.2", v12); case("hello retry", p384); case("http proxy", proxy="http"); case("https proxy", proxy="https"); case("https proxy, TLS 1.2 inside", v12, "https"); case("https proxy, hello retry", p384, "https")
