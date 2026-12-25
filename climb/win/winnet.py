"""What cielr.exe does when the network or the provider goes wrong. Plays each case several times with every binary and counts the outcomes.

Usage: winnet.py <folder of exes> [--times 6]
"""
import argparse, collections, json, re, socket, ssl, struct, sys, threading, time
from pathlib import Path
import winlab, lab
from winlab import Lab, Model, clear
from winplay import UUID

class Odd(Model):
    """Each connection or request takes the next step of `plan`, `ok` when it is empty."""
    def __init__(self): self.plan, self.heads, self.asked = [], 0, []; super().__init__()
    def step(self): return self.plan.pop(0) if self.plan else "ok"
    def reset(self, c): c.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("hh", 1, 0)); c.close()
    def serve_all(self, raw):
        raw.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); head = b""
        while b"\r\n\r\n" not in head:
            d = raw.recv(4096)
            if not d: return
            head += d
        at = self.plan[0] if self.plan else ""
        if at.startswith("proxy "):
            self.plan.pop(0)
            if at == "proxy 407": raw.sendall(b"HTTP/1.1 407 Proxy Authentication Required\r\ncontent-length: 0\r\n\r\n")
            if at == "proxy 502": raw.sendall(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n")
            if at == "proxy reset": self.reset(raw)
            else: raw.close()
            return
        raw.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
        if at == "tls eof": self.plan.pop(0); raw.recv(100); raw.close(); return
        if at == "tls silent": self.plan.pop(0); self.held.append(raw); return
        try: c = self.ctx.wrap_socket(raw, server_side=True, suppress_ragged_eofs=True)
        except (OSError, ssl.SSLError): return
        self.joined(c); f = c.makefile("rb", 1 << 16)  # Holds the socket open until it is closed too.
        while True:
            line = f.readline()
            if not line: return
            h = {}
            while (l := f.readline().strip()): k, _, v = l.decode().partition(":"); h[k.lower()] = v.strip()
            if line.startswith(b"HEAD"): self.heads += 1; c.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"); continue
            step = self.step(); self.asked.append(step); error = json.dumps({"error": {"message": "The server said no, clearly.", "type": "invalid_request_error", "code": "nope"}}).encode()
            def refuse(code, extra=b""): c.sendall(b"HTTP/1.1 %d No\r\ncontent-type: application/json\r\n%scontent-length: %d\r\n\r\n%s" % (code, extra, len(error), error))
            if step.startswith("early "):
                f.read(20000); refuse(400)
                if step == "early reset": f.close(); self.reset(c)
                elif step == "early close": f.close(); c.close()
                elif step == "early hold": time.sleep(1.5); f.close(); c.close()
                return
            size, slow = 0, step == "slow body"
            while (n := int(f.readline().split(b";")[0], 16)):
                f.read(n); f.readline(); size += n
                if slow: time.sleep(0.004)
            f.readline(); self.reqs.append((time.monotonic(), size, b""))
            if step in ("429", "500", "503", "400", "401"): refuse(int(step), b"retry-after: 1\r\n" if step == "429" else b""); continue
            if step == "no answer reset": f.close(); self.reset(c); return
            if step == "no answer close": f.close(); c.close(); return
            text = lab.frame; items = self.script.pop(0) if self.script else [{"text": "ok"}]
            c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"); evs = list(lab.events(items, len(self.reqs)))
            if step.startswith("cut "):
                for ev in evs[:4]: c.sendall(text(ev))
                time.sleep(0.2)
                if step == "cut reset": f.close(); self.reset(c)
                elif step == "cut hang": self.held.append(c); time.sleep(30)
                else: f.close(); c.close()
                return
            for ev in evs: c.sendall(text(ev))
            if step == "ok then close": time.sleep(0.05); f.close(); c.close(); return
            if step == "ok then reset": time.sleep(0.05); f.close(); self.reset(c); return
    held = []

LONG = 2_500_000
CASES = {f"{s}{', large body' if big else ''}": ([s] * n, big) for s, n, big in [("early reset", 1, True), ("early close", 1, True), ("early hold", 1, True), ("early close", 1, False), ("slow body", 1, True), ("429", 1, False), ("500", 1, False), ("503", 9, False), ("400", 1, False), ("401", 1, False), ("no answer reset", 1, False), ("no answer close", 1, True),
         ("cut close", 1, False), ("cut reset", 1, False), ("cut reset", 9, False), ("proxy 407", 9, False), ("proxy 502", 9, False), ("proxy reset", 1, False), ("tls eof", 1, False), ("ok then close", 1, False), ("ok then reset", 1, False)]}

def one(l, name, plan, big):
    m = l.model; x = l.open(); m.plan = list(plan); m.asked = []; opened = m.opened
    text = l.text(LONG) if big else l.text(200); at = time.monotonic()
    def ask():
        m.script = [[{"text": "fine"}]] * 6; s = x.send("session/prompt", {"sessionId": x.sid, "prompt": [{"type": "text", "text": text}], "_meta": {"cielr": {"request": {"from": "user", "text": "x"}}}})
        while True:
            line = x.p.stdout.readline()
            if not line: return "cielR ended"
            j = json.loads(line)
            if j.get("id") == x.id: return json.dumps(j["result"] if "result" in j else j["error"].get("data", j["error"]))
    first = ask(); took = time.monotonic() - at
    if name.startswith("ok then"): time.sleep(0.5)
    m.plan = []; text = "again"; second = ask(); asked = m.asked; c = m.opened - opened
    x.end(); return json.dumps({"first": UUID.sub("<id>", first)[:300], "requests": asked, "connections": c, "then": UUID.sub("<id>", second)[:120]}), took

def cancel(l, where):
    """A cancel while a request connects, uploads or waits. How long until the turn ended, and whether the next one works."""
    m = l.model; x = l.open(); m.plan = [where]; m.script = [[{"text": "fine"}]] * 4
    x.send("session/prompt", {"sessionId": x.sid, "prompt": [{"type": "text", "text": l.text(LONG if where == "slow body" else 200)}], "_meta": {"cielr": {"request": {"from": "user", "text": "x"}}}}); time.sleep(0.4)
    at = time.monotonic(); x.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": x.sid}}).encode() + b"\n"); x.p.stdin.flush(); a, r = x.wait(); m.plan = []
    m.script = [[{"text": "fine"}]] * 4; s, _, _ = x.turn([[{"text": "ok"}]]); x.end(); return json.dumps(r), a - at

if __name__ == "__main__":
    p = argparse.ArgumentParser(); p.add_argument("folder"); p.add_argument("--times", type=int, default=4); a = p.parse_args(); sys.stdout.reconfigure(encoding="utf-8")
    lab.certs = winlab.certs; winlab.RATE = winlab.cycles_per_ms(); winlab.Model = Odd; threading.excepthook = lambda e: None
    names = sorted((f.stem for f in Path(a.folder).glob("*.exe")), key=lambda n: (n != "main", n)); seen = collections.defaultdict(collections.Counter); took = collections.defaultdict(list)
    for n in names:
        l = Lab(Path(a.folder) / f"{n}.exe", 5, name="net", pin=False)
        for name, (plan, big) in CASES.items():
            for _ in range(a.times):
                guard = threading.Timer(90, lambda: winlab.stop(l)); guard.start()
                try: r, t = one(l, name, plan, big)
                except (Exception, SystemExit) as e: r, t = f"{type(e).__name__} {e}"[:300], 0; winlab.stop(l)
                guard.cancel()
                seen[name, n][r] += 1; took[name, n].append(t)
            print(f"{time.strftime('%T')} {n} {name}: {took[name, n]}", flush=True)
        for where in "tls silent", "slow body", "cut hang":
            for _ in range(a.times):
                guard = threading.Timer(90, lambda: winlab.stop(l)); guard.start()
                try: r, t = cancel(l, where)
                except (Exception, SystemExit) as e: r, t = f"{type(e).__name__} {e}"[:300], 0; winlab.stop(l)
                guard.cancel()
                seen[f"cancel during {where}", n][r] += 1; took[f"cancel during {where}", n].append(t)
        winlab.stop(l); l.close(); print(n, "played", flush=True)
    for case in dict.fromkeys(c for c, _ in seen):
        print(f"\n{case}")
        for n in names:
            new = [k for k in seen[case, n] if k not in seen[case, "main"]]
            print(f"  {n:12} {min(took[case, n]):.2f} to {max(took[case, n]):.2f} s " + ("as main" if n != "main" and not new else "") + (" DIFFERENT" if new else ""))
            if n == "main" or new: [print(f"      {c}x {k}") for k, c in seen[case, n].items()]
