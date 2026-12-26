"""Measures the limits of the climb that lab.py does not: peaks, delays of text, idle, memory that comes back, exit, the
network, leftovers and the disk. Says for each number whether a candidate is worse than main.

Usage: limits.py <main> <candidate>... [--rounds 6] [--only peak,delay,idle,exit,trace] [--out results.jsonl]
       limits.py --table <results.jsonl>... [--all]

Each round plays all binaries with the same seed, one after the other, so it gives 1 pair of values for each number. The
table shows the median of both, the median of the pairs' differences, and between which values 8 of 10 differences lie:
  worse   The difference is beyond what the exam tolerates (EXAM), or beyond the number's own step (STEPS) where the exam has no
          such number, and so many pairs agree that chance does it less than once in 10,000 numbers. That takes 14 pairs or
          more, so 3 runners with 5 rounds each. With fewer pairs the table has no verdict.
  open    The median is beyond that, but too few pairs agree. More rounds can tell.
  a bit   More than chance, and within what the exam tolerates. Several of them in 1 candidate add up. Total memory moves by 0.09
          to 0.35 MiB only because code lies elsewhere in the file, as in main with unused code added.
What is only reported (REPORTED) stands apart and never counts.

peak   The highest memory in a phase, each in a process of its own. `own` is anonymous memory, `total` has the file pages too.
       Exact where kmem:rss_stat can be traced (as on the runners, see ci/limits.yml), else sampled, which misses short peaks.
       `cgroup` is the kernel's peak for cielR with its commands, its sockets and the files it wrote. Only on the runners.
delay  From the write of a piece of text by the server to its arrival at the client. Server and client are 2 processes.
idle   60 s of idle time, from 1 s after the last answer. All rounds idle at once. CPU has threads that came and went, the
       wakeups and switches do not.
back   What a step takes after the idle time against the same step right after another: a small turn, and for an empty thread a
       mode that is set again. `brought back` is the difference of what the memory grows by meanwhile, at its peak. A build that
       puts nothing away while idle has about 0, however little it holds. Rule 2 of COMMON.md forbids any of it on
       purpose, so read "a bit" here as a reason to look: s0-heap with its heap trimmed while idle brings back only
       0.05 to 0.07 MiB, as it keeps little. `request` is the time until the first request of the next prompt, and
       `after` is what the thread holds then.
exit   From the closed stdin (eof) or SIGTERM (term) until the process is gone. `left` counts processes that outlive it.
left   What the thread holds open after the turns before the idle time, and after it. `connections` counts all it opened.
net, disk   A session with text at a real pace: every tool, a dropped connection, and a second turn. It plays once for the bytes
       without handshakes, the connections and the handshakes, and once under strace for all that is counted in system calls.
       `told early` counts what the client got while a file that cielR syncs held bytes that were not synced yet: answers to its
       requests, such as the end of a turn, and updates of tool calls. The release does the latter for calls that only read.
       `KB told before a byte is safe` is what the client had when a byte of such a file was synced, on average over the bytes.
"""
import argparse, collections, contextlib, ctypes, fcntl, fnmatch, json, math, os, random, re, resource, select, shutil, signal, socket, statistics, struct, subprocess, sys, termios, threading, time
from pathlib import Path

import lab
from lab import coding, small

IDLE = 60
TRACING = Path("/sys/kernel/tracing/instances/climb")
CGROUP = Path("/sys/fs/cgroup/climb")
FILES = resource.getrlimit(resource.RLIMIT_NOFILE)  # The idle threads of all rounds need more, cielR gets what it always has.
CLIENT, SERVER = {3}, {2}  # lab.py keeps cielR on processor 0.

