"""Plays what happens to a thread that is open for days: pauses, lost connections, full disks, cold logs, a second process, a
log that somebody else changes, a machine that sleeps, and a clock that jumps. Prints how each binary comes through.

Usage: trouble.py <scenario> main=<binary> new=<binary> [--seed N] [--minutes N] [--only CASE,...] [--out FILE] [--root DIR]
       trouble.py table <FILE>...

  pauses   threads with 1 to 10 minutes between their turns, whose server closes the kept connection in several ways.
  network  a connection that ends or goes silent at a bad moment. Needs root for the silent ones.
  cold     20 threads with logs of 5 to 30 MB that are not in the page cache: times to the whole request, and what waits meanwhile.
           Needs root, and --root on a real disk.
  hang     a disk that answers nothing for seconds while a request, a resume or an exit needs the log. Needs root and dmsetup.
  pair     2 processes with 1 thread, one compacts or writes while the other resumes.
  disk     a disk that is full and gets space again. Needs root.
  meddle   somebody else cuts, edits, moves or deletes the log.
  sleep    the process stands still for minutes (SIGSTOP), and its connection lives or dies meanwhile.
  clock    the clock jumps. Needs root, and a machine of its own.
  client   a client that reads slowly, stops reading, leaves, or writes in pieces. Play it with --socket too.
  told     what a client that reads slowly or not at all costs a turn, and whether it hears of a call before the provider.
  early    what runs of an answer that breaks off after a call.
  names    no proxy, and a provider's name with dead addresses, a network that goes away, a name that moves. Needs root.
  old      small turns on a kernel without cachestat, which level 3 reads its log with.
  answers  answers that HTTP allows and few servers give.

Each case plays the same on both binaries, each in a home of its own. A line of the output is a JSON object. `bodies` is a checksum of
all requests of a case without what differs by itself, so equal ones mean that the model got the same.
"""
import argparse, base64, collections, concurrent.futures, contextlib, ctypes, fnmatch, hashlib, json, os, random, re, select, shutil, signal, socket, ssl, statistics, struct, subprocess, sys, tempfile, threading, time, traceback
from pathlib import Path
import lab, soak
from lab import coding, small
from soak import MIB, NOW, SUMMARY, Agent, Ended, World, loud, words

ROOT = None  # where the worlds are
UUID = re.compile(rb"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
MOMENT = re.compile(rb"20\d\d-\d\d-\d\d(?:[T ]\d\d:\d\d(?::\d\d(?:\.\d+)?)?Z?)?|\d+(?:\.\d+)? ?m?s\b")
DIR = re.compile(rb"/[\w/.-]*soak-[\w]+")

class Server(soak.Model):
    """soak.Model that notes when each request began and was whole, and ends connections as `policy` says: (seconds of silence, how).
    A step of the script may also be {"on": "start" | "body", "how": how}, which ends the connection at the start of a request or
    when it is whole. `how` is fin, tls (with a goodbye), rst or drop (silence, by the firewall)."""
    def __init__(self):
        self.policy, self.log, self.connections, self.live, self.stall = None, [], 0, [], None; super().__init__()
    def linger(self, c, f):
        """Takes what still comes for a second, as nginx does, so that the answer arrives."""
        end = time.monotonic() + 1; c.settimeout(1)
        with contextlib.suppress(OSError, ValueError):
            while time.monotonic() < end and f.read1(1 << 16): pass
    def leave(self, c, how):
        if how == "rst": c.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        if how == "tls":
            with contextlib.suppress(OSError, ValueError): c.settimeout(2); c.unwrap()
        with contextlib.suppress(OSError): c.close()
    def answer(self, c):
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); head = b""; peer = c.getpeername()[1]
        while not self.direct and b"\r\n\r\n" not in head:
            d = c.recv(4096)
            if not d: return
            head += d
        if not self.direct: c.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
        self.connections += 1; n = self.connections
        c = self.ctx.wrap_socket(c, server_side=True); self.live.append((c, peer))
        while True:
            if not c.pending() and not select.select([c], [], [], self.policy[0] if self.policy else None)[0]: return self.leave(c, self.policy[1])
            f = c.makefile("rb", 0); f = __import__("io").BufferedReader(f, 1 << 16); line = f.readline()
            if not line: return
            self.live.remove((c, peer)); self.live.append((c, peer))  # The last one is that of the last request. Main opens some that it never uses.
            began = time.monotonic(); step = self.script[0] if self.script and isinstance(self.script[0], dict) else {}
            if step.get("on") == "start": self.script.pop(0); self.log.append({"began": began, "whole": None, "size": 0, "connection": n}); return self.leave(c, step["how"])
            h = {}
            while (l := f.readline().strip()): k, _, v = l.decode().partition(":"); h[k.lower()] = v.strip()
            if not line.startswith(b"POST"): c.sendall(b"HTTP/1.1 404 No\r\ncontent-length: 0\r\n\r\n"); continue
            if self.stall: self.reached.set(); self.stall.wait(400)
            if self.early: f.read(100_000); self.log.append({"began": began, "whole": None, "size": 0, "connection": n}); c.sendall(self.early); self.linger(c, f); return self.leave(c, "tls")
            if self.patience: c.settimeout(self.patience)
            try: body = self.body(f, h)
            except TimeoutError: self.log.append({"began": began, "whole": None, "size": 0, "connection": n}); return self.leave(c, "tls")
            c.settimeout(None); self.sent += len(body); now = time.monotonic()
            if b"/token" in line:
                text = json.dumps({"access_token": "t" * 900, "refresh_token": "r2", "expires_in": 90000, "scope": "chatgpt.tokens.use.direct"}).encode()
                c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: %d\r\n\r\n%s" % (len(text), text)); self.log.append({"token": True, "began": began, "whole": now, "size": len(body), "connection": n}); continue
            plain = MOMENT.sub(b"<time>", UUID.sub(b"<id>", DIR.sub(b"<dir>", body)))
            self.log.append({"began": began, "whole": now, "size": len(body), "connection": n, "sum": hashlib.sha1(plain).hexdigest(), "summary": SUMMARY in body[:20000], "body": plain if self.keep else None})
            if step.get("on") == "body": self.script.pop(0); return self.leave(c, step["how"])
            if not self.reply(c, line, body): return
    def reply(self, c, line, body):
        step = self.script[0] if self.script and SUMMARY not in body[:20000] else None
        if not isinstance(step, dict) or "shape" not in step: return super().reply(c, line, body)
        self.script.pop(0); self.reqs.append((time.monotonic(), len(body), b"")); return step["shape"](self, c, step["items"])
    keep, direct, early, patience = False, False, None, None  # `patience`: seconds without a byte of a body until it hangs up
soak.Model = Server

