"""Counts what the client hears only after the model: an update of a tool call that is written after the request with its result.

Usage: told.py <binary>... [--calls 300] [--over pipes,sockets,pipes+free,sockets+free,pipes+traced,...] [--seed 1] [--out told.jsonl]
       told.py --table <told.jsonl>...

cielR runs on 1 processor, or on all but that of this play with `+free`, as on a user's machine. A thread calls each of 7 tools alone, `calls` times, and 3 tools at once as often. The client and the provider are 1 thread, which
asks the provider's sockets for the first byte of a request without a pause. Once that is there it takes what the client's pipe
holds at that moment. What comes later is late, however soon it comes. So no scheduling of the client counts as cielR's delay, and
an update that cielR writes within a few us after the byte still counts as in time. `+traced` misses none: strace gives the order of
cielR's calls, and the counted bytes say which call wrote what. But it slows every call, so its threads run in another order.
The table also counts by the last byte of the request, where a late update is worse. The file keeps the calls around 5 late ones.
"""
import argparse, base64, collections, fcntl, gc, hashlib, json, math, os, re, select, socket, struct, sys, termios, threading, time
from pathlib import Path
import lab

TOOLS = "bash", "edit", "find", "grep", "ls", "read", "write", "3 at once"
STEPS = 40  # Calls in 1 turn. A new process begins after 2 turns, so no request gets much longer than in a real thread.
AFTER = 0.003  # How long it waits for late lines before it answers.


def bytes_in(c): return struct.unpack_from("Q", c.getsockopt(socket.IPPROTO_TCP, socket.TCP_INFO, 256), 128)[0]


def mine():
    """The processor of this play."""
    return max(lab.others(lab.CPU))