# The smallest difference that counts, as (absolute, share of main's value). The larger of both holds.
STEPS = {
    "peak.*.cgroup MiB": (0.13, 0.02),
    "peak.*": (0.016, 0.005),
    "delay.*p50 us": (3, 0.03),
    "delay.*p95 us": (8, 0.06),
    "delay.*p99 us": (15, 0.10),
    "*wakeups": (0.5, 0),
    "idle.*cpu ms": (0.1, 0.05),
    "idle.*MiB": (0.016, 0.005),
    "back.*after*": (0.016, 0.005),
    "back.*MiB": (0.005, 0),
    "back.*request ms": (0.1, 0.05),
    "exit.slowest*": (1, 0.3),
    "exit.* ms": (0.3, 0.1),
    "net.sent bytes/request": (16, 0.0005),
    "net.sends/request": (0.05, 0),
    "net.receives/request": (0.3, 0),
    "disk.bytes": (64, 0.005),
    "disk.kept bytes": (64, 0.005),
    "disk.calls told early": (1.5, 0),
    "disk.KB told*": (0.05, 0.001),
    "*": (0, 0),
}
# What the exam tolerates, in the same form. Own memory has the class of the total it is part of, and the slowest piece in 100
# that of the slowest in 20.
EXAM = {
    "peak.*.cgroup MiB": (1.5, 0),
    "peak.*": (0.2, 0.02),
    "delay.pause p50 us": (1000, 0.1),
    "delay.*p50 us": (250, 0.1),
    "delay.*": (1000, 0.1),
    "idle.*wakeups": (0.5 * IDLE, 0),
    "idle.*cpu ms": (0.1 * IDLE, 0),
    "idle.empty.*MiB": (0.05, 0.01),
    "back.empty.after*": (0.05, 0.01),
    "idle.turn.*MiB": (0.1, 0.015),
    "back.turn.after*": (0.1, 0.015),
    "idle.long.*MiB": (0.1, 0.01),
    "back.long.after*": (0.1, 0.01),
    "back.*brought back MiB": (0.07, 0),
    "back.*request ms": (0.3, 0.2),
    "exit.* ms": (0.5, 0.1),
    "net.sent bytes/request": (0, 0.001),
}
REPORTED = ("*faults", "*switches", "back.*brought back own MiB", "net.tls resumed")
# Fewer syncs are as bad as more. A resumed handshake that got full counts there.
# What must not even happen once in a while. 1 pair beyond all of main's values makes it "rarely worse", and so does what
# happens to both but more often than chance allows.
NEVER = ("disk.answers told early", "disk.syncs", "disk.kept files", "exit.left processes", "left.* files", "left.* processes", "*connections")
BOTH_ARE_WORSE = {"disk.syncs"}


class Model(lab.Model):
    """lab.py's model, whose script may hold a function that makes an answer from the end of the request."""
    def __init__(self): self.greeted = {}; super().__init__()

    def answer(self, c, items, *say):
        return super().answer(c, items(self.reqs[-1][2].decode(errors="replace")) if callable(items) else items, *say)

    def joined(self, c):
        """Notes the bytes of the handshake, which are all that came so far but what is still unread.
        The first request can arrive between the 2 questions, so it asks until none did."""
        came = None
        while came != (came := bytes_in(c)): unread = struct.unpack("i", fcntl.ioctl(c, termios.FIONREAD, bytes(4)))[0]
        self.greeted[c] = came - unread
        super().joined(c)

    def drop(self):
        for c in self.conns:
            with contextlib.suppress(OSError): c.shutdown(socket.SHUT_RDWR)


class Lab(lab.Lab):
    strace_options = ("-yy", "-s", "0", "-e", "trace=network,desc,fsync,fdatasync,sync,syncfs,sync_file_range,msync,rename,renameat,renameat2,unlink")
    group = None

    def __init__(self, binary, seed):
        super().__init__(argparse.Namespace(binary=binary, seed=f"limits {seed}", pace=False, prof=None, strace=None, nopin=False))
        sockets = self.model.sockets; self.model = Model(); self.model.sockets = sockets

    def before(self):
        super().before()
        resource.setrlimit(resource.RLIMIT_NOFILE, FILES)
        if self.group: (self.group / "cgroup.procs").write_text("0")

    def open(self):
        x = self.start(); x.new(); return x

    def close(self): shutil.rmtree(self.dir, ignore_errors=True)


def every_tool(l, size=5000):
    """A turn with every tool that does not wait for the user."""
    def task(name):
        def items(body):
            nonlocal id
            if found := re.search(r"Started background command ([\w-]+)", body): id = found[1]
            return [{"call": name, "args": {"taskId": id}}]
        return items
    id, path = None, f"src/new/{l.rng.getrandbits(30)}.rs"
    return [
        [{"think": l.text(150)}, l.grep(), {"call": "find", "args": {"pattern": "*.rs"}}, {"call": "ls", "args": {"path": "src"}}],
        [l.read(), l.read()],
        [{"call": "todo_write", "args": {"todos": [{"content": "Look", "status": "in_progress"}]}}],
        [l.edit()],
        [{"call": "write", "args": {"path": path, "content": l.code(size)}}],
        [l.bash("echo out; sleep 0.05; wc -c src/big.rs")],
        [{"call": "bash", "args": {"command": "echo begun; exec sleep 300", "background": True}}],
        task("bash_output"), task("bash_stop"),
        [{"text": l.text(600)}],
    ]


# The memory of a process.

def rollup(pid):
    """(total, own) in MiB. `total` counts each page of a file whole, since nobody shares this copy of the binary."""
    t = Path(f"/proc/{pid}/smaps_rollup").read_text()
    kib = lambda k: int(re.search(rf"^{k}:\s+(\d+)", t, re.M)[1])
    return (kib("Rss") + kib("Swap")) / 1024, (kib("Anonymous") + kib("Swap")) / 1024


