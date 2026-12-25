from rev import *
begin(); B = ["release", "base", "head"]
def case(name, f):
    for b in B:
        h = Home(b)
        try: print(f"{name:34} {b:8}", f(h), flush=True)
        except Exception as e: print(f"{name:34} {b:8} EXC {e!r}", flush=True)
        finally: h.drop()
def world(f, **k):
    def g(h):
        pr = Provider(**k)
        try: return f(h, pr)
        finally: pr.close()
    return g
def logs(h): return [json.loads(l).get("type", "?") if l.strip().startswith("{") else l[:20] for p in (h.home / "sessions").glob("*.jsonl") for l in p.read_text().splitlines()]
def plain(h, p):
    x = h.start(); x.new(); t = time.monotonic(); r = x.ask(); r2 = x.ask(); e = x.end(); time.sleep(.05); return r, r2, "exit", e, brief(p.ev, t)
case("plain", world(plain))
def cancelled(after):
    def f(h, p):
        x = h.start(); x.new(); t = time.monotonic()
        if after is None: x.write(x.prompt(), x.cancel())
        else: x.write(x.prompt()); time.sleep(after / 1e3); x.write(x.cancel())
        at, j = x.wait(x.id); r = round((at - t) * 1e3, 1), got(j); time.sleep(.3); ev = brief(p.ev, t); n = len(p.reqs); l = logs(h); x.ask("Second."); b = p.reqs[-1][2]
        x.end(); return r, "requests", n, ev, "log", l, "next holds 1st:", b.count(b"Say hello.")
    return f
for a in (None, 0, .3, .6, 1, 2, 4): case(f"cancel after {a} ms", world(cancelled(a)))
for a in (None, 0, 5, 30): case(f"cancel after {a} ms, proxy 50 ms", lambda h, a=a: (lambda p: (h.env.update(HTTPS_PROXY=f"http://u:pw@127.0.0.1:{p.port}"), cancelled(a)(h, p), p.close())[1])(Provider(proxy=True, port=0, connect_wait=.05)))
def said(text, sid=None, **k):
    def f(h, p):
        x = h.start(); x.new(); t = time.monotonic(); r = x.ask(text, **k); time.sleep(.2); ev = brief(p.ev, t); x.end(); return r, ev, "requests", len(p.reqs)
    return f
case("/compact on an empty thread", world(said("/compact")))
case("bad image", world(said("hi", more=({"type": "image", "mimeType": "image/bmp", "data": "AAAA"},))))
def signed(**k):
    def f(h, p): h.auth(**k); return said("hi")(h, p)
    return f
case("signed out", world(signed(sign_in=False)))
case("expired, no refresh token", world(signed(expires=-5, refresh=False)))
case("expired, refresh token", world(signed(expires=-5)))
def gone(h, p):
    x = h.start(); x.new(); (h.home / "auth.json").unlink(); t = time.monotonic(); r = x.ask(); time.sleep(.2); ev = brief(p.ev, t); x.end(); return r, ev
case("sign-in deleted after new", world(gone))
def held(h, p):
    x = h.start(); x.new(); x.ask(); y = h.start(); y.call("session/resume", {"sessionId": x.sid, "cwd": str(h.work), "mcpServers": []}); y.sid = x.sid; k = len(p.ev); t = time.monotonic(); r = y.ask(); time.sleep(.2); ev = brief(p.ev[k:], t); y.end(); x.end(); return r, ev
case("the thread's lock is held", world(held))
def spare(h):
    for n in ("sessions",): pass
def nolog(h, p):
    x = h.start(); x.new(); d = h.home / "sessions"; subprocess.run(["mount", "--bind", d, d]); subprocess.run(["mount", "-o", "remount,ro,bind", d], check=True); t = time.monotonic()
    try: r = x.ask(); time.sleep(.2); return r, brief(p.ev, t), x.end()
    finally: subprocess.run(["umount", "-l", d])
case("sessions read-only after new", world(nolog))
def rohome(h, p):
    subprocess.run(["mount", "--bind", h.home, h.home]); subprocess.run(["mount", "-o", "remount,ro,bind", h.home], check=True)
    try: x = h.start(); x.new(); return got(x.made), x.end()
    finally: subprocess.run(["umount", "-l", h.home])
case("read-only home", world(rohome))
def full(left):
    def f(h, p):
        s = h.home / "sessions"; s.mkdir(); subprocess.run(["mount", "-t", "tmpfs", "-o", "size=64k", "none", s], check=True)
        try:
            (s / "fill").write_bytes(b"x" * (65536 - left)) ; x = h.start(); x.new(); t = time.monotonic(); r = x.ask() if x.sid else got(x.made); time.sleep(.2); return r, brief(p.ev, t), x.end()
        finally: subprocess.run(["umount", "-l", s])
    return f
for left in (0, 4096, 8192, 12288): case(f"full disk, {left} left", world(full(left)))
def nomodels(h, p): (h.home / "status/chatgpt.json").unlink(); x = h.start(); x.new(); return got(x.made), [q.name for q in (h.home / "sessions").glob("*")] if (h.home / "sessions").exists() else None, x.end()
case("no models", world(nomodels))
def badauth(h, p): (h.home / "auth.json").write_text("{"); x = h.start(); x.new(); t = time.monotonic(); return got(x.made)[:80], x.ask() if x.sid else None, brief(p.ev, t), x.end()
case("broken auth.json", world(badauth))