class Client(Agent):
    """soak.Agent that keeps what the user would see besides text, and knows its time."""
    def __init__(self, world, cmd, env, **k):
        if world.model.direct: del env["HTTPS_PROXY"]
        world.cmd, world.env = cmd, env; self.said, self.pace, self.deaf, self.mixed = collections.defaultdict(list), None, False, None
        self.seen, self.hold, self.asked = [], threading.Event(), []; self.hold.set(); super().__init__(world, cmd, env, **k)
    def lines(self):
        """The lines of stdout. `pace` gives the bytes of a read and the seconds after it, `deaf` closes stdout."""
        fd, parts = self.p.stdout.fileno(), []
        while True:
            while not self.deaf and not select.select([fd], [], [], .05)[0]: pass
            if self.deaf: return self.p.stdout.close()
            size, pause = self.pace() if self.pace else (1 << 16, 0)
            try: d = os.read(fd, size)
            except OSError: return
            if not d: return
            *ends, rest = d.split(b"\n")
            for end in ends: parts.append(end); yield b"".join(parts); parts = []
            parts.append(rest)
            if pause: time.sleep(pause)
    def read(self):
        for l in self.lines():
            self.hold.wait(); at = time.monotonic()
            try: j = json.loads(l)
            except ValueError: self.mixed = f"{len(l)} bytes: {l[:150]}"; break
            with self.news:
                if "method" not in j: self.answers[j["id"]] = j; j["at"] = at
                elif "id" in j: self.asked.append(j); os.write(2, b"cielr asks: " + l[:300])
                else:
                    self.updates += 1; u = j["params"].get("update", {}); kind = u.get("sessionUpdate")
                    if u.get("status") == "in_progress": self.started += 1
                    if kind not in ("agent_message_chunk", "agent_thought_chunk", "usage_update"): self.seen.append((at, kind, u.get("status"), u.get("title") or u.get("error") or "", u))
                    elif kind == "agent_message_chunk": self.said[j["params"]["sessionId"]].append(u.get("content", {}).get("text", "")); self.seen.append((at, kind, None, u.get("content", {}).get("text", ""), None))
                self.news.notify_all()
        with self.news: self.closed = True; self.news.notify_all()
    def play(self, script, text=None, more=(), then=None, limit=600):
        """1 turn. `then` runs while it does. Returns what the user and the server saw of it."""
        m = self.w.model; m.script = list(script); m.reached.clear(); m.go.clear(); first, seen, was = len(m.log), len(self.seen), m.connections; t = time.monotonic()
        text = text or self.w.text(250); no = self.prompt(text, more); extra = then(self, t) if then else None
        self.wait(lambda: no in self.answers, limit); r = self.answers.pop(no); m.script = []; log = [q for q in m.log[first:] if not q.get("token")]; whole = [q["whole"] for q in log if q["whole"]]
        error = r.get("error", {}); out = {"got": r["result"]["stopReason"] if "result" in r else f"error: {error.get('message', '')[:230]}", "s": r["at"] - t, "requests": len(log), "opened": m.connections - was}
        if whole: out["request_ms"] = (whole[0] - t) * 1e3
        if (n := [str(s[3])[:160] for s in self.seen[seen:] if s[1] == "notice"]): out["notices"] = n
        return {**out, "kb": max((q["size"] for q in log), default=0) // 1000, **(extra or {})}
soak.Agent = Client
threading.excepthook = lambda a, usual=threading.excepthook: None if a.thread and "(accept)" in a.thread.name else usual(a)  # A server that was closed.

class Place(World):
    def __init__(self, label, binary, a, root=None):
        super().__init__(label, binary, a, root or ROOT); p = self.home / "auth.json"; j = json.loads(p.read_text()); j["chatgpt"]["registrations"][0]["tokens"]["refresh_token"] = "r1"; p.write_text(json.dumps(j))
    def logs(self): return sorted((self.home / "sessions").glob("*.jsonl"), key=lambda p: p.stat().st_mtime)
    def sums(self, since=0): return hashlib.sha1("".join(q["sum"] for q in self.model.log[since:] if "sum" in q).encode()).hexdigest()[:10]

def say(**line): soak.say(**line)
def grow(x, turns=6):
    """A history of some 100 KB."""
    for i in range(turns): x.turn([[x.w.read(), x.w.read()], [{"text": x.w.text(300)}]])

def until(true, limit):
    """Seconds until it is true, at most `limit`."""
    t = time.monotonic()
    while not true() and time.monotonic() - t < limit: time.sleep(.002)
    return time.monotonic() - t

def kept(m, first):
    """Whether the first request since `first` has all that the one before it had, which was in memory then and comes from the log now."""
    was, now = (json.loads(q["body"])["input"] for q in (m.log[first - 1], m.log[first])); return "all" if now[:len(was)] == was else f"differs at {next((i for i, (x, y) in enumerate(zip(was, now)) if x != y), len(now))} of {len(was)}, {len(now)} now"

def cases(a, table):
    """Plays each case on each binary. A case gets a fresh world and a function that notes a line."""
    names = [n for n in table if any(fnmatch.fnmatch(n, p) for p in a.only)]
    def one(name, label, binary):
        w = Place(label, binary, a); notes = []
        def note(at, **line): notes.append({"at": at, "case": name, "label": label, **line})
        try: table[name](w, note)
        except Exception as e: note("broke", why=f"{type(e).__name__}: {e} {traceback.format_exc().splitlines()[-3].strip()}"[:500])
        finally:
            for x in getattr(w, "running", []):
                if x.p.poll() is None: x.p.kill()
            w.end()
        return notes
    with concurrent.futures.ThreadPoolExecutor(a.jobs) as pool:
        for notes in pool.map(lambda j: one(*j), [(n, l, b) for n in names for l, b in a.binaries]):
            for n in notes: say(**n)

def begin(w, turns=6, **more):
    x = w.start(**more); w.running = [*getattr(w, "running", []), x]; x.new(); grow(x, turns); return x
def again(w, sid):
    x = w.start(); w.running = [*getattr(w, "running", []), x]; r = x.answer(x.ask("session/resume", {"sessionId": sid, "cwd": x.cwd(), "mcpServers": []})); x.sid = sid
    if "result" in r: x.full()
    return x, "resumed" if "result" in r else f"error: {r['error'].get('message', '')[:230]}"

# ------------------------------------------------------------------------------------------------- pauses

def woken(x): return int(re.search(r"^voluntary_ctxt_switches:\s+(\d+)", Path(f"/proc/{x.pid}/task/{x.pid}/status").read_text(), re.M)[1])
def pauses(a):
    plans = [(5, "fin"), (60, "fin"), (60, "tls"), (75, "rst"), (350, "tls"), (600, "fin"), None, (55, "tls")]
    end = time.monotonic() + a.minutes * 60
    def life(n, label, binary):
        w = Place(label, binary, argparse.Namespace(**{**vars(a), "seed": f"{a.seed}-{n}"})); x = begin(w, 15); w.model.policy = plans[n]; rng = random.Random(f"{a.seed} {n}"); turn = 0
        while True:
            pause = min(600, rng.choice([60, 61, 75, 90, 120, 180, 300, 420, 600]) + rng.random() * 3)
            if time.monotonic() + pause > end: break
            c, v = x.cpu(), woken(x); time.sleep(pause); idle = {"idle_cpu": (x.cpu() - c) / pause * 60, "idle_switches": (woken(x) - v) / pause * 60, **x.left(), **x.mem(False)}; turn += 1; c = x.cpu()
            got = x.play(small(w) if turn % 4 else coding(w)); say(at="turn", label=label, plan=str(plans[n]), pause=pause, turn=turn, cpu=x.cpu() - c, **got, **idle)
        say(at="end", label=label, plan=str(plans[n]), turns=turn, connections=w.model.connections, bodies=w.sums(), code=x.end(), **{}); w.end()
    ts = [threading.Thread(target=life, args=(n, l, b)) for n in range(len(plans)) for l, b in a.binaries]; [t.start() for t in ts]; [t.join() for t in ts]

# ------------------------------------------------------------------------------------------------- network

def ip(*a): subprocess.run(["ip", *a], check=True)
def alone():
    """Goes on in a network and mounts of its own, so that no rule of the firewall can stay behind on the machine."""
    if os.environ.get("ALONE"): return ip("link", "set", "lo", "up")
    os.environ["ALONE"] = "1"; os.execvp("unshare", ["unshare", "-m", "-n", sys.executable, *sys.argv])
def firewall(peer, on):
    """Loses all packets of the client's port `peer`, in both directions."""
    for chain in ("INPUT", "OUTPUT"): subprocess.run(["iptables", "-w", "-I" if on else "-D", chain, "-p", "tcp", "-m", "multiport", "--ports", str(peer), "-j", "DROP"], check=True)
def drop(w, on=True, only=None):
    for c, peer in w.model.live[-1:] if only is None else only: firewall(peer, on)
    return w.model.live[-1:]

def network_cases():
    t = {}
    def at_use(how, on, times=1):
        def case(w, note):
            x = begin(w)
            for i in range(3): time.sleep(1.2); note("turn", **x.play([{"on": on, "how": how}] * times + small(w))); note("after", **x.play(small(w)))
            note("sums", bodies=w.sums())
        return case
    for how in ("fin", "tls", "rst"):
        t[f"ends at the first bytes, {how}"] = at_use(how, "start"); t[f"ends when the request is whole, {how}"] = at_use(how, "body")
        t[f"ends 4 times at the first bytes, {how}"] = at_use(how, "start", 4)
    def closed_now(how):  # the server closes at the very moment that the user sends
        def case(w, note):
            x = begin(w); lost = []
            for i in range(60):
                time.sleep(.05); c, _ = w.model.live[-1]; sock = socket.socket(fileno=os.dup(c.fileno())); late = w.rng.random() * .004
                def close():
                    time.sleep(late)
                    with contextlib.suppress(OSError):
                        if how == "rst": sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
                        sock.shutdown(socket.SHUT_RDWR)
                    sock.close()
                k = threading.Thread(target=close); k.start(); got = x.play([[{"text": "Yes."}]]); k.join(); lost.append(got)
            ms = sorted(g["s"] * 1e3 for g in lost); note("60 races", ended=sum(g["got"] == "end_turn" for g in lost), median_ms=ms[30], worst_ms=ms[-1], over_1_s=sum(m > 1000 for m in ms), requests=sum(g["requests"] for g in lost), notices=sum(len(g.get("notices", [])) for g in lost), other=[g["got"] for g in lost if g["got"] != "end_turn"][:2])
        return case
    t["closed while the user sends, fin"] = closed_now("fin")
    def silent(when):
        def case(w, note):
            x = begin(w); m = w.model
            if when == "before": gone = drop(w); got = x.play(small(w)); note("turn", **got); drop(w, False, gone)
            elif when == "answer":
                gone = []
                def then(x, t): m.reached.wait(20); gone.extend(drop(w)); m.go.set()
                got = x.play([{"items": [{"text": w.text(3000)}], "wait": 40}, *small(w)], then=then); note("turn", **got); drop(w, False, gone)
            else:
                m.stall = threading.Event(); gone = []
                def then(x, t): m.reached.wait(20); gone.extend(drop(w)); m.stall.set(); m.stall = None
                got = x.play(small(w), words(w, 6_000_000), then=then); note("turn", **got); drop(w, False, gone)
            note("after", **x.play(small(w)))
        return case
    t["silent before the request"] = silent("before"); t["silent in the answer"] = silent("answer"); t["silent in the request"] = silent("request")
    def cancel_stalled(w, note):  # the server takes no more bytes
        x = begin(w); m = w.model
        for size in (100_000, 8_000_000):
            m.stall = threading.Event(); stall = m.stall; at = []
            def then(x, t): m.reached.wait(20); time.sleep(.3); at.append(time.monotonic()); x.cancel()
            got = x.play(small(w), words(w, size), then=then); note(f"cancel at {size} bytes", cancel_ms=(time.monotonic() - at[0]) * 1e3, **got); m.stall = None; stall.set(); note("after", **x.play(small(w)))
    t["a server that takes no more, and a cancel"] = cancel_stalled
    return t
def network(a): alone(); cases(a, network_cases())

# ------------------------------------------------------------------------------------------------- cold

def evict(*paths):
    for p in paths:
        fd = os.open(p, os.O_RDONLY); os.fsync(fd); os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED); os.close(fd)
def build(a, sizes):
    """A home with 1 log for each size in MB, made by the first binary."""
    a.scenario = "life"; w = Place("build", a.binaries[0][1], a); x = w.start(); made = []
    for mb in sizes:
        x.new()
        while (p := w.home / f"sessions/{x.sid}.jsonl").stat().st_size < mb * 1e6: x.turn([[soak.big(w)] * 6, [soak.big(w)] * 6, [{"text": w.text(400)}]])
        for i in range(random.Random(mb).randrange(1, 4)): x.turn([[soak.big(w)] * 5, [{"text": w.text(300)}]], more=[w.image(900_000)] if i == 1 else ())
        for i in range(30):  # a context as large as they get before a compaction
            if w.model.log[-1]["size"] > 700_000: break
            x.turn([[soak.big(w)] * 2, [{"text": w.text(300)}]])
        made.append(x.sid); x.close(x.sid)
    x.end(); return w, made