class Model(lab.Model):
    """Only connects. `Client.play` reads the requests and answers them."""
    def __init__(self, *_): self.shaken, self.waiting, self.open, self.poll, self.end = {}, None, {}, select.poll(), {}; super().__init__()

    def accept(self):
        os.sched_setaffinity(0, {mine()})  # Its other threads inherit it.
        try: super().accept()
        except OSError: pass  # `stop` closed it.

    def stop(self):
        """Gives back every descriptor, since 1 process plays thousands of times."""
        self.sock.shutdown(socket.SHUT_RDWR); self.sock.close()
        for s, raw, f in self.open.values(): f.close(); raw.close(); s.close()

    def serve(self, c):
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); head = b""
        while b"\r\n\r\n" not in head:
            d = c.recv(4096)
            if not d: return
            head += d
        c.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
        try: s = self.ctx.wrap_socket(c, server_side=True)
        except OSError: return
        # OpenSSL reads record by record, so the next request waits in the socket, where a peek finds it.
        came = None  # The bytes of the handshake. A request can arrive between the 2 questions.
        while came != (came := bytes_in(s)): unread = struct.unpack("i", fcntl.ioctl(s, termios.FIONREAD, bytes(4)))[0]
        raw = socket.socket(fileno=os.dup(s.fileno())); self.end[raw] = came - unread; self.open[raw.fileno()] = s, raw, s.makefile("rb", 1 << 16); self.poll.register(raw, select.POLLIN)

    def asked(self):
        """The connection that a request begins to arrive on. 1 system call while there is none."""
        for fd, _ in self.poll.poll(0): return self.open[fd]

    def closed(self, c):
        """Whether the client only closed the connection."""
        try:
            if c[1].recv(1, socket.MSG_PEEK): return False
        except OSError: pass
        self.poll.unregister(c[1]); self.shaken.pop(c[1], None); del self.open[c[1].fileno()]; c[1].close(); return True

    def take(self, c):
        """The body of the request on `c`, and which bytes of which connection of cielR it was."""
        first = self.end[c[1]]; body = self.read(c); self.end[c[1]] = bytes_in(c[1])
        return body, (c[1].getpeername()[1], first, self.end[c[1]])

    def answer(self, c, items):
        """An answer over HTTP goes on once the client has its WebSocket, since a real one lasts longer than that takes."""
        events = list(lab.events(items, len(self.reqs)))
        if c[1] in self.shaken:
            for ev in events: lab.say(c[0], ev)
            return
        c[0].sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
        rest = lambda: c[0].sendall(b"".join(map(lab.frame, events)))
        if self.sockets and not any(self.shaken.values()): self.waiting = rest
        else: rest()

    def frames(self, c):
        """The message that begins on a WebSocket, or False for a ping."""
        parts, f = [], c[2]
        while True:
            head = f.read(2); n = head[1] & 127
            if n > 125: n = int.from_bytes(f.read(2 if n == 126 else 8), "big")
            parts.append((f.read(4), f.read(n)))
            if head[0] & 15 == 9:
                c[0].sendall(b"\x8a\x00"); self.shaken[c[1]] = True
                if self.waiting: self.waiting = self.waiting()
                return False
            if head[0] & 128: return lab.unmasked(parts)[0]

    def read(self, c):
        """The body of a request, None for one that has none, or False for what is no request."""
        f = c[2]
        if c[1] in self.shaken: return self.frames(c)
        line = f.readline(); chunked = False
        if line.startswith(b"GET"):
            while (h := f.readline().strip()):
                if h.lower().startswith(b"sec-websocket-key:"): key = h.split()[1]
            accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
            c[0].sendall(b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: " + accept + b"\r\n\r\n")
            self.shaken[c[1]] = False; c[0].lock = threading.Lock(); return False
        assert line.startswith((b"POST", b"HEAD")), line
        while (h := f.readline().strip().lower()): chunked |= h == b"transfer-encoding: chunked"
        if line.startswith(b"HEAD"): return None
        assert chunked, "a request of the model has chunks"
        parts = []
        while (n := int(f.readline().split(b";")[0], 16)): parts.append(f.read(n)); f.readline()
        f.readline(); return b"".join(parts)


lab.Model = Model


class Lab(lab.Lab):
    strace_options = ("-yy", "-s", "0", "-e", "trace=write,writev,sendto,sendmsg")

    def __init__(self, binary, seed, sockets, free):
        super().__init__(argparse.Namespace(binary=binary, seed=f"told {seed}", pace=False, prof=None, strace=None, nopin=False, socket=sockets))
        # The play never sleeps, so nothing of cielR may wait for its processor.
        self.cpus = set(range(os.cpu_count())) - {mine()} if free else {lab.CPU}; os.sched_setaffinity(0, {mine()})

    def before(self):
        """Runs in the child before it becomes cielR."""
        os.sched_setaffinity(0, self.cpus)

    def steps(self, calls):
        """Answers of the model with the name of what each calls, in a random order."""
        alone = {"bash": lambda: self.bash("echo out"), "edit": self.edit, "find": lambda: {"call": "find", "args": {"pattern": "*.rs"}}, "grep": self.grep,
                 "ls": lambda: {"call": "ls", "args": {"path": "src"}}, "read": self.read, "write": self.write}
        names = [name for name in TOOLS for _ in range(calls)]; self.rng.shuffle(names)
        for name in names:
            items = [alone[name]()] if name in alone else [self.read(), self.grep(), alone["ls"]()]
            yield name, [{"think": self.text(150)}] * self.rng.randrange(2) + items


class Client(lab.Acp):
    def __init__(self, *a):
        self.rest, self.heard, self.rounds = b"", 0, []  # `heard` counts the bytes of whole lines.
        super().__init__(*a)

    def end(self): super().end(); self.p.stdout.close()

    def drain(self):
        """Takes the lines that cielR wrote, without a wait."""
        new = []
        while True:
            try: d = os.read(self.fd, 1 << 20)
            except BlockingIOError: break
            if not d: raise SystemExit("cielr ended: " + (self.lab.dir / "err").read_text()[-500:])
            *lines, self.rest = (self.rest + d).split(b"\n"); new += lines
        for l in new: self.heard += len(l) + 1; yield {**json.loads(l), "end": self.heard}

    def wait(self):
        self.fd = self.p.stdout.fileno(); os.set_blocking(self.fd, False)
        poll = select.poll(); poll.register(self.fd, select.POLLIN)
        while True:
            poll.poll()
            for j in list(self.drain()):
                if j.get("id") == self.id:
                    if "result" not in j: raise SystemExit(f"{j}")
                    return time.monotonic(), j["result"]

    def play(self, steps, late):
        """1 turn. Adds to `late` which lines came after their request."""
        m = self.lab.model; script = [*steps, (None, [{"text": self.lab.text(300)}])]; n, before, ended, ends = 0, None, 0, 0
        self.send("session/prompt", {"sessionId": self.sid, "prompt": [{"type": "text", "text": self.lab.text(250)}]}); limit = time.monotonic() + 120; look = 0
        def hear(lines):
            nonlocal ended, ends
            for j in lines:
                u = j.get("params", {}).get("update", {})
                if u.get("sessionUpdate") == "tool_call_update" and u.get("status") in ("completed", "failed"): ended += 1; ends = j["end"]
                if j.get("id") == self.id: return j
        while True:
            c = m.asked()
            # Another call here would hold up the look at the pipe that has to follow the first byte.
            if not c and time.monotonic() < look: continue
            lines = list(self.drain()); look = time.monotonic() + 0.0002
            if c:
                hear(lines); due = 3 if before == TOOLS[-1] else 1
                if m.closed(c): continue
                body, sent = m.take(c); between = list(self.drain()); hear(between)
                if body is False: continue
                if body is None: c[0].sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"); continue
                then = time.monotonic() + AFTER; after = []
                while time.monotonic() < then: after += self.drain()
                hear(after)
                while before and ended < due and time.monotonic() < limit: more = list(self.drain()); after += more; hear(more)
                if before:
                    late[before, "last"] += bool(after); after = between + after
                    late[before, "calls"] += 1; late[before, "late"] += bool(after); self.rounds.append((before, sent, ends))
                    for kind in {(u := j.get("params", {}).get("update", {})).get("sessionUpdate", "?") + " " + u.get("status", "") for j in after}: late[before, kind.strip()] += 1
                    assert ended == due, f"{ended} calls ended before the request after {before}"
                before, items = script[n]; n += 1; ended = 0; ends = 0; m.reqs.append(0)
                m.answer(c, items)
            elif (end := hear(lines)):
                assert end["result"]["stopReason"] == "end_turn" and n == len(script), end
                return
            assert time.monotonic() < limit, f"the turn hangs at step {n}"


def traced(log, out, rounds, late, shown):
    """Reads from the calls of cielR, in their order, whether each update was written before its request. In time is only what the
    call for it returned from before the first call of the request began (`first`), or its last one (`last`)."""
    # `out` is the inode of our end. A pipe has 1, and strace names both of a socket pair, ours last.
    call = re.compile(r"(?:write|writev|sendto|sendmsg)\(\d+<(.*?)>,")
    begun, writes, at = {}, collections.defaultdict(list), collections.Counter()
    lines = open(log, errors="replace").read().splitlines()
    for i, line in enumerate(lines):
        pid, _, text = line.split(maxsplit=2); start = i
        if text.endswith("<unfinished ...>"): begun[pid] = i, text; continue
        if text.startswith("<... "): start, text = begun.pop(pid, (i, "")); text += line
        found, result = call.match(text), re.search(r"= (\d+)$", line)
        if not found or not result: continue
        port = re.match(r"TCP:\[127\.0\.0\.1:(\d+)->", found[1]); to = int(port[1]) if port else out if re.search(rf"\b{out}\]$", found[1]) else None
        at[to] += int(result[1]); writes[to].append((at[to], start, i))
    def covering(to, byte): return next(w for w in writes[to] if w[0] >= byte)
    for name, (port, first, last), end in rounds:
        told = covering(out, end)[2]; a, b = covering(port, first + 1)[1], covering(port, last)[1]
        late[name, "calls"] += 1; late[name, "late"] += told > a; late[name, "last"] += told > b
        if told > a and len(shown) < 5: shown.append([name, a, b, told, lines[max(0, a - 12):max(b, told) + 2]])


def play(binary, over, calls, seed, shown):
    l, late = Lab(binary, seed, "sockets" in over, "free" in over), collections.Counter(); x = None
    l_start = l.start; lab.Acp, plain = Client, lab.Acp; trace = "traced" in over
    def end(x):
        x.end()
        if trace: traced(l.a.strace, out, x.rounds, late, shown); os.unlink(l.a.strace)
    try:
        steps = list(l.steps(calls))
        for i in range(0, len(steps), STEPS):
            if i // STEPS % 2 == 0:
                if x: end(x)
                if trace: l.a.strace = str(l.dir / f"strace{i}")
                x = l_start(); out = re.search(r"\d+", os.readlink(f"/proc/self/fd/{x.fd}"))[0]; x.new()
            x.play(steps[i:i + STEPS], collections.Counter() if trace else late)
        end(x)
    finally:
        lab.Acp = plain; l.model.stop(); lab.shutil.rmtree(l.dir, ignore_errors=True)
    return late


def table(files):
    sums, order = collections.defaultdict(collections.Counter), []
    for f in files:
        for line in open(f):
            r = json.loads(line); key = r["over"], r["binary"]
            if key not in order: order.append(key)
            for name, kind, count in r["late"]: sums[key][name, kind] += count
    for over in dict.fromkeys(o for o, _ in order):
        print(f"\n== over {over}: calls whose end the client was not told before the first byte of the request, and before the last one")
        print(f"{'':14}" + "".join(f"{t:>12}" for t in TOOLS) + f"{'by the first':>18}{'by the last':>14}  what was late")
        for _, name in (k for k in order if k[0] == over):
            s = sums[over, name]; n = lambda kind: [s[t, kind] for t in TOOLS]
            kinds = collections.Counter()
            for (_, kind), v in s.items(): kinds[kind] += v * (kind not in ("calls", "late", "last"))
            late, calls = sum(n("late")), sum(n("calls"))
            print(f"{name[:13]:14}" + "".join(f"{v:12}" for v in n("late")) + f"{f'{late} of {calls}':>18}{sum(n('last')):14}  " + ", ".join(f"{k} {v}" for k, v in kinds.most_common() if v))


def main():
    gc.disable(); p = argparse.ArgumentParser(); p.add_argument("binaries", nargs="+"); p.add_argument("--calls", type=int, default=300); p.add_argument("--over", default="pipes,sockets,pipes+free,sockets+free,pipes+traced,sockets+traced,pipes+free+traced,sockets+free+traced"); p.add_argument("--seed", type=int, default=1); p.add_argument("--out", default="told.jsonl"); p.add_argument("--table", action="store_true"); a = p.parse_args()
    if a.table: return table(a.binaries)
    # In parts, with the binaries in turns, so that a slow minute of the machine hits all of them.
    part = min(50, a.calls)
    for r in range(math.ceil(a.calls / part)):
        for over in a.over.split(","):
            for b in a.binaries[::-1 if r % 2 else 1]:
                shown = []; late = play(b, over, part, a.seed + r, shown)
                with open(a.out, "a") as f: f.write(json.dumps({"binary": Path(b).name, "over": over, "round": r, "late": [[*k, v] for k, v in late.items()], "shown": shown}) + "\n")
        print(f"part {r + 1} of {math.ceil(a.calls / part)} played", file=sys.stderr, flush=True)
    table([a.out])


if __name__ == "__main__": main()