def trace_pages(pids):
    for name, value in ("tracing_on", 0), ("trace_clock", "mono"), ("trace", ""), ("buffer_size_kb", 16384), ("options/event-fork", 1), ("set_event_pid", " ".join(map(str, pids))), ("events/kmem/rss_stat/enable", 1), ("tracing_on", 1): (TRACING / name).write_text(str(value))


def traced_peak(pids, now=()):
    """(total, own) in MiB at their highest, of the process with these threads. `now` is what it held at first, in bytes.
    The kernel writes an event for each change of a process's page counts, so the maximum is exact."""
    (TRACING / "tracing_on").write_text("0")
    assert all("overrun: 0" in f.read_text() for f in TRACING.glob("per_cpu/cpu*/stats")), "the trace lost events"
    event = re.compile(r"-(\d+)\s.*(?:rss_stat: mm_id=(\d+) curr=(\d) type=(\w+) size=(-?\d+)B|(climb begins))")
    found = [m.groups() for m in map(event.search, open(TRACING / "trace")) if m]
    # Before its program starts, a process has the memory of this one.
    mm = [f[1] for f in found if f[0] in pids and f[2] == "1"][-1:]
    now = collections.Counter(now); own = now["MM_ANONPAGES"] + now["MM_SWAPENTS"]; total = now.total()
    for _, id, _, kind, size, begins in found:
        if begins: total = own = 0
        elif [id] == mm: now[kind] = int(size)
        else: continue
        own, total = max(own, now["MM_ANONPAGES"] + now["MM_SWAPENTS"]), max(total, now.total())
    return total / 2**20, own / 2**20


def watched(x, act):
    """Lets cielR `act`, and returns by how much its memory grew meanwhile, at its peak, how many page faults that took, and
    what `act` returns."""
    count = faults(x.pid)
    if Peak.traced:
        status = Path(f"/proc/{x.pid}/status").read_text()
        kinds = {"RssAnon": "MM_ANONPAGES", "RssFile": "MM_FILEPAGES", "RssShmem": "MM_SHMEMPAGES", "VmSwap": "MM_SWAPENTS"}
        now = {kind: int(re.search(rf"^{name}:\s+(\d+)", status, re.M)[1]) * 1024 for name, kind in kinds.items()}
        trace_pages(threads(x.pid)); result = act(); most = traced_peak(threads(x.pid).keys(), now)
        before = sum(now.values()) / 2**20, (now["MM_ANONPAGES"] + now["MM_SWAPENTS"]) / 2**20
    else:
        p = Peak(None); before = rollup(x.pid); p.sample(x); result = act(); most = p.sampled()
    return [m - b for m, b in zip(most, before)], faults(x.pid) - count, result


class Peak:
    """The peak of the process that `start` starts, between `begin` and `end`."""
    traced = os.access(TRACING / "events/kmem/rss_stat/enable", os.W_OK)
    grouped = os.access(CGROUP / "cgroup.procs", os.W_OK)

    def __init__(self, l):
        self.l, self.reset, self.samples, self.done = l, None, [], threading.Event()
        if l and self.traced: trace_pages([threading.get_native_id()])
        if l and self.grouped:
            l.group = CGROUP / f"peak-{time.monotonic_ns()}"; l.group.mkdir()

    def begin(self, x):
        """Counts from here on. Without it the peak has the whole life of the process."""
        if self.traced: (TRACING / "trace_marker").write_text("climb begins")
        if self.grouped:
            self.reset = open(self.l.group / "memory.peak", "r+")
            with contextlib.suppress(OSError): self.reset.write("0\n"); self.reset.flush()
        if not self.traced: self.sample(x)

    def sample(self, x):
        def run():
            with contextlib.suppress(OSError, TypeError):
                while not self.done.is_set(): self.samples.append(rollup(x.pid)); time.sleep(0.0005)
        self.thread = threading.Thread(target=run, daemon=True); self.thread.start()

    def sampled(self):
        self.done.set(); self.thread.join()
        return tuple(max(s[i] for s in self.samples) for i in (0, 1))

    def end(self, x):
        out = {}
        total, own = traced_peak([str(x.pid)]) if self.traced else self.sampled()
        out |= {"total MiB": total, "own MiB": own}
        if self.grouped:
            source = self.reset or open(self.l.group / "memory.peak")
            source.seek(0); out["cgroup MiB"] = int(source.read()) / 2**20; source.close()
        x.end()
        if self.grouped:
            for _ in range(100):
                with contextlib.suppress(OSError): self.l.group.rmdir(); break
                time.sleep(0.01)
            self.l.group = None
        return out