def cold(a):
    sizes = a.sizes; group = Path("/sys/fs/cgroup/trouble"); top = Path("/sys/fs/cgroup/cgroup.subtree_control")
    for need in ("memory", "io"):
        if need not in top.read_text(): top.write_text("+" + need)
    made, sids = build(a, sizes); device = os.stat(ROOT).st_dev; disk = Path(f"/sys/dev/block/{os.major(device)}:{os.minor(device)}").resolve()
    if (disk / "partition").exists(): disk = disk.parent
    number = (disk / "dev").read_text().strip(); say(at="logs", label="main", mb=sum(p.stat().st_size for p in made.logs()) / 1e6, disk=disk.name)
    for name, limit, slow, dropped in [("cached", 0, 0, False), ("cold", 0, 0, True), ("cold, slow disk", 0, 1, True), ("limit 100 MiB", 100, 0, False), ("limit 50 MiB", 50, 0, False), ("limit 50 MiB, slow disk", 50, 1, False)]:
        if not any(fnmatch.fnmatch(name, p) for p in a.only): continue
        for label, binary in a.binaries:
            group.mkdir(); (group / "memory.max").write_text(str(limit * MIB) if limit else "max"); (group / "memory.swap.max").write_text("0") if (group / "memory.swap.max").exists() else None
            (group / "io.max").write_text(f"{number} rbps={20 * 10**6} riops=300" if slow else f"{number} rbps=max riops=max")
            def enter(): (group / "cgroup.procs").write_text("0")
            io = lambda: int(m[1]) if (m := re.search(rf"^{number} rbytes=(\d+)", (group / "io.stat").read_text(), re.M)) else 0
            ws, xs, rows, notes, dead = [], [], [], collections.Counter(), []; lock = threading.Lock(); resumed = []
            for sid in sids:
                w = Place(label, binary, a); shutil.rmtree(w.home / "sessions", ignore_errors=True); shutil.copytree(made.home / "sessions", w.home / "sessions", ignore=lambda d, names: [n for n in names if d.endswith("sessions") and not n.startswith(sid)]); evict(*w.logs())
                try: x = w.start(before=enter); w.sid = sid; t = time.monotonic(); x.resume(sid); resumed.append((time.monotonic() - t) * 1e3); xs.append(x)
                except Ended as e: dead.append(f"resume: {e}")
                ws.append(w)
            left = [a.turns]; free = list(xs); before = io(); t0 = time.monotonic()
            def work(no):
                rng = random.Random(f"{a.seed} {no}")
                while True:
                    with lock:
                        if left[0] <= 0 or not free or time.monotonic() - t0 > 240: return
                        left[0] -= 1; n = left[0]; x = free.pop(rng.randrange(len(free)))
                    try:
                        if dropped: evict(*x.w.logs())
                        got = x.play([[x.w.read()], [{"text": x.w.text(200)}]]); rows.append(got)
                        if got["got"] != "end_turn": dead.append(got["got"])
                        notes["requests over 2"] += max(0, got["requests"] - 2)
                        with lock: free.append(x)
                    except (Ended, OSError) as e: dead.append(str(e)[:200])
            ts = [threading.Thread(target=work, args=(n,)) for n in range(6 if limit else 1)]; [t.start() for t in ts]; [t.join() for t in ts]; ms = sorted(r["request_ms"] for r in rows if "request_ms" in r); took = time.monotonic() - t0
            stat = (group / "memory.stat").read_text(); out = {"resume_ms": statistics.median(resumed) if resumed else 0, "resume_worst": max(resumed, default=0), "turns": len(rows), "request_ms": statistics.median(ms), "p95": ms[len(ms) * 95 // 100], "worst": ms[-1], "kb": statistics.median(r["kb"] for r in rows), "turn_s": statistics.median(r["s"] for r in rows), "took_s": took, "read_mb_per_turn": (io() - before) / 1e6 / max(1, len(rows)), "extra_requests": notes["requests over 2"], "oom": int(re.search(r"^oom_kill (\d+)", (group / "memory.events").read_text(), re.M)[1]), "bad": len(dead), "why": dead[:3], "anon": int(re.search(r"^anon (\d+)", stat, re.M)[1]) / MIB}
            say(at=name, label=label, **out)
            # What else waits while a request reads a cold log.
            waits = collections.defaultdict(list)
            for x in [x for x in xs if x.p.poll() is None][-6:]:
                try:
                    first = x.sid; second = x.new(); x.sid = first
                    for i in range(3):
                        evict(*x.w.logs()); m = x.w.model; m.script = []; t = time.monotonic(); no = x.prompt("One.")
                        x.answer(x.ask("session/set_config_option", {"sessionId": second, "configId": "mode", "value": "full"})); waits["a setting of another thread"].append(time.monotonic() - t)
                        t = time.monotonic(); s = x.ask("session/new", {"cwd": x.cwd(), "mcpServers": []}); third = x.answer(s); waits["a new thread"].append(time.monotonic() - t); x.answer(no); x.close(third["result"]["sessionId"])
                        evict(*x.w.logs()); base = len(m.log); no = x.prompt("Two."); t = time.monotonic(); x.sid = second; other = x.prompt("Three."); x.answer(other); waits["a turn of another thread"].append(time.monotonic() - t); x.sid = first; x.answer(no)
                        evict(*x.w.logs()); no = x.prompt("Four."); time.sleep(.004); t = time.monotonic(); x.cancel(); x.answer(no); waits["a cancel"].append(time.monotonic() - t)
                except Ended as e: waits["ended"].append(0)
            for what, s in waits.items(): say(at=f"{name}: {what}", label=label, ms=statistics.median(s) * 1e3, worst=max(s) * 1e3, n=len(s))
            for x in xs:
                try: x.end()
                except (OSError, subprocess.TimeoutExpired): x.p.kill(); x.p.wait()
            for w in ws: w.end()
            for _ in range(100):
                if not (group / "cgroup.procs").read_text(): break
                time.sleep(.1)
            group.rmdir()
    made.end()

# ------------------------------------------------------------------------------------------------- hang

def mapper(what): subprocess.run(["dmsetup", what, *(["--noflush", "--nolockfs"] if what == "suspend" else []), "soak-hang"], check=True)
def hang_cases():
    t = {}
    def large(w):
        x = begin(w, 2)
        for i in range(6): x.turn([[soak.big(w)] * 4, [{"text": w.text(300)}]])
        first = x.sid; second = x.new(); x.play(small(w)); x.sid = first; return x, first, second, w.home / f"sessions/{first}.jsonl"
    def hold(log, seconds): evict(log); mapper("suspend"); k = threading.Timer(seconds, mapper, ("resume",)); k.start(); return k
    def hangs(seconds, when, patience=None):
        def case(w, note):
            x, first, second, log = large(w); m = w.model; m.patience = patience; k = []; base = len(m.log)
            def others(x, t):  # what the other thread of the process feels
                time.sleep(.3); no = x.ask("session/set_config_option", {"sessionId": second, "configId": "mode", "value": "full"}); out = {"other_setting_ms": until(lambda: no in x.answers, seconds + 20) * 1e3}
                x.sid = second; no = x.prompt("Look."); out["other_turn_ms"] = until(lambda: no in x.answers, seconds + 20) * 1e3; x.sid = first; return out
            def cancels(x, t): time.sleep(.5); at.append(time.monotonic()); x.cancel()
            def tool(x, t): x.wait(lambda: any(s[1].startswith("tool_call") and s[2] == "in_progress" for s in x.seen[-6:]), 20); k.append(hold(log, seconds))
            at = []
            if when == "request": k.append(hold(log, seconds)); note("turn", **x.play([], "Go on.", then=others))
            elif when == "cancel": k.append(hold(log, seconds)); got = x.play([], "Go on.", then=cancels); note("turn", cancel_ms=(time.monotonic() - at[0]) * 1e3, **got)
            elif when == "tool": note("turn", **x.play([[w.bash("sleep 1")], [{"text": "Yes."}]], then=tool))
            elif when == "resume":
                x.close(first); k.append(hold(log, seconds)); s = time.monotonic(); no = x.ask("session/resume", {"sessionId": first, "cwd": x.cwd(), "mcpServers": []}); out = others(x, s); r = x.answer(no); note("resumed", resume_ms=(time.monotonic() - s) * 1e3, got="result" in r, **out); x.full()
            else:
                k.append(hold(log, seconds)); x.prompt("Go on."); time.sleep(.5); s = time.monotonic(); x.p.stdin.close(); code = x.p.wait(seconds + 60); note("exit", exit_ms=(time.monotonic() - s) * 1e3, code=code); k[0].join(); x, got = again(w, first); note("resumed", got=got)
            k[0].join(); note("after", **x.play(small(w))); note("later", **x.play(small(w)), **x.left())
        return case
    for when in ("request", "cancel", "tool", "resume", "exit"):
        for s in (2, 40): t[f"{when}, {s} s"] = hangs(s, when)
    t["request, 2 s, a provider that waits 1 s"] = hangs(2, "request", 1); t["request, 40 s, a provider that waits 15 s"] = hangs(40, "request", 15); t["tool, 40 s, a provider that waits 15 s"] = hangs(40, "tool", 15)
    def anywhere(w, note):
        x, first, second, log = large(w); rows = []
        for i in range(40):
            evict(log); late = w.rng.random() * .06; k = []
            def then(x, t): time.sleep(late); mapper("suspend"); k.append(threading.Timer(.4, mapper, ("resume",))); k[0].start()
            rows.append(x.play([], "Go on.", then=then)); k[0].join()
        ms = sorted(r["s"] * 1e3 for r in rows); note("40 turns", got=sorted({r["got"] for r in rows}), median_ms=ms[20], worst_ms=ms[-1], requests=sum(r["requests"] for r in rows), opened=sum(r["opened"] for r in rows), notices=sum(len(r.get("notices", [])) for r in rows)); note("sums", bodies=w.sums())
    t["0.4 s at any moment"] = anywhere
    return t
def hang(a):
    global ROOT
    image, mount = Path(ROOT) / "hang.img", Path(ROOT) / "hang"; mount.mkdir(); run = lambda *c: subprocess.run(c, check=True, capture_output=True, text=True).stdout.strip()
    run("truncate", "-s", "2G", str(image)); loop = run("losetup", "-f", "--show", str(image)); run("dmsetup", "create", "soak-hang", "--table", f"0 {run('blockdev', '--getsz', loop)} linear {loop} 0")
    try: run("mkfs.ext4", "-q", "-E", "lazy_itable_init=0,lazy_journal_init=0", "/dev/mapper/soak-hang"); run("mount", "/dev/mapper/soak-hang", str(mount)); ROOT = mount; a.jobs = 1; cases(a, hang_cases())
    finally: mapper("resume"); subprocess.run(["umount", "-l", str(mount)]); subprocess.run(["dmsetup", "remove", "--deferred", "soak-hang"]); subprocess.run(["losetup", "-d", loop]); image.unlink()

# ------------------------------------------------------------------------------------------------- pair

def second(w):
    """Another process on the same home, with a server of its own."""
    y = object.__new__(Place); y.__dict__.update(w.__dict__); y.model = Server(); y.rng = random.Random(77); y.running = []; return y
def pair_cases():
    t = {}
    def busy(w, note):
        x = begin(w); v = second(w); y, r = again(v, x.sid); note("2nd resumes", got=r); note("2nd prompts", **y.play(small(v))); note("1st goes on", **x.play(small(w))); x.close(x.sid); note("2nd prompts after a close", **y.play(small(v))); note("1st resumes", got=(x.resume(x.sid), "ok")[1]); note("1st prompts", **x.play(small(w)))
        y.close(y.sid); note("1st after the 2nd closed", **x.play(small(w))); note("sums", bodies=w.sums() + v.sums())
    t["busy"] = busy
    def compacts(gate):
        def case(w, note):
            x = begin(w, 25); v = second(w); m = w.model; bad, waits = collections.Counter(), []
            for i in range(12):
                m.reached.clear(); m.go.clear(); m.script = []; stop = threading.Event(); got = []
                def other():
                    y = v.start(); v.running.append(y)
                    while not stop.is_set():
                        s = time.monotonic(); r = y.answer(y.ask("session/resume", {"sessionId": x.sid, "cwd": y.cwd(), "mcpServers": []})); waits.append((time.monotonic() - s) * 1e3); bad["resumed" if "result" in r else r["error"]["message"][:200]] += 1; y.close(x.sid) if "result" in r else None
                    y.end()
                k = threading.Thread(target=other); k.start(); r = x.play([], "/compact"); bad[f"compact {r['got']}"] += 1; r = x.play([[soak.big(w)] * 4, [{"text": "Yes."}]]); bad[f"turn {r['got']}"] += 1; stop.set(); k.join()
            note("12 rounds", resume_ms=statistics.median(waits), resume_worst=max(waits), **{re.sub(r"\W+", " ", k)[:150]: n for k, n in bad.items() if k != "resumed"}, resumes_failed=sum(n for k, n in bad.items() if not k.startswith(("resumed", "compact", "turn"))))
            x.close(x.sid); y, r = again(v, x.sid); first = len(v.model.log); note("2nd goes on", resumed=r, **y.play(small(v))); note("sums", bodies=w.sums(), then=v.sums(first))
        return case
    t["one compacts, the other resumes"] = compacts(0)
    def before_first(w, note):  # A resumed and has not prompted, B adds a compaction and turns, then A prompts
        x = begin(w, 12); sid = x.sid; x.end(); a, r = again(w, sid); v = second(w); b, r2 = again(v, sid); note("both resumed", got=f"{r}, {r2}"); note("2nd compacts", **b.play([], "/compact")); note("2nd turn", **b.play(small(v))); note("1st while the 2nd has it", **a.play(small(w)))
        b.close(sid); first = len(w.model.log); note("1st after a close", **a.play(small(w))); note("1st again", **a.play(small(w))); note("sums", bodies=w.sums(first))
    t["the other compacted before my first prompt"] = before_first
    def crash(w, note):  # the one that has the thread is killed in a turn
        x = begin(w); v = second(w); y, r = again(v, x.sid); k = {}
        def then(x, t): w.model.reached.wait(20); x.p.kill()
        try: x.play([[w.read(), w.bash()], {"items": [{"text": w.text(900)}], "wait": 60}], then=then)
        except Ended: pass
        note("2nd after a crash of the 1st", resumed=r, **y.play(small(v))); note("sums", bodies=v.sums())
    t["the other crashes"] = crash
    def fork(w, note):  # forks while a turn runs
        x = begin(w, 10); v = second(w); bad = collections.Counter(); y = v.start(); v.running.append(y)
        for i in range(15):
            m = w.model; m.reached.clear(); m.go.clear(); m.script = [[w.read()], {"items": [{"text": w.text(600)}], "wait": 30}]; no = x.prompt("Go."); m.reached.wait(20)
            r = y.answer(y.ask("session/fork", {"sessionId": x.sid, "cwd": y.cwd(), "mcpServers": []})); bad["forked" if "result" in r else r["error"]["message"][:200]] += 1; m.go.set(); x.answer(no)
            if "result" in r: y.sid = r["result"]["sessionId"]; y.full(); bad[y.play(small(v))["got"]] += 1; y.close(y.sid)
        note("15 forks", got=dict(bad)); note("sums", bodies=v.sums())
    t["the other forks it in a turn"] = fork
    return t
def pair(a): cases(a, pair_cases())

# ------------------------------------------------------------------------------------------------- disk

def disk(a):
    global ROOT
    def full(leave, kind):
        def case(w, note):
            w.model.keep = True; x = begin(w, 4); fill = Path(w.home / "filler"); m = w.model; free = lambda: os.statvfs(w.home).f_bavail * 4096
            with open(fill, "wb") as f:
                with contextlib.suppress(OSError):
                    while free() > leave: f.write(b"x" * min(1 << 20, max(4096, free() - leave))); f.flush(); os.fsync(f.fileno())
            act = {"turn": lambda: x.play(small(w)), "large": lambda: x.play([[soak.big(w)] * 6, [{"text": w.text(400)}]]), "image": lambda: x.play(small(w), more=[w.image(400_000)]), "compact": lambda: x.play([], "/compact"), "coding": lambda: x.play(coding(w))}[kind]
            for i in range(4): note(f"full {i + 1}", **act())
            note("free", kib=free() // 1024); fill.unlink(); os.sync(); first = len(m.log); note("space again", **x.play(small(w))); note("space again 2", **x.play(small(w))); note("sums", after=w.sums(first)); sid = x.sid; note("exit", code=x.end())
            y, r = again(w, sid); first = len(m.log); note("new process", resumed=r, **(y.play(small(w)) if r == "resumed" else {})); note("sums 2", history=kept(m, first), after=w.sums(first), messages=len(re.findall(rb'"type":"(?:message|function_call|function_call_output)"', (w.logs()[-1]).read_bytes())))
        return case
    table = {f"{kind}, {leave // 1024} KiB left": full(leave, kind) for kind in ("turn", "large", "image", "compact", "coding") for leave in (0, 8 << 10, 60 << 10, 400 << 10)}; names = [n for n in table if any(fnmatch.fnmatch(n, p) for p in a.only)]; base = Path(tempfile.mkdtemp(prefix="full-", dir=ROOT)); keep = ROOT
    for n, name in enumerate(names):
        for label, binary in a.binaries:
            image, on = base / f"{n}{label}.img", base / f"{n}{label}"; on.mkdir(); subprocess.run(["truncate", "-s", "40M", image], check=True); subprocess.run(["mkfs.ext4", "-q", "-m", "0", image], check=True); subprocess.run(["mount", "-o", "loop", image, on], check=True); ROOT = on
            try: cases(argparse.Namespace(**{**vars(a), "binaries": [(label, binary)], "only": [name]}), table)
            finally: subprocess.run(["umount", "-l", on]); image.unlink()
    ROOT = keep; shutil.rmtree(base, ignore_errors=True)

# ------------------------------------------------------------------------------------------------- meddle

def meddle_cases():
    def item(data): return data.rindex(b'"output":"') + 30  # inside the last tool result
    def replace(p, data): q = p.with_suffix(".tmp"); q.write_bytes(data); q.chmod(0o600); q.rename(p)
    def lines(p): return p.read_bytes().splitlines(True)
    def line_of(p):  # a whole line as another cielR would add it
        last = json.loads(lines(p)[-1]); key = "seq" if "seq" in last else next(k for k, v in last.items() if isinstance(v, int)); last[key] += 1; return json.dumps(last, separators=(",", ":")).encode() + b"\n"
    def inplace(p, at, data):
        with open(p, "r+b") as f: f.seek(at); f.write(data)
    acts = {
        "nothing": lambda p: None,
        "rotated: moved, and an empty file in its place": lambda p: (p.rename(p.with_suffix(".jsonl.1")), p.touch(0o600)),
        "rotated: copied and cut to 0": lambda p: (shutil.copy2(p, p.with_suffix(".jsonl.1")), os.truncate(p, 0)),
        "moved away": lambda p: p.rename(p.with_suffix(".bak")),
        "deleted": lambda p: p.unlink(),
        "cut in half": lambda p: os.truncate(p, p.stat().st_size // 2),
        "last line cut": lambda p: os.truncate(p, p.stat().st_size - 20),
        "edited in place, same length": lambda p: inplace(p, item(p.read_bytes()), b"EDITED"),
        "edited by an editor, same text": lambda p: replace(p, p.read_bytes()),
        "edited by an editor, longer": lambda p: replace(p, (d := p.read_bytes())[:item(d)] + b"EDITED BY HAND" + d[item(d):]),
        "edited in place, longer": lambda p: (d := p.read_bytes(), p.write_bytes(d[:item(d)] + b"EDITED BY HAND" + d[item(d):])),
        "a stray line at its end": lambda p: p.open("ab").write(b"hello\n"),
        "text without a line end at its end": lambda p: p.open("ab").write(b"hello"),
        "touched": lambda p: os.utime(p),
        "restored from a copy": lambda p: (shutil.copy2(p, "/dev/shm/" + p.name), shutil.copy2("/dev/shm/" + p.name, p), os.unlink("/dev/shm/" + p.name)),
        "not readable for a while": lambda p: p.chmod(0),
        "image files deleted": lambda p: [shutil.rmtree(d) for d in p.parent.glob(p.stem + "*") if d.is_dir()],
    }
    def used(act):
        def case(w, note):
            x = begin(w); x.turn(small(w), more=[w.image(90_000)]); sid = x.sid; p = w.home / f"sessions/{sid}.jsonl"; first = len(w.model.log); act(p)
            for i in range(3): note(f"prompt {i + 1}", **x.play(small(w)))
            note("compact", **x.play([], "/compact")); note("prompt 4", **x.play(small(w))); note("sums", bodies=w.sums(first)); first = len(w.model.log)
            r = x.answer(x.ask("session/resume", {"sessionId": sid, "cwd": x.cwd(), "mcpServers": []})); note("resume in it", got="ok" if "result" in r else f"error: {r['error'].get('message', '')[:230]}")
            if "result" in r: x.full(); note("after it", **x.play(small(w)))
            x.end(); y, r = again(w, sid); note("new process", resumed=r, **(y.play(small(w)) if r == "resumed" else {})); note("sums 2", bodies=w.sums(first))
        return case
    def fresh(act):
        def case(w, note):
            x = begin(w); x.turn(small(w), more=[w.image(90_000)]); sid = x.sid; x.end(); y, r = again(w, sid); act(w.home / f"sessions/{sid}.jsonl"); first = len(w.model.log); note("resumed", got=r)
            for i in range(2): note(f"prompt {i + 1}", **y.play(small(w)))
            note("sums", bodies=w.sums(first))
        return case
    def resumed(x, sid):
        r = x.answer(x.ask("session/resume", {"sessionId": sid, "cwd": x.cwd(), "mcpServers": []})); return "ok" if "result" in r else f"error: {r['error'].get('message', '')[:230]}"
    def has(w, texts):  # which of the user's texts the newest request still has
        body = w.model.log[-1]["body"]; return "all" if all(t.encode() in body for t in texts) else "lacks " + ", ".join(str(n + 1) for n, t in enumerate(texts) if t.encode() not in body)
    def rounds(saves, compact=False):
        """Saves, prompts and resumes by turns. `saves` has for each round how many prompts go between the save and the resume."""
        def case(w, note):
            w.model.keep = True; x = begin(w); sid = x.sid; p = w.home / f"sessions/{sid}.jsonl"; said = []
            def ask(at): said.append(f"This is note {len(said) + 1} of mine, which stays."); got = x.play(small(w), said[-1]); note(at, got=got["got"], history=has(w, said))
            ask("before")
            for i, count in enumerate(saves):
                replace(p, p.read_bytes())
                for n in range(count): ask(f"{i + 1}. save, prompt {n + 1}")
                if compact and i == 0: note("compact", **x.play([], "/compact")); said.clear(); ask("after the compaction")
                note(f"{i + 1}. resume", got=resumed(x, sid)); x.full(); ask(f"after the {i + 1}. resume")
            x.end(); y, r = again(w, sid); said.append("The last one."); got = y.play(small(w), said[-1]); note("new process", resumed=r, got=got["got"], history=has(w, said)); first = y.play(small(w)); note("new process, again", got=first["got"])
        return case
    def copy_back(w, note):  # a backup from before the last 2 turns takes the log's place
        w.model.keep = True; x = begin(w); sid = x.sid; p = w.home / f"sessions/{sid}.jsonl"; old = p.read_bytes(); said = []
        for n in range(2): said.append(f"This is note {n + 1} of mine, which stays."); x.play(small(w), said[-1])
        replace(p, old); note("resume", got=resumed(x, sid)); x.full(); note("prompt", got=x.play(small(w))["got"], history=has(w, said)); x.close(sid); note("resume after a close", got=resumed(x, sid)); x.full(); note("prompt after it", got=x.play(small(w))["got"], history=has(w, said))
    def other_process(w, note):  # after the save, another process goes on in the new file
        w.model.keep = True; x = begin(w); sid = x.sid; p = w.home / f"sessions/{sid}.jsonl"; said = ["This is note 1 of mine, which stays.", "This is note 2 of mine, which stays."]; replace(p, p.read_bytes()); x.play(small(w), said[0]); v = second(w); v.model.keep = True; y, r = again(v, sid); note("2nd resumes", got=r)
        if r == "resumed": note("2nd prompts", got=y.play(small(v), said[1])["got"]); note("1st resumes", got=resumed(x, sid)); note("1st prompts", got=x.play(small(w))["got"], history=has(w, said))
    more = {"saved, then a resume at once": rounds([0]), "saved, 1 prompt, resume": rounds([1]), "saved, 3 prompts, resume, 3 times": rounds([3, 3, 3]), "saved, resume and prompts by turns": rounds([0, 2, 0, 1]), "saved, 2 prompts, a compaction, resume": rounds([2, 1], True), "a backup takes its place, resume": copy_back, "saved, another process goes on": other_process}
    return {**{f"in use, {n}": f for n, f in more.items()}, **{f"in use, {n}": used(f) for n, f in acts.items()}, **{f"resumed, {n}": fresh(f) for n, f in acts.items()}}
def meddle(a): cases(a, meddle_cases())

# ------------------------------------------------------------------------------------------------- sleep and clock

def stopped(seconds, when, line="lives"):
    """Stops the process with its commands at a moment of a turn. Its connection `lives`, is `closed` by the server meanwhile, or is
    `gone` without a word, as after a night behind a router."""
    def case(w, note):
        x = begin(w); m = w.model; t0 = [0]
        def nap(x):
            ids = [x.pid, *(int(p) for t in Path(f"/proc/{x.pid}/task").iterdir() for p in (t / "children").read_text().split())]
            for i in ids: os.kill(i, signal.SIGSTOP)
            lost = m.live[-1:]
            if line == "gone": drop(w)
            if when in ("answer", "waiting"): m.go.set()
            if line == "closed": time.sleep(1); [m.leave(socket.socket(fileno=os.dup(c.fileno())), "rst") or c.shutdown(socket.SHUT_RDWR) for c, _ in lost]
            time.sleep(seconds); [os.kill(i, signal.SIGCONT) for i in ids]; t0[0] = time.monotonic(); return lost
        lost = []
        def then(x, t):
            if when == "request": m.reached.wait(20); s = m.stall; lost.extend(nap(x)); m.stall = None; s.set()
            elif when == "tool": seen = x.started; x.wait(lambda: any(s[1].startswith("tool_call") and s[2] == "in_progress" for s in x.seen[-6:]), 20); time.sleep(.5); lost.extend(nap(x))
            else: m.reached.wait(20); time.sleep(.2); lost.extend(nap(x))
        if when == "idle": lost = nap(x); got = x.play(small(w))
        elif when == "request": m.stall = threading.Event(); got = x.play(small(w), words(w, 6_000_000), then=then)
        elif when == "tool": got = x.play([[w.bash("sleep 3; echo done")], [{"text": "Yes."}]], then=then)
        else: got = x.play([{"items": [{"text": w.text(3000)}], "wait": {"waiting": 0, "answer": 40}[when]}, *small(w)], then=then)
        end = time.monotonic(); note("turn", woke_s=end - t0[0], **got)
        if line == "gone": [firewall(p, False) for _, p in lost]
        note("after", **x.play(small(w))); note("left", **x.left())
    return case
def sleep(a): alone(); a.jobs = 12; cases(a, {f"{when}, {s} s, the connection {line}": stopped(s, when, line) for s in (20, 150, 330) for when in ("idle", "request", "waiting", "answer", "tool") for line in ("lives", "closed", "gone")})

def clock(a):
    """The jump is the whole machine's, so all cases of a jump run at once and 1 jump follows the other."""
    def jump(h): subprocess.run(["date", "-s", f"@{time.time() + h * 3600:.3f}"], check=True, stdout=subprocess.DEVNULL)
    start, mono = time.time(), time.monotonic(); jump(-72); shutil.rmtree(Path(tempfile.gettempdir()) / "cielr-soak-certs", ignore_errors=True); soak.certs(); jump(72)
    for h in (2, -2, 26, -26):
        for when in ("idle", "waiting", "answer", "tool", "retry"):
            for label, binary in a.binaries:
                w = Place(label, binary, a); note = lambda at, **l: say(at=at, case=f"{h:+} h, {when}", label=label, **l); m = w.model
                try:
                    x = begin(w); m.go.clear(); m.reached.clear()
                    def then(x, t):
                        if when == "tool": x.wait(lambda: any(s[1].startswith("tool_call") and s[2] == "in_progress" for s in x.seen[-6:]), 20)
                        elif when == "retry": x.wait(lambda: len(m.log) > base, 20)
                        else: m.reached.wait(20)
                        time.sleep(.3); jump(h); time.sleep(.3); m.go.set()
                    base = len(m.log)
                    if when == "idle": jump(h); got = x.play(small(w))
                    elif when == "tool": got = x.play([[{"call": "bash", "args": {"command": "sleep 2; echo done", "timeout": 6}}], [{"text": "Yes."}]], then=then)
                    elif when == "retry": got = x.play([{"status": 503, "head": "retry-after: 2\r\n"}, *small(w)], then=then)
                    else: got = x.play([{"items": [{"text": w.text(3000)}], "wait": {"waiting": 0, "answer": 40}[when]}, *small(w)], then=then)
                    note("turn", **got); note("after", **x.play(small(w))); note("compact", **x.play([], "/compact")); sid = x.sid; x.close(sid); x.resume(sid); note("resumed", **x.play(small(w)), tokens=sum("token" in q for q in m.log)); note("exit", code=x.end())
                except Exception as e: note("broke", why=f"{type(e).__name__}: {e}"[:400])
                finally: subprocess.run(["date", "-s", f"@{start + time.monotonic() - mono:.3f}"], check=True, stdout=subprocess.DEVNULL); w.end()

# ------------------------------------------------------------------------------------------------- client and early

def client_cases():
    def halts(seconds, size):
        def case(w, note):
            x = begin(w); x.mem(False); m = w.model
            def then(x, t): m.reached.wait(20); x.hold.clear(); m.go.set(); time.sleep(seconds); mem = x.mem(False); x.hold.set(); return {"peak_meanwhile": mem["peak"], "anon_meanwhile": mem["anon"]}
            got = x.play([{"items": [{"text": w.text(size)}, loud(w, 300_000)], "wait": 5}, [loud(w, 300_000)] * 2, [{"text": w.text(400)}]], then=then); note("turn", **got); note("later", **x.mem(False), **x.left()); note("after", **x.play(small(w)))
        return case
    def cancel(w, note):  # a cancel while the client does not read
        x = begin(w); m = w.model
        def then(x, t): m.reached.wait(20); x.hold.clear(); m.go.set(); time.sleep(1); x.cancel(); time.sleep(3); busy = len(list(Path(f"/proc/{x.pid}/task").glob("*"))); n = len(m.log); x.hold.set(); return {"requests_meanwhile": n}
        got = x.play([{"items": [{"text": w.text(3_000_000)}], "wait": 5}, *small(w)], then=then); note("turn", **got); note("after", **x.play(small(w)))
    def leaves(how):
        def case(w, note):
            w.model.keep = True; x = begin(w); m = w.model; m.script = [[w.bash("sleep 30")], *small(w)]; seen = x.started; x.prompt("Go."); time.sleep(1); t = time.monotonic()
            if how == "stdin": x.p.stdin.close()
            else: x.hold.clear(); x.p.stdin.close()
            code = x.p.wait(60); note("left", exit_ms=(time.monotonic() - t) * 1e3, code=code); sid = x.sid; x.hold.set(); first = len(m.log); y, r = again(w, sid); note("resumed", got=r, **{k: v for k, v in y.play(small(w)).items() if k != "got"}); note("sums", history=kept(m, first), bodies=w.sums(first))
        return case
    def huge(w, note):  # lines of 25 MB, with a thread at work
        x = begin(w); m = w.model; first = x.sid; second = x.new(); x.sid = first
        def then(x, t):
            m.reached.wait(20); x.sid = second; s = time.monotonic(); no = x.prompt("Look.", [w.image(4_900_000) for _ in range(3)]); x.answer(no); took = (time.monotonic() - s) * 1e3; x.sid = first; m.go.set(); return {"other_ms": took}
        note("turn", **x.play([{"items": [{"text": w.text(900)}], "wait": 40}, [{"text": "Yes."}], *small(w)], then=then), **x.mem(False)); note("after", **x.play(small(w)))
    def ends(x, note):  # closes stdin, and goes on in a new process
        w, sid = x.w, x.sid; t = time.monotonic(); x.p.stdin.close()
        try: code = x.p.wait(60)
        except subprocess.TimeoutExpired: code = "still runs after 60 s"
        note("exit", exit_ms=(time.monotonic() - t) * 1e3, code=code); x.hold.set(); y, r = again(w, sid); note("resumed", got=r, **{k: v for k, v in y.play(small(w)).items() if k != "got"})
    def whole(x, sent):
        """Whether the client got every text that the model wrote, each once and in its order."""
        said = ["".join(t) for t in x.said.values()]; lost = [n for n, t in enumerate(sent) if not any(t in s for s in said)]
        return x.mixed or ("all" if not lost and sum(map(len, said)) == sum(map(len, sent)) else f"lost {len(lost)} of {len(sent)} texts, {sum(map(len, said))} of {sum(map(len, sent))} characters")
    def rate(x, seconds):
        c, s = x.cpu(), x.switches(); time.sleep(seconds); return {"idle_cpu": (x.cpu() - c) / seconds, "idle_switches": (x.switches() - s) / seconds}
    def slow(pace, size):
        def case(w, note):
            x = begin(w); x.said.clear(); x.mem(False); texts = [w.text(size), w.text(400)]; x.pace = lambda: pace; c = x.cpu(); got = x.play([[{"text": texts[0]}, loud(w, 100_000)], [{"text": texts[1]}]]); x.pace = None
            note("turn", **got, texts=whole(x, texts), cpu=x.cpu() - c, **x.mem(False)); note("after", **x.play(small(w))); ends(x, note)
        return case
    def jerky(w, note):  # 2 threads at once, whose lines find room and none by turns
        x = begin(w); one = x.sid; two = x.new(); x.said.clear(); rng, sent, odd = random.Random(w.a.seed), [], []; x.mem(False); c = x.cpu(); t = time.monotonic()
        x.pace = lambda: (rng.choice([1, 100, 4096, 1 << 16, 1 << 18]), rng.choice([0, 0, 0, 0, .001, .003, .05]))
        for i in range(60):
            if i % 10 == 9: time.sleep(1)
            m = w.model; texts = [w.text(rng.choice([200, 5_000, 60_000])) for _ in range(4)]; sent += texts; m.script = [[{"text": texts[0]}, loud(w, 3000)], [{"text": texts[1]}, w.read()], [{"text": texts[2]}], [{"text": texts[3]}]]; nos = []
            for sid in (one, two): x.sid = sid; nos.append(x.prompt(f"{i} {sid}"))
            for no in nos: r = x.answer(no); r.get("result", {}).get("stopReason") == "end_turn" or odd.append(str(r)[:200])
        note("60 rounds", texts=whole(x, sent), odd=odd[:3], cpu=x.cpu() - c, s=time.monotonic() - t, **x.left(), **x.mem(False)); x.pace = None; note("after", **x.play(small(w))); ends(x, note)
    def dead(w, note):  # never reads again, and does not leave
        x = begin(w); m = w.model; base = len(m.log); x.mem(False); m.script = [[{"text": w.text(400_000)}], [{"text": "Yes."}]]; x.hold.clear(); x.prompt("Go."); time.sleep(8); reached = []
        for i in range(3): t, n = time.monotonic(), len(m.log); x.prompt("And?"); reached.append(until(lambda: len(m.log) > n, 10) * 1e3); time.sleep(1)
        more = threading.Thread(target=lambda: [x.ask("session/set_config_option", {"sessionId": x.sid, "configId": "mode", "value": "full"}) for i in range(2000)], daemon=True); more.start(); more.join(20)
        note("goes on", takes_requests=not more.is_alive(), requests=len(m.log) - base, prompt_ms=statistics.median(reached), **x.mem(False), **x.left()); time.sleep(3); note("waits", **rate(x, 10)); note("waits on", **rate(x, 10)); ends(x, note)
    def deaf(w, note):  # closes stdout, keeps stdin
        x = begin(w); m = w.model; base = len(m.log); m.reached.clear(); m.go.clear(); m.script = [{"items": [{"text": w.text(100_000)}, w.bash("sleep 1")], "wait": 9}, *small(w)]; x.prompt("Go."); m.reached.wait(20); x.deaf = True; time.sleep(.3); m.go.set(); time.sleep(6)
        code = x.p.poll(); note("6 s later", requests=len(m.log) - base, runs=code is None, **(rate(x, 5) if code is None else {"code": code})); ends(x, note)
    def killed(w, note):  # both ends close at once, as when Ciel crashes
        x = begin(w); m = w.model; m.script = [[{"text": w.text(100_000)}, w.bash("sleep 31.4")], *small(w)]; x.prompt("Go."); time.sleep(1.5); kids = [k for t in Path(f"/proc/{x.pid}/task").iterdir() for k in (t / "children").read_text().split()]; x.deaf = True; ends(x, note); note("commands", ran=len(kids), alive=sum(Path(f"/proc/{k}").exists() for k in kids))
    def full(w, note):  # leaves while stdout has no room
        x = begin(w); x.hold.clear(); w.model.script = [[{"text": w.text(400_000)}], *small(w)]; x.prompt("Go."); time.sleep(4); ends(x, note)
    def pieces(w, note):
        x = begin(w); one = x.sid; two = x.new(); m = w.model; x.said.clear(); texts = [w.text(200_000)]
        for size, piece in ((3_000_000, 1000), (20_000_000, 60_000), (300, 1)):
            m.script = [[{"text": texts[0]}], [{"text": "Yes."}]]; x.sid = one; base = len(m.log); other = x.prompt("Write."); until(lambda: len(m.log) > base, 10); x.sid = two; x.id += 1; no = x.id
            line = json.dumps({"jsonrpc": "2.0", "id": no, "method": "session/prompt", "params": {"sessionId": two, "prompt": [{"type": "text", "text": words(w, size)[:size]}]}}).encode() + b"\n"; c, t = x.cpu(), time.monotonic()
            for at in range(0, len(line), piece): x.p.stdin.write(line[at:at + piece]); x.p.stdin.flush()
            r = x.answer(no); x.answer(other); note(f"{size} bytes in pieces of {piece}", got=str(r.get("result", r))[:200], kb=max(q["size"] for q in m.log[base:]) // 1000, cpu=x.cpu() - c, s=time.monotonic() - t)
        x.p.stdin.write(b'{"jsonrpc":"2.0","id":7000001,"method":"session/set_config_op'); x.p.stdin.flush(); time.sleep(3); x.p.stdin.write(b'tion","params":{"sessionId":"%s","configId":"mode","value":"full"}}\n' % two.encode()); x.p.stdin.flush(); note("half a line and the rest", got="result" in x.answer(7000001))
        first = x.id + 1; t = time.monotonic(); x.id += 3000; x.send(*({"id": first + i, "method": "session/set_config_option", "params": {"sessionId": two, "configId": "mode", "value": "full"}} for i in range(3000))); x.answer(x.id); got = [k for k in x.answers if k >= first]; note("3,000 requests in 1 write", answers=len(got) + 1, ordered=got == sorted(got), s=time.monotonic() - t)
        x.p.stdin.write(b'{"jsonrpc":"2.0","id":7000002,"method":"x","params":"' + b"a" * (33 << 20) + b'"}\n'); x.p.stdin.flush(); x.wait(lambda: None in x.answers or 7000002 in x.answers, 20); note("a line over the limit", got=str(x.answers.pop(None, None) or x.answers.pop(7000002))[:200], **x.mem(False)); note("after", **x.play(small(w))); ends(x, note)
    def files(w, note):  # files for both streams, as a script gives them
        x = begin(w); x.end(); ask = [{"id": 1, "method": "initialize", "params": {"protocolVersion": 1, **lab.NAMED, "clientCapabilities": {}}}, {"id": 2, "method": "session/new", "params": {"cwd": x.cwd(), "mcpServers": []}}, {"id": 3, "method": "session/resume", "params": {"sessionId": x.sid, "cwd": x.cwd(), "mcpServers": []}}]
        (w.dir / "in").write_text("".join(json.dumps({"jsonrpc": "2.0", **m}) + "\n" for m in ask))
        with open(w.dir / "in") as i, open(w.dir / "out", "wb") as o: code = subprocess.run(w.cmd, env=w.env, cwd=x.cwd(), stdin=i, stdout=o, stderr=subprocess.DEVNULL, timeout=60).returncode
        got = [json.loads(l) for l in (w.dir / "out").read_text().splitlines()]; note("ran", code=code, got=[(j["id"], "result" in j) for j in got if "id" in j])
    def flagged(which):  # the client's side of the open file has O_NONBLOCK, which cielR shares
        def case(w, note):
            x = begin(w, 1, before=lambda: [os.set_blocking(i, False) for i in which]); x.said.clear(); texts = [w.text(300_000), w.text(400)]
            def then(x, t): w.model.reached.wait(20); x.hold.clear(); w.model.go.set(); time.sleep(3); x.hold.set()
            note("turn", **x.play([{"items": [{"text": texts[0]}, loud(w, 3000)], "wait": 5}, [{"text": texts[1]}]], then=then, limit=30), texts=whole(x, texts)); note("after", **x.play(small(w), limit=30)); ends(x, note)
        return case
    def one(w, note):  # 1 socket for both, which the client closes for writing first
        w.one = True; x = begin(w); x.said.clear(); texts = [w.text(300_000), w.text(400)]; note("turn", **x.play([[{"text": texts[0]}, loud(w, 3000)], [{"text": texts[1]}]]), texts=whole(x, texts))
        t = time.monotonic(); s = socket.socket(fileno=os.dup(x.p.stdin.fileno())); s.shutdown(socket.SHUT_WR); code = x.p.wait(60); note("exit", exit_ms=(time.monotonic() - t) * 1e3, code=code)
    more = {"reads 4 KB every 5 ms": slow((4096, .005), 60_000), "reads 100 bytes every ms": slow((100, .001), 5_000), "reads by jerks": jerky, "never reads again": dead, "closes stdout and stays": deaf, "dies in a turn": killed, "leaves while stdout is full": full, "sends in pieces": pieces, "files instead of streams": files, "stdout does not block": flagged((1,)), "stdin and stdout do not block": flagged((0, 1)), "1 socket for both": one}
    return {**more, "stops reading for 5 s": halts(5, 300_000), "stops reading for 40 s": halts(40, 3_000_000), "cancels while it does not read": cancel, "closes stdin in a turn": leaves("stdin"), "closes stdin and does not read": leaves("both"), "sends 20 MB during a turn": huge}
def client(a): cases(a, client_cases())

def told_cases():
    """Turns of 24 rounds with 1 call each, for clients that read in several ways: how long they take, and how often the client got a
    call's last update only after the request with its result had begun. One case at a time, since both are about milliseconds.
    The count sees a client that is behind. It does not see the race of a client that reads at once: 7b9930b0 failed its exam by that, and 3f103b3c, also without the repair, shows 0 here."""
    rng = random.Random(5); paces = {"reads at once": None, "4 KB every 5 ms": lambda: (4096, .005), "100 bytes every ms": lambda: (100, .001), "200 bytes every 90 ms": lambda: (200, .09), "jerks": lambda: (rng.choice([1, 100, 4096, 1 << 16]), rng.choice([0, 0, 0, .001, .05, .3])), "never": "never", "closes stdout": "deaf"}
    def told(pace, size, beside=False):
        def case(w, note):
            x = begin(w, 2); m = w.model; calls = [lambda: w.bash("true"), w.grep, w.read, lambda: {"call": "find", "args": {"pattern": "*.rs"}}]; other = None
            if beside: first = x.sid; other = x.new(); x.sid = first
            if pace == "never": x.hold.clear()
            elif pace == "deaf": x.deaf = True; time.sleep(.3)
            else: x.pace = pace
            for turn in range(1, 4):
                base, seen = len(m.log), len(x.seen); m.script = [[*([{"text": w.text(size)}] if size else []), calls[n % 4]()] for n in range(24)] + [[{"text": "Yes."}]]; c, t = x.cpu(), time.monotonic(); no = x.prompt("Go.")
                if beside: until(lambda: len(m.log) > base, 10); m.script.insert(1, [{"text": w.text(400_000)}]); x.sid = other; also = x.prompt("Write."); x.sid = first
                count = 26 if beside else 25; whole = until(lambda: len(m.log) >= base + count, 200) < 200; log = [q for q in m.log[base:base + count]]; time.sleep(.2); out = {}
                if pace not in ("never", "deaf"):
                    x.answer(no); beside and x.answer(also)
                    if not beside: done = [e[0] for e in x.seen[seen:] if e[1] == "tool_call_update" and e[2] in ("completed", "failed")]; out = {"messages": len(done), "late": sum(a > q["began"] for a, q in zip(done, log[1:])), "late_ms": max([(a - q["began"]) * 1e3 for a, q in zip(done, log[1:])], default=0)}
                gaps = sorted((b["began"] - a["whole"]) * 1e3 for a, b in zip(log, log[1:]) if b["began"] and a["whole"]); note(f"turn {turn}", ended=whole, rounds_s=log[-1]["began"] - t, round_ms=statistics.median(gaps), worst_ms=gaps[-1], cpu=x.cpu() - c, **out)
            note("left", **x.mem(False), **x.left()); x.p.stdin.close(); s = time.monotonic(); code = x.p.wait(60); note("exit", code=code, exit_ms=(time.monotonic() - s) * 1e3); x.hold.set()
        return case
    return {**{f"{n}{', with text' if size else ''}": told(p, size) for n, p in paces.items() for size in (0, 4000)}, "reads at once, another thread writes": told(None, 0, True), "4 KB every 5 ms, another thread writes": told(paces["4 KB every 5 ms"], 0, True), "never, another thread writes": told("never", 0, True)}
def told(a): a.jobs = 1; cases(a, told_cases())

def early_cases():
    def broken(calls, ends):
        def case(w, note):
            x = begin(w); m = w.model; out = w.dir / "work/ran"
            for i in range(3):
                items = [w.bash("echo ran >> ran; sleep 0.2")] * calls + [{"text": w.text(6000)}]
                n = len(list(lab.events(items, 1))); step = {"items": items, "wait": n - 40}
                def then(x, t):
                    m.reached.wait(20); time.sleep(.6); ran = len(out.read_text().split()) if out.exists() else 0
                    if ends == "cancel": x.cancel(); time.sleep(.1)
                    elif ends != "whole": m.live[-1][0].shutdown(socket.SHUT_RDWR)
                    m.go.set(); return {"ran_before_the_end": ran - before}
                before = len(out.read_text().split()) if out.exists() else 0; got = x.play([step, *small(w)], then=then); time.sleep(.6); note(f"turn {i + 1}", **got, ran=len(out.read_text().split()) - before if out.exists() else 0)
            note("after", **x.play(small(w))); note("sums", bodies=w.sums())
        return case
    return {f"{n} calls, {e}": broken(n, e) for n in (1, 3) for e in ("whole", "breaks off", "cancel")}
def early(a): cases(a, early_cases())

# ------------------------------------------------------------------------------------------------- names

HOST = "api.openai.com"
def dead(address, on=True): subprocess.run(["ip6tables" if ":" in address else "iptables", "-w", "-I" if on else "-D", "OUTPUT", "-d", address, "-j", "DROP"], check=True)
def names(a):
    """Without a proxy, in a network of its own where the provider's name has the addresses that a case gives it."""
    alone(); hosts = Path(tempfile.mkdtemp(prefix="names-", dir=ROOT)); (hosts / "resolv.conf").write_text("nameserver 10.9.9.9\n"); (hosts / "hosts").touch()
    for f in ("hosts", "resolv.conf"): subprocess.run(["mount", "--bind", hosts / f, os.path.realpath("/etc/" + f)], check=True)
    V4, W4, V6, W6 = "10.9.0.1", "10.9.0.2", "2001:db8::1", "2001:db8::2"
    def up(): [ip("addr", "add", x, "dev", "lo", *(["nodad"] if ":" in x else [])) for x in (V4 + "/32", W4 + "/32", V6 + "/128", W6 + "/128")]
    up()
    def named(*addresses): (hosts / "hosts").write_text("127.0.0.1 localhost\n" + "".join(f"{x} {HOST}\n" for x in addresses))
    last = []
    def direct(w):
        for s in [*last, w.model.sock]: s.shutdown(socket.SHUT_RDWR); s.close()
        time.sleep(.2); w.model.direct = True; w.model.sock = socket.create_server(("::", 443), family=socket.AF_INET6, dualstack_ipv6=True); last[:] = [w.model.sock]; threading.Thread(target=w.model.accept, daemon=True).start()
    def addresses(those, lost):
        def case(w, note):
            named(*those); direct(w); [dead(x) for x in lost]
            try: x = w.start(); w.running = [x]; x.new(); note("first turn", **x.play(small(w))); note("2nd turn", **x.play(small(w))); w.model.live[-1][0].shutdown(socket.SHUT_RDWR); time.sleep(1.2); note("on a new connection", **x.play(small(w)))
            finally: [dead(x, False) for x in lost]
        return case
    def off(seconds, close):
        def case(w, note):
            named(V4); direct(w); x = begin(w)
            if close: w.model.live[-1][0].shutdown(socket.SHUT_RDWR); time.sleep(.3)
            def then(x, t): time.sleep(seconds); ip("link", "set", "lo", "up"); up4 = subprocess.run(["ip", "addr", "show", "dev", "lo"], capture_output=True, text=True).stdout; [ip("addr", "add", a, "dev", "lo", "nodad") for a in (V6 + "/128", W6 + "/128") if a not in up4]; return {"after_it_came_back": time.monotonic()}
            ip("link", "set", "lo", "down"); got = x.play(small(w), then=then); got["after_it_came_back"] = got["s"] - seconds; note("turn", **got); note("after", **x.play(small(w)))
        return case
    def moved(w, note):
        named(V4); direct(w); x = begin(w); named(W4); dead(V4)
        try: w.model.live[-1][0].shutdown(socket.SHUT_RDWR); time.sleep(.3); note("turn", **x.play(small(w)))
        finally: dead(V4, False)
    def unknown(w, note):
        named(V4); direct(w); x = begin(w); w.model.live[-1][0].shutdown(socket.SHUT_RDWR); time.sleep(.3); named()
        def then(x, t): time.sleep(4); named(V4)
        note("turn", **x.play(small(w), then=then)); note("after", **x.play(small(w)))
    a.jobs = 1
    cases(a, {"1 address": addresses([V4], []), "IPv6 and IPv4": addresses([V6, V4], []), "2 IPv4, the 1st is dead": addresses([V4, W4], [V4]), "2 IPv4, the 2nd is dead": addresses([V4, W4], [W4]), "IPv6 is dead": addresses([V6, V4], [V6]), "2 IPv6 are dead": addresses([V6, W6, V4, W4], [V6, W6]), "IPv6 and the 1st IPv4 are dead": addresses([V6, W6, V4, W4], [V6, W6, V4]), "all are dead": addresses([V4, W4], [V4, W4]),
              "IPv6 has no route": addresses(["2001:db8:1::1", V4], []), "off for 1 s": off(1, False), "off for 8 s": off(8, False), "off for 40 s": off(40, False), "off for 1 s, not connected": off(1, True), "off for 8 s, not connected": off(8, True), "off for 40 s, not connected": off(40, True), "the name moves": moved, "the name is unknown for 4 s": unknown})

# ------------------------------------------------------------------------------------------------- old

def no_cachestat():
    """Has the kernel answer cachestat as Linux before 6.5 does."""
    code = b"".join(struct.pack("HBBI", *i) for i in [(0x20, 0, 0, 0), (0x15, 0, 1, 451), (0x06, 0, 0, 0x50000 | 38), (0x06, 0, 0, 0x7FFF0000)]); held = ctypes.create_string_buffer(code, len(code))
    libc = ctypes.CDLL(None, use_errno=True); program = ctypes.create_string_buffer(struct.pack("HxxxxxxP", 4, ctypes.addressof(held)))
    if libc.prctl(38, 1, 0, 0, 0) or libc.prctl(22, 2, program, 0, 0): raise OSError(ctypes.get_errno(), "seccomp")
def old(a):
    """Small turns with a context of 100 and of 800 KB, on the kernel as it is and on one without cachestat."""
    for kernel, before in ("this kernel", None), ("before Linux 6.5", no_cachestat):
        for kb in (100, 800):
            xs = [Place(l, b, a).start(before=before) for l, b in a.binaries]; rows = {x: [] for x in xs}
            for x in xs:
                x.new()
                while x.play([[soak.big(x.w)] * (1 if kb < 200 else 2), [{"text": x.w.text(300)}]])["kb"] < kb: pass
            for i in range(a.turns // 2):
                for x in xs[::1 if i % 2 else -1]: c, v, f = x.cpu(), woken(x), x.faults(); got = x.play(small(x.w)); time.sleep(.02); rows[x].append({"cpu": x.cpu() - c, "switches": woken(x) - v, "faults": x.faults() - f, "ms": got["s"] * 1e3, "request_ms": got["request_ms"], "kb": got["kb"]})
            for x in xs: say(at=f"{kb} KB", case=kernel, label=x.w.label, **{k: statistics.median(r[k] for r in rows[x]) for k in rows[x][0]}, **x.mem(False)); x.end(); x.w.end()

# ------------------------------------------------------------------------------------------------- answers

def answer_cases():
    """Answers that HTTP allows and few servers give."""
    def lines(m, items): return [f"event: {ev['type']}\ndata: {json.dumps(ev)}\n\n".encode() for ev in lab.events(items, len(m.reqs))]
    def chunk(d, more=b""): return b"%x%s\r\n%s\r\n" % (len(d), more, d)
    OK = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n"; PART = b"transfer-encoding: chunked\r\n\r\n"; END = b"0\r\n\r\n"
    def whole(head, pieces=lambda ds: [chunk(d) for d in ds], end=END, go=True):
        def shape(m, c, items): c.sendall(head); [c.sendall(p) for p in pieces(lines(m, items))]; c.sendall(end); return go
        return shape
    def refuses(status, body, go=True, head=b"", slow=0):
        def shape(m, c, items):
            c.sendall(b"HTTP/1.1 " + status + b"\r\ncontent-type: text/html\r\n" + head + (b"content-length: %d\r\n\r\n" % len(body) if slow == 0 else PART))
            if not slow: c.sendall(body); return go
            for _ in range(slow): c.sendall(chunk(body)); time.sleep(.05)
            return False
        return shape
    crowd = b"".join(b"set-cookie: __cf_bm_%d=%s; path=/; expires=Fri, 25-Dec-26 10:00:00 GMT; HttpOnly; Secure\r\n" % (i, b"a" * 180) for i in range(60))
    shapes = {
        "as usual": whole(OK + PART), "connection: close": whole(OK + b"connection: close\r\n" + PART, go=False), "connection: close, and it stays open": whole(OK + b"connection: close\r\n" + PART), "no length, ends with the connection": whole(OK + b"\r\n", lambda ds: ds, b"", False), "HTTP/1.0": whole(OK.replace(b"/1.1", b"/1.0") + b"\r\n", lambda ds: ds, b"", False),
        "with a length": lambda m, c, items: (c.sendall(OK + b"content-length: %d\r\n\r\n%s" % (len(b := b"".join(lines(m, items))), b)), True)[1], "100 first": whole(b"HTTP/1.1 100 Continue\r\n\r\n" + OK + PART), "103 first": whole(b"HTTP/1.1 103 Early Hints\r\nlink: </a>\r\n\r\n" + OK + PART), "60 cookies": whole(OK + crowd + PART), "120 headers": whole(OK + b"".join(b"x-h-%d: 1\r\n" % i for i in range(120)) + PART), "a header of 200 KB": whole(OK + b"x-long: " + b"a" * 200_000 + b"\r\n" + PART),
        "chunks of 1 byte": whole(OK + PART, lambda ds: [b"".join(chunk(b[i:i + 1]) for i in range(len(b))) for b in ds]), "all in 1 chunk": whole(OK + PART, lambda ds: [chunk(b"".join(ds))]), "chunk extensions": whole(OK + PART, lambda ds: [chunk(d, b";x=1") for d in ds]), "a trailer": whole(OK + PART, end=b"0\r\nx-sum: 1\r\n\r\n"), "CRLF lines and comments": whole(OK + PART, lambda ds: [chunk(b": ping\r\n\r\n" + d.replace(b"\n", b"\r\n")) for d in ds]),
        "headers in capitals": whole((OK + PART).replace(b"content-type", b"Content-Type").replace(b"transfer-encoding", b"Transfer-Encoding")), "bytes after the end": whole(OK + PART, end=END + b"HTTP/1.1 408 Request Time-out\r\nconnection: close\r\ncontent-length: 0\r\n\r\n", go=False), "no end of the chunks": whole(OK + PART, end=b"", go=False), "gzip that nobody asked for": lambda m, c, items: (c.sendall(OK + b"content-encoding: gzip\r\ncontent-length: %d\r\n\r\n%s" % (len(b := __import__("gzip").compress(b"".join(lines(m, items)))), b)), True)[1],
        "307 to itself": refuses(b"307 Temporary Redirect", b"", head=b"location: /v1/responses\r\n"), "502 with a page": refuses(b"502 Bad Gateway", b"<html>" + b"x" * 9000 + b"</html>"), "503 with a page of 5 MB": refuses(b"503 No", b"<html>" + b"x" * 5_000_000 + b"</html>"), "503 whose page does not end": refuses(b"503 No", b"x" * 1000, slow=400), "429 for a long time": refuses(b"429 No", b'{"error":{"message":"Slow down.","type":"rate_limit_exceeded"}}', head=b"retry-after: 3\r\n"), "401": refuses(b"401 No", b'{"error":{"message":"Expired."}}'), "408 and closed": refuses(b"408 Request Timeout", b"", False, b"connection: close\r\n"), "204": refuses(b"204 No Content", b""), "not HTTP": lambda m, c, items: (c.sendall(b"SSH-2.0-OpenSSH_9.9\r\n"), False)[1], "nothing in its head but a wait": lambda m, c, items: (c.sendall(OK), time.sleep(2), c.sendall(PART), [c.sendall(chunk(d)) for d in lines(m, items)], c.sendall(END), True)[-1],
    }
    def case_of(shape):
        def case(w, note):
            x = begin(w, 3); note("turn", **x.play([{"shape": shape, "items": [w.read()]}, [{"text": "Yes."}]])); note("after", **x.play(small(w))); note("sums", bodies=w.sums())
        return case
    t = {n: case_of(f) for n, f in shapes.items()}
    def before(status, size, images=0):  # refuses a large request while it still comes
        def case(w, note):
            x = begin(w, 3); w.model.early = b"HTTP/1.1 " + status + b"\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: 41\r\n\r\n" + b'{"error":{"message":"Request too large."}}'; got = x.play([], words(w, size), [w.image(3_000_000) for _ in range(images)]); w.model.early = None; note("turn", **got); note("after", **x.play(small(w)))
        return case
    for size in (400_000, 900_000): t[f"413 before the end of {size} bytes"] = before(b"413 Too Large", size); t[f"429 before the end of {size} bytes"] = before(b"429 No", size)
    t["413 before the end of 3 images"] = before(b"413 Too Large", 1000, 3)
    return t
def answers(a): cases(a, answer_cases())

# ------------------------------------------------------------------------------------------------- table

def table(files):
    """All binaries side by side, main first, and `!` where they differ in more than time."""
    rows = collections.defaultdict(lambda: collections.defaultdict(list))
    for f in files:
        for l in open(f): j = json.loads(UUID.sub(b"<id>", re.sub(rb"/[\w/.-]*/soak-\w+", b"<home>", l.encode()))); rows[j.get("case") or j.get("plan") or "", j["at"]][j.pop("label")].append(j)
    labels = sorted({l for by in rows.values() for l in by}, key=lambda l: (l != "main", l))
    for (case, at), by in rows.items():
        keys = list(dict.fromkeys(k for r in by.values() for j in r for k in j if k not in ("case", "at", "plan", "turn"))); parts = []
        for k in keys:
            vals = []
            for label in labels:
                got = [j[k] for j in by.get(label, []) if k in j]
                if got and all(isinstance(v, (int, float)) for v in got): vals.append(round(statistics.median(got), 1))
                else: vals.append(sorted(set(map(str, got))))
            same = all(v == vals[0] for v in vals); number = all(isinstance(v, (int, float)) for v in vals)
            parts.append(f"{k} {vals[0] if same else ' -> '.join(map(str, vals))}{'' if same or number and k not in ('requests', 'opened', 'ran', 'ran_before_the_end', 'code', 'files', 'sockets', 'logs', 'tasks', 'messages', 'alive', 'answers', 'ended') else ' !'}")
        print(f"[{case}] {at}: " + "; ".join(parts))

def main():
    global ROOT
    if sys.argv[1] == "table": return table(sys.argv[2:])
    p = argparse.ArgumentParser(); p.add_argument("scenario"); p.add_argument("binaries", nargs="+", type=lambda t: tuple(t.split("=", 1))); p.add_argument("--seed", default="1"); p.add_argument("--minutes", type=float, default=50); p.add_argument("--out"); p.add_argument("--root")
    p.add_argument("--only", type=lambda t: t.split(";"), default=["*"]); p.add_argument("--jobs", type=int, default=4); p.add_argument("--turns", type=int, default=200)
    p.add_argument("--socket", action="store_true", help="socket pairs for stdin and stdout, as Node gives its children")
    p.add_argument("--sizes", type=lambda t: [float(x) for x in t.split(",")], default=[5, 5, 8, 8, 10, 10, 10, 15, 15, 15, 20, 20, 20, 20, 25, 25, 25, 30, 30, 30])
    a = p.parse_args(); a.strace = False; soak.out = open(a.out, "a") if a.out else sys.stdout; ROOT = a.root
    {"pauses": pauses, "network": network, "cold": cold, "hang": hang, "pair": pair, "disk": disk, "meddle": meddle, "sleep": sleep, "clock": clock, "client": client, "told": told, "early": early, "names": names, "answers": answers, "old": old}[a.scenario](a)
if __name__ == "__main__": main()