def peak(l, long):
    big = "src/huge.rs"; l.files[big] = l.code(4_000_000); (l.dir / "work" / big).write_text(l.files[big])
    old = l.files[big].splitlines(True)[45_000]
    edit_huge = {"call": "edit", "args": {"path": big, "edits": [{"oldText": old, "newText": l.code(120)}]}}
    # Several edits in 1 answer end sooner than the client reads their lines, each of which holds the file twice.
    many = "src/many.rs"; l.files[many] = l.code(1_000_000); (l.dir / "work" / many).write_text(l.files[many])
    edits = [{"call": "edit", "args": {"path": many, "edits": [{"oldText": line, "newText": l.code(120)}]}} for line in l.files[many].splitlines(True)[2000:18000:2000]]
    phases = {
        "start": None,
        "coding": lambda x: (x.turn(coding(l)), x.turn(every_tool(l))),
        "output": lambda x: x.turn([[l.bash("seq 1 2500000")], [{"text": "ok"}]]),
        "file": lambda x: x.turn([[{"call": "read", "args": {"path": big, "offset": 9000, "limit": 900}}], [edit_huge], [{"text": "ok"}]]),
        "edits": lambda x: x.turn([edits, [{"text": "ok"}]]),
        "images": lambda x: x.turn(small(l), images=3),
        "resume": lambda x: (x.resume(long), x.turn(small(l))),
        "compact": lambda x: x.turn([[{"text": l.text(3000)}]], text="/compact"),
    }
    out, home, whole = {}, l.dir / "home", l.dir / "whole"
    for name, play in phases.items():
        if name == "compact": shutil.copytree(home, whole)
        p = Peak(l); x = l.start()
        if name not in ("start", "resume", "compact"): x.new()
        if name == "compact": x.resume(long); x.turn(small(l))
        if play: time.sleep(0.1); p.begin(x); play(x)
        else:
            if not p.traced: p.sample(x)
            x.new()
        time.sleep(0.02)
        out |= {f"peak.{name}.{k}": v for k, v in p.end(x).items()}
    # The parts after this one need the long thread as it was.
    shutil.rmtree(home); whole.rename(home)
    for file in big, many: l.files.pop(file); (l.dir / "work" / file).unlink()
    return out


class Paced(lab.Model):
    """A server in a process of its own that sends 1 text in pieces at planned times, and notes when each left."""
    PATTERNS = {"pace": (1000, 1, 0.004), "burst": (40, 25, 0.1), "pause": (50, 4, 0.15)}  # Groups, pieces in each, seconds between.

    def accept(self): pass

    def fork(self, l):
        self.pieces = [f"{l.rng.choice(lab.W)[:5]} " for _ in range(100 + sum(n * k for n, k, _ in self.PATTERNS.values()))]
        self.notes = l.dir / "left.json"
        self.pid = os.fork()
        if self.pid: return
        try: os.sched_setaffinity(0, SERVER); self.script = [[{"text": "warm"}], ()]; super().accept()
        finally: os._exit(1)

    def answer(self, c, items, *say):
        """The first answer is short, so that a client with a WebSocket has it open for the second."""
        if items: return super().answer(c, items, *say)
        frame = lab.message_of if say else lab.frame
        text = "".join(self.pieces)
        first, *_, last, done, completed = lab.events([{"text": text}], 1)
        added = {"type": "response.output_item.added", "output_index": 0, "item_id": "i1_0", "item": {**done["item"], "content": []}}
        for ev in first, added: c.sendall(frame(ev))
        frames, left, kinds = [frame({**last, "delta": p}) for p in self.pieces], [], []
        at, i = time.monotonic() + 0.05, 0
        for name, (groups, size, wait) in {"warm": (100, 1, 0.004), **self.PATTERNS}.items():
            for _ in range(groups):
                at += wait
                if (rest := at - time.monotonic()) > 0: time.sleep(rest)
                for n in range(size):
                    left.append(time.monotonic()); c.sendall(frames[i]); i += 1
                    # After a pause only the first piece counts. The others come at a real pace.
                    kinds.append(name if name != "pause" or n == 0 else "warm")
                    if name == "pause" and n < size - 1: time.sleep(0.004)
        time.sleep(0.05)
        self.notes.write_text(json.dumps([left, kinds]))
        for ev in done, completed: c.sendall(frame(ev))
        return "", []


def delay(l, _):
    usual, l.model = l.model, Paced(); l.model.sockets = usual.sockets; l.model.fork(l)
    mine = os.sched_getaffinity(0)
    try:
        x = l.open(); x.ask([]); x.wait(); time.sleep(0.2)
        fd = x.p.stdout.fileno(); os.set_blocking(fd, False); x.p.stdout.read(); os.set_blocking(fd, True)
        os.sched_setaffinity(0, CLIENT & mine or mine)
        x.ask([]); got = []
        end = re.compile(rb'"id":%d[,}]' % x.id)
        while not got or not end.search(got[-1][1][-4000:]):
            data = os.read(fd, 1 << 20); got.append((time.monotonic(), data))
            assert data, "cielR ended in the middle of the text"
        x.end()
        left, kinds = json.loads(l.model.notes.read_text())
    finally:
        os.sched_setaffinity(0, mine); os.kill(l.model.pid, signal.SIGKILL); os.waitpid(l.model.pid, 0)
        pieces, l.model = l.model.pieces, usual
    shown, had, rest = [], 0, b""  # How many characters of the text the client had, and when.
    for at, data in got:
        *lines, rest = (rest + data).split(b"\n")
        for line in lines:
            u = json.loads(line).get("params", {}).get("update", {})
            if u.get("sessionUpdate") == "agent_message_chunk": had += len(u["content"]["text"]); shown.append((had, at))
    assert had == sum(map(len, pieces)), "the client did not get the whole text"
    delays, due, i = collections.defaultdict(list), 0, 0
    for piece, sent, kind in zip(pieces, left, kinds):
        due += len(piece)
        while shown[i][0] < due: i += 1
        delays[kind].append((shown[i][1] - sent) * 1e6)
    out = {}
    for kind in Paced.PATTERNS:
        d = sorted(delays[kind])
        out |= {f"delay.{kind} p{p} us": d[min(len(d) - 1, len(d) * p // 100)] for p in (50, 95, 99)}
    return out


# Idle time and what comes after it.

def threads(pid):
    out = {}
    for task in Path(f"/proc/{pid}/task").iterdir():
        with contextlib.suppress(OSError):
            status = (task / "status").read_text()
            out[task.name] = int((task / "schedstat").read_text().split()[2]), sum(map(int, re.findall(r"ctxt_switches:\s+(\d+)", status)))
    return out


def children(pid): return [c for t in Path(f"/proc/{pid}/task").iterdir() for c in (t / "children").read_text().split()]


def faults(pid):
    f = Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split(); return int(f[7]) + int(f[9])


def held(pid): return {"files": len(os.listdir(f"/proc/{pid}/fd")), "threads": len(threads(pid)), "processes": len(children(pid))}


class Idler:
    """1 thread that did something, idles, and goes on."""
    def __init__(self, l, long, case, idle):
        self.l, self.case, opened = l, case, l.model.opened
        self.x = x = l.open() if case != "long" else l.start()
        if case == "turn": x.turn(coding(l)); x.turn(every_tool(l))
        if case == "long": x.resume(long)
        script, text = small(l), l.text(250)
        self.step = (lambda: x.turn(script, text=text)) if case != "empty" else lambda: x.call("session/set_config_option", {"sessionId": x.sid, "configId": "mode", "value": "full"})
        self.step(); self.again = watched(x, self.step)
        time.sleep(1)
        self.left = held(x.pid) | {"connections": l.model.opened - opened}
        self.cpu, self.threads = x.cpu(), threads(x.pid)
        # While this one idles, others are still being started or go on, so a timer looks when its time is over.
        self.timer = threading.Timer(idle, self.look); self.timer.start()

    def look(self):
        x = self.x
        self.seen = x.cpu(), threads(x.pid), held(x.pid), rollup(x.pid)

    def go_on(self):
        x, l = self.x, self.l
        self.timer.join()
        cpu, now, left, memory = self.seen
        # A thread that is gone woke up at least once more, to end.
        woke, switched = (sum(now[t][i] - self.threads.get(t, (0, 0))[i] for t in now) + len(self.threads.keys() - now) for i in (0, 1))
        out = {f"idle.{self.case}.{k}": v for k, v in {"wakeups": woke, "switches": switched, "cpu ms": cpu - self.cpu, "total MiB": memory[0], "own MiB": memory[1]}.items()}
        grown, count, times = watched(x, self.step)
        if self.case == "empty": times = x.turn(small(l))
        time.sleep(0.5); after = rollup(x.pid)
        step = {"brought back MiB": grown[0] - self.again[0][0], "brought back own MiB": grown[1] - self.again[0][1], "brought back faults": count - self.again[1],
                "request ms": (times[1] - times[0]) * 1000, "after total MiB": after[0], "after own MiB": after[1]}
        out |= {f"back.{self.case}.{k}": v for k, v in step.items()}
        if self.case == "turn":
            out |= {f"left.after turn {k}": v for k, v in self.left.items()} | {f"left.after idle {k}": v for k, v in left.items()}
        x.end()
        return out


def outlived():
    """Counts the processes that lost their parent, came to this one and still run, and kills them."""
    time.sleep(0.02); running = 0
    for pid in map(int, children(os.getpid())):
        with contextlib.suppress(OSError):
            # One that cielR killed can be waiting for its parent to notice.
            running += Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()[0] not in "ZX"
            os.kill(pid, signal.SIGKILL); os.waitpid(pid, 0)
    return running


def leave(l, _):
    out, left, slowest = {}, 0, 0
    for case in "idle", "background", "stream", "command":
        for way in "eof", "term":
            times = []
            for _ in range(3):
                x = l.open()
                if case in ("idle", "background"):
                    x.turn([[{"call": "bash", "args": {"command": "exec sleep 300", "background": True}} if case == "background" else l.read()], [{"text": "ok"}]]); time.sleep(0.3)
                else:
                    l.model.piece = 0.004
                    x.ask([[{"text": l.text(3000)}]] if case == "stream" else [[l.bash("sleep 300; echo")], [{"text": "ok"}]])
                    seen = b'"agent_message_chunk"' if case == "stream" else b'"in_progress"'
                    while seen not in x.p.stdout.readline(): pass
                    time.sleep(0.1)
                gone = os.pidfd_open(x.pid)
                # The rest of its output must not hold it up.
                threading.Thread(target=x.p.stdout.read, daemon=True).start()
                at = time.monotonic()
                x.p.stdin.close() if way == "eof" else x.p.send_signal(signal.SIGTERM)
                ended = select.poll(); ended.register(gone, select.POLLIN)
                assert ended.poll(20_000), "cielR did not exit within 20 s"
                times.append((time.monotonic() - at) * 1000)
                os.close(gone); x.p.wait(); l.model.piece = 0
                if way == "term": x.p.stdin.close()
                left += outlived()
            out[f"exit.{case} {way} ms"] = statistics.median(times); slowest = max(slowest, *times)
    return out | {"exit.slowest of 24 ms": slowest, "exit.left processes": left}


# What strace sees: the network and the disk.

def files(folder): return {p: p.stat().st_size for p in folder.rglob("*") if p.is_file()}


def bytes_in(c): return struct.unpack_from("Q", c.getsockopt(socket.IPPROTO_TCP, socket.TCP_INFO, 256), 128)[0]


def session(l):
    """Every tool, a dropped connection and a second turn. Returns the requests it took, the client's pipe and all its lines."""
    m = l.model; reqs, m.piece = len(m.reqs), 0.004
    try:
        x = l.open(); pipe = f"pipe:[{os.fstat(x.p.stdout.fileno()).st_ino}]"
        x.turn(every_tool(l, 600)); m.drop(); time.sleep(0.2); x.turn(small(l)); time.sleep(0.3); x.end()
    finally: m.piece = 0
    return len(m.reqs) - reqs, pipe, x.lines + x.p.stdout.readlines()


def trace(l, _):
    m, log = l.model, l.dir / "strace"
    # Not under strace, because whether cielR opens another connection depends on its speed.
    conns, opened = len(m.conns), m.opened; reqs, *_ = session(l); new = m.conns[conns:]
    out = {"net.sent bytes/request": sum(bytes_in(c) - m.greeted[c] for c in new) / reqs, "net.connections": m.opened - opened,
           "net.tls full": sum(not c.session_reused for c in new), "net.tls resumed": sum(bool(c.session_reused) for c in new)}
    homes = [l.dir / "home", l.dir / "user"]; old = {p for h in homes for p in files(h)}
    l.a.strace = str(log)
    try: reqs, pipe, lines = session(l)
    finally: l.a.strace = None
    seen = calls(log, str(l.dir / "home"), pipe, lines)
    new_files = {p: n for h in homes for p, n in files(h).items() if p not in old}
    elsewhere = [p for p in seen.pop("made") if not p.startswith((str(l.dir), "/dev/", "/proc/")) and os.path.exists(p)]
    out |= {f"net.{k}/request": seen.pop(k) / reqs for k in ("sends", "receives")}
    return out | {f"disk.{k}": v for k, v in seen.items()} | {"disk.kept files": len(new_files) + len(elsewhere), "disk.kept bytes": sum(new_files.values())}


def calls(log, home, pipe, lines):
    """Reads cielR's own calls out of the strace log, without those of its commands."""
    counts, own, begun, commands = collections.Counter(), None, {}, set()
    shown, dirty, told, safe, made = 0, collections.Counter(), [], collections.defaultdict(list), set()
    call = re.compile(r"(\w+)\((?:(\d+)<((?:TCP(?:v6)?:)?[^>]*(?:->[^>]*)?)>)?.*= (-?\d+)(?:<([^>]*)>)?")
    for line in open(log, errors="replace"):
        pid, _, text = line.split(maxsplit=2)
        own = own or pid
        # A command's process runs another program. Until then it is a copy of cielR that only prepares that.
        if text.startswith("execve(") and pid != own: commands.add(pid)
        if pid in commands: continue
        # A write counts from its begin and a sync from its end, so what overlaps counts as told early.
        if text.startswith("write") and f"<{pipe}>" in text[:60]: begun[pid, "dirty"] = set(dirty)
        if text.endswith("<unfinished ...>\n"): begun[pid] = text[:-len("<unfinished ...>\n")]; continue
        if text.startswith("<... "): text = begun.pop(pid, "") + text.partition("resumed>")[2]
        if not (found := call.match(text)): continue
        name, path, result, opened = found[1], found[3] or "", int(found[4]), found[5]
        if path.startswith("TCP"):
            counts["sends"] += name in ("write", "writev", "sendto", "sendmsg", "sendmmsg", "sendfile")
            counts["receives"] += name in ("read", "readv", "recvfrom", "recvmsg", "recvmmsg")
        elif result < 0: continue
        elif name in ("write", "writev", "pwrite64", "pwritev", "pwritev2", "sendfile", "copy_file_range"):
            if path == pipe: shown += result; told.append((shown, begun.pop((pid, "dirty"), set())))
            elif path.startswith(home): counts["bytes"] += result; dirty[path] += result
        elif name in ("fsync", "fdatasync", "syncfs", "sync", "sync_file_range", "msync"):
            counts["syncs"] += 1; safe[path].append((dirty.pop(path, 0), shown))
        elif name in ("open", "openat", "creat") and "O_CREAT" in text and opened: made.add(opened)
    early, end, n = collections.Counter(), 0, 0
    for line in lines:
        end += len(line)
        while told[n][0] < end: n += 1
        message = json.loads(line); update = message.get("params", {}).get("update", {}).get("sessionUpdate", "")
        # A file that cielR never syncs, such as a command's output, promises nothing.
        if told[n][1] & safe.keys(): early["answers"] += "result" in message; early["calls"] += update.startswith("tool_call")
    for path in safe: safe[path].append((dirty[path], shown))
    parts = [part for path in safe for part in safe[path]]
    late = sum(n * at for n, at in parts) / sum(n for n, _ in parts) / 1000
    return {**{k: counts[k] for k in ("sends", "receives", "bytes", "syncs")}, "answers told early": early["answers"], "calls told early": early["calls"], "KB told before a byte is safe": late, "made": made}


PARTS = {"peak": peak, "delay": delay, "exit": leave, "trace": trace}


def play(binaries, rounds, only, out, idle, seed):
    ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)  # PR_SET_CHILD_SUBREAPER, for `outlived`.
    threading.excepthook = lambda e: None if issubclass(e.exc_type, (OSError, ValueError)) else threading.__excepthook__(e)
    sys.setswitchinterval(0.0002)
    resource.setrlimit(resource.RLIMIT_NOFILE, (FILES[1], FILES[1]))
    labs, idlers, ready = [], [], []
    def note(name, round, part, run):
        try: result = run()
        except (Exception, SystemExit) as e: result = f"{type(e).__name__}: {e}"[:600]; print("FAILED", name, round, part, result, file=sys.stderr, flush=True)
        with open(out, "a") as f: f.write(json.dumps({"binary": name, "round": round, "part": part, "result": result}) + "\n")
    try:
        for r in range(rounds):
            for name, path in list(binaries.items())[::-1 if r % 2 else 1]:
                l = Lab(path, seed + r); labs.append(l)
                b = l.open(); lab.build_long(l, b, 30); b.end()
                for part, run in PARTS.items():
                    if not only or part in only: note(name, r, part, lambda: run(l, b.sid))
                    # Whatever a part used up, the next one starts from the same state with every binary.
                    l.rng = random.Random(f"{seed + r} {part}")
                    for c in l.model.conns: c.close()
                    l.model.conns.clear(); l.model.greeted.clear()
                ready.append((name, r, l, b.sid))
                print(f"round {r + 1} of {rounds}: {name} played", file=sys.stderr, flush=True)
        # Only now, because `outlived` would take them for leftovers.
        for name, r, l, long in ready if not only or "idle" in only else []:
            for case in "empty", "turn", "long": idlers.append((name, r, case, Idler(l, long, case, idle)))
        for name, r, case, i in idlers: note(name, r, f"idle {case}", lambda: i.go_on())
    finally:
        for l in labs: l.close()


# The verdict.

def needed(pairs):
    """How many of the pairs may disagree with a direction, or None when chance alone could make all agree."""
    chance, against = 0.0, -1
    while (chance := chance + math.comb(pairs, against + 1) / 2**pairs) < 1e-4: against += 1
    return against if against >= 0 else None


def like(key, patterns): return next((p for p in patterns if fnmatch.fnmatchcase(key, p)), None)


def verdict(key, base, differences):
    against = needed(len(differences))
    if against is None: return "?"
    def beyond(limits):
        absolute, share = limits[like(key, limits)]; limit = max(absolute, share * abs(base))
        d = sorted(differences); more, less = d[against] > limit, d[-1 - against] < -limit
        if key in BOTH_ARE_WORSE: more = more or less
        return more, less, statistics.median(d) > limit
    exam = like(key, EXAM) is not None
    more, less, likely = beyond(EXAM if exam else STEPS)
    if more: return "worse"
    if exam:
        if likely: return "open"
        more, less, _ = beyond(STEPS)
        if more: return "a bit"
    return "better" if less else ""


def oftener(a, b):
    """Whether b is above the usual value of a more often than chance allows, by Fisher's exact test."""
    usual = statistics.median_low(a); x, y = (sum(v > usual for v in vs) for vs in (a, b))
    chance = sum(math.comb(len(b), k) * math.comb(len(a), x + y - k) for k in range(y, min(len(b), x + y) + 1)) / math.comb(len(a) + len(b), x + y)
    return chance < 0.01


def table(sources, every):
    values, names, failed = collections.defaultdict(dict), [], []
    for source in sources:
        for line in open(source):
            x = json.loads(line)
            if x["binary"] not in names: names.append(x["binary"])
            if isinstance(x["result"], str): failed.append(f"FAILED {source} {x['binary']} round {x['round']} {x['part']}: {x['result']}"); continue
            for key, value in x["result"].items(): values[key, x["binary"]][source, x["round"]] = value
    base = "main" if "main" in names else names[0]
    keys = list(dict.fromkeys(k for k, _ in values))
    print(*failed, sep="\n", end="\n" if failed else "")
    for name in (n for n in names if n != base):
        rows, worse = [], []
        for key in keys:
            a, b = values[key, base], values[key, name]
            both = [p for p in a if p in b]
            if not both: continue
            d = [b[p] - a[p] for p in both]; m = statistics.median(a[p] for p in both)
            says = "reported" if like(key, REPORTED) else verdict(key, m, d)
            if not says and like(key, NEVER) and (max(b.values()) > max(a.values()) or oftener(a.values(), b.values())): says = "rarely worse"
            change = statistics.median(d); s = sorted(d); cut = len(s) // 10
            row = f"{key:38}{m:12.3f}{statistics.median(b[p] for p in both):12.3f}{change:+12.3f}" + (f"{100 * change / abs(m):+9.1f}%" if m else " " * 10) + f"{f'{s[cut]:+.3f} to {s[-1 - cut]:+.3f}':>26}  {says}"
            rows.append((says, row))
            if says == "worse": worse.append(row)
        pairs = len({p for k in keys for p in values[k, name]})
        print(f"\n== {name} against {base}, {pairs} pairs: {len(worse)} of {len(rows)} numbers are worse" + ("" if needed(pairs) is not None else ". Too few pairs for a verdict"))
        print(f"{'':38}{base[:11]:>12}{name[:11]:>12}{'change':>12}{'':10}{'8 of 10 changes':>26}")
        print(*worse, sep="\n", end="\n" if worse else "")
        for title, wanted in ("open", ("open", "rarely worse")), ("within the exam's tolerance", ("a bit",)), ("other", ("better", "?", *([""] if every else []))), ("only reported", ("reported",)):
            if part := [row for says, row in rows if says in wanted]: print(f"  -- {title}", *part, sep="\n")
    return bool(failed)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("files", nargs="+"); p.add_argument("--table", action="store_true"); p.add_argument("--all", action="store_true", help="show numbers without a verdict too")
    p.add_argument("--rounds", type=int, default=6); p.add_argument("--only", default=""); p.add_argument("--out", default="limits.jsonl")
    p.add_argument("--idle", type=float, default=IDLE); p.add_argument("--seed", type=int, default=1, help="the seed of the first round")
    a = p.parse_args()
    if a.table: sys.exit(table(a.files, a.all))
    names = ["main", *(Path(f).name if Path(f).name not in ("main", "cielr") else f"candidate{i or ''}" for i, f in enumerate(a.files[1:]))]
    Path(a.out).unlink(missing_ok=True)
    play(dict(zip(names, a.files, strict=True)), a.rounds, a.only.split(",") if a.only else [], a.out, a.idle, a.seed)
    sys.exit(table([a.out], True))


if __name__ == "__main__":
    main()
