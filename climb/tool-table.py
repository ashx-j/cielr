"""tool-table.py: what 1 tool call costs, from the last byte of the model's answer to the first byte of the next request.
`bash climb/ci/run.sh tools` plays all of it on GitHub's runners, in the folders that folders.sh makes.

  tool-table.py play <label>=<binary>,... <folder> <out.jsonl> [--tools read,ls] [--rounds 15] [--cold 3] [--trace perf-folder] [--pipes]
  tool-table.py steps <out.jsonl>...       reads what `play --trace` kept, and adds the steps
  tool-table.py table <out.jsonl>...       prints the table
  tool-table.py waits <out.jsonl>...       prints each wait for a woken thread, from the same steps

`play` drives cielR over ACP on sockets, as Ciel does, against lab.py's fake provider, on no fixed CPU, with its home on a disk. Each turn has 1 answer with
1 or 4 calls. It measures the shipped binary from outside, so nothing slows it down. `--trace` needs root's perf and a binary with
symbols and frame pointers, and runs perf beside it. Its times are longer, so take only the shares from it.
Steps are parts of the critical path: from the next request back to the answer, over the thread that woke the one that waited."""
import argparse, bisect, collections, gzip, json, os, random, re, statistics as st, subprocess, sys, time
from pathlib import Path
import lab

TOOLS = "read", "ls", "grep", "find", "write", "edit", "bash"
ROOT = ["sudo"] if os.getuid() else []


def files(folder):
    """The folder's text files of a usual size, always in the same order."""
    out = subprocess.run(["find", folder, "-type", "f", "-size", "+3k", "-size", "-40k", "(", "-name", "*.rs", "-o", "-name", "*.js", "-o", "-name", "*.ts", "-o", "-name", "*.md", ")", "-not", "-path", "*/.git/*", "-not", "-path", "*/target/*"], capture_output=True, text=True).stdout.split("\n")
    out = sorted(f for f in out if f)
    random.Random(1).shuffle(out)
    return out


class Calls:
    """Makes the arguments of each call. No 2 rounds of a play name the same file, and every binary gets the same ones."""
    def __init__(self, folder):
        self.folder, self.files, self.n = Path(folder), files(folder), 0

    def next(self): self.n += 1; return self.files[self.n % len(self.files)]

    def make(self, tool):
        f = self.next()
        if tool in ("read", "ls"):  # An earlier cold call took it out of the page cache.
            Path(f).read_bytes(); [e.stat(follow_symlinks=False) for e in os.scandir(Path(f).parent)]
        if tool == "read": args = {"path": f}
        elif tool == "ls": args = {"path": str(Path(f).parent)}
        elif tool == "grep": args = {"pattern": f"nothing_has_this_{self.n}", "literal": True}
        elif tool == "find": args = {"pattern": f"nothing_{self.n}*.xyz"}
        elif tool == "write": (self.folder / f"tool-table-{self.n}.txt").unlink(missing_ok=True); args = {"path": str(self.folder / f"tool-table-{self.n}.txt"), "content": "one line of text in a new file\n" * 160}
        elif tool == "bash": args = {"command": "true"}
        else:
            p = self.folder / f"tool-table-edit-{self.n}.txt"
            p.write_text("".join(f"line {i} of a file that gets an edit\n" for i in range(300)))
            args = {"path": str(p), "edits": [{"oldText": "line 150 of", "newText": "row 150 of"}]}
        return {"call": tool, "args": args}

    def clean(self):
        for p in self.folder.glob("tool-table-*"): p.unlink()


class Model(lab.Model):
    """Notes the clocks around the last bytes of an answer with calls and the first ones of the request after it."""
    window, pid = None, None

    def joined(self, c):
        super().joined(c); usual = c.makefile
        def makefile(*a):
            f = usual(*a); line = f.readline
            class Reader:
                def __getattr__(_, name): return getattr(f, name)
                def readline(_, *b):
                    got = line(*b)
                    if got.startswith(b"POST"): self.first = time.monotonic()
                    return got
            return Reader()
        c.makefile = makefile

    def look(self):
        """CPU ms, page faults (small, from the disk), and how often its threads gave up a CPU or lost it."""
        stat = Path(f"/proc/{self.pid}/stat").read_text().rpartition(")")[2].split(); switches = [0, 0]
        for task in Path(f"/proc/{self.pid}/task").iterdir():
            try: found = re.findall(r"ctxt_switches:\s+(\d+)", (task / "status").read_text())
            except OSError: continue
            switches = [a + int(b) for a, b in zip(switches, found)]
        return [time.clock_gettime_ns((~self.pid << 3) | 2) / 1e6, int(stat[7]), int(stat[9]), *switches]

    def answer(self, c, items):
        if w := self.window:
            w["first"] = self.first; time.sleep(0.004); w["after"] = self.look(); self.window = None; self.windows.append(w)
        *most, last = [lab.frame(e) for e in lab.events(items, len(self.reqs))]
        for ev in most: c.sendall(ev)
        if any("call" in i for i in items):
            time.sleep(0.01); w = {"before": self.look()}
            if self.cold: subprocess.run([*ROOT, "sh", "-c", "sync; echo 3 > /proc/sys/vm/drop_caches"], check=True); w["before"] = self.look()
            w["last"] = time.monotonic(); self.window = w
        c.sendall(last)


class Lab(lab.Lab):
    def __init__(self, binary, folder, pipes):
        super().__init__(argparse.Namespace(binary=binary, seed="table", pace=False, prof=None, strace=None, nopin=True, disk=True, socket=not pipes))
        self.model = Model(); self.model.windows, self.model.cold = [], False
        work = self.dir / "work"; import shutil; shutil.rmtree(work); self.folder = folder

    def start(self):
        x = Acp(self, [str(self.bin), "acp", "--route", "chatgpt"], {"HOME": str(self.dir / "user"), "CIELR_HOME": str((self.dir / "home").resolve()), "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "HTTPS_PROXY": f"http://127.0.0.1:{self.model.port}", "SSL_CERT_FILE": str(lab.CERTS / "bundle.pem")})
        self.model.pid = x.pid; return x


class Acp(lab.Acp):
    def __init__(self, l, cmd, env):
        # lab.py starts cielR in and names the folder `work` of the lab's own.
        (l.dir / "work").symlink_to(l.folder); super().__init__(l, cmd, env)

    def call(self, method, params):
        if "cwd" in params: params = {**params, "cwd": str(self.lab.folder)}
        return super().call(method, params)


def play(a):
    """Plays every binary in each round, and turns their order around in every other one, so that none has the better place."""
    if a.trace: subprocess.run([*ROOT, "perf", "record", "-q", "-a", "-e", "sched:sched_switch", "-o", f"{a.trace}/first.data", "sleep", "1"])  # The first start of perf is slow.
    folder = str(Path(a.folder).resolve()); calls = Calls(folder); binaries = [b.split("=", 1) for b in a.binary.split(",")]
    for tool in a.tools.split(","):
        for count in map(int, a.counts.split(",")):
            random.seed(1); played, perf = [], None
            for label, binary in binaries: l = Lab(binary, folder, a.pipes); x = l.start(); x.new(); x.turn([[{"text": "ok"}]], text="hello"); played.append((label, l, x))
            def once(round, cold, l, x):
                calls.n = round * count; script = [[calls.make(tool) for _ in range(count)], [{"text": "ok"}]]
                if tool in ("write", "edit"): os.sync()
                l.model.cold = cold; x.turn(script, text="go"); l.model.windows[-1] |= {"cold": cold, "round": round}
                results = [u["params"]["update"] for _, u in x.ups if u.get("params", {}).get("update", {}).get("sessionUpdate") == "tool_call_update"]; x.ups.clear()
                if any(r.get("status") == "failed" for r in results): print("FAILED", tool, json.dumps(results)[:500], file=sys.stderr)
            for _, l, x in played: once(0, False, l, x); l.model.windows.clear()  # Starts the pool's threads.
            data = Path(a.trace or "/") / f"{Path(folder).name}-{tool}-{count}"
            if a.trace: perf = trace([x.pid for _, _, x in played], data)
            for round, cold in enumerate([False] * a.rounds + [True] * a.cold, 1):
                for _, l, x in played[::1 if round % 2 else -1]: once(round, cold, l, x)
            program = [[[int(n, 16) for n in m.split()[0].split("-")] for m in Path(f"/proc/{x.pid}/maps").read_text().splitlines() if m.endswith(str(l.bin))] for _, l, x in played]
            if perf: perf.finish()
            for (label, l, x), maps in zip(played, program):
                windows = l.model.windows; x.end()
                with open(a.out, "a") as f:
                    f.write(json.dumps({"label": label, "folder": Path(folder).name, "tool": tool, "count": count, "pid": x.pid, "others": [y.pid for _, _, y in played if y is not x], "program": maps, "windows": windows, "trace": str(data) if a.trace else None}) + "\n")
                import shutil; shutil.rmtree(l.dir, ignore_errors=True); shutil.rmtree(l.disk, ignore_errors=True) if l.disk else None
            calls.clean(); print(tool, count, "played", file=sys.stderr, flush=True)


# The steps, from a trace.

def trace(pids, data):
    """Records the system calls, faults and switches of `pids` and what they start."""
    group = Path("/sys/fs/cgroup/tool-table"); run = lambda *c: subprocess.run([*ROOT, *c], check=True)
    run("mkdir", "-p", str(group))
    for pid in pids: subprocess.run([*ROOT, "tee", str(group / "cgroup.procs")], input=str(pid).encode(), check=True, stdout=subprocess.DEVNULL)
    ours = ["raw_syscalls:sys_enter/call-graph=fp,max-stack=20/", "raw_syscalls:sys_exit/call-graph=no/", "exceptions:page_fault_user/call-graph=no/"]
    all_ = ["sched:sched_switch/call-graph=no/", "sched:sched_waking/call-graph=no/", "sched:sched_wakeup_new/call-graph=no/"]
    p = subprocess.Popen([*ROOT, "perf", "record", "-q", "-a", "-k", "CLOCK_MONOTONIC", "-m", "8M", "-o", f"{data}.data", "-e", ",".join(ours + all_), "-G", ",".join(["tool-table"] * 3 + [""] * 3)])
    time.sleep(2.5)
    class Perf:
        def finish(self):
            time.sleep(0.2); subprocess.run([*ROOT, "pkill", "-INT", "-P", str(p.pid)] if ROOT else ["kill", "-INT", str(p.pid)]); p.wait()
            text = subprocess.Popen([*ROOT, "perf", "script", "-i", f"{data}.data", "--ns", "--no-inline", "-F", "comm,pid,tid,cpu,time,event,trace,ip,sym"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
            with gzip.open(f"{data}.gz", "wb", 1) as f:
                while part := text.stdout.read(1 << 20): f.write(part)
            run("rm", "-f", f"{data}.data")
    return Perf()


STEPS = {"parse": "read the answer from the socket and parse it", "dispatch": "the turn's loop and the thread pool", "wake": "a thread was woken and does not run yet", "paths": "path checks, private folders, approval, the notes on changed files",
         "work": "the tool itself, and for `bash` the start of its process", "command": "the command that `bash` runs", "log": "build and write the lines of the session log", "sync": "wait until the log is on the disk",
         "lines": "lines to the client", "request": "read the sign-in and the log, build and send the next request", "cpu wait": "all CPUs are busy", "other": "not known"}
# Which step a system call belongs to: the innermost function above it that one of these knows. `plain` cuts types out of its name.
OWNERS = [("sync", r"sync_data|LogWriter::sync|sync_dir"),
          ("request", r"^cielr::(http|auth)|BodyWriter|RequestBody|responses::(read_log|Client::(open|head|stored)|Reading|LogWindow)|LogFile::read|native::(bodies|Items)|native::Turn::request"),
          ("lines", r"^cielr::(acp|unread)"),
          ("paths", r"tools::(private|refuse_special|resolve)|^cielr::approvals|lands_in|leads_out|engine::changed|named_changes"),
          ("log", r"^cielr::session|engine::log|append_results|log_answer|output_record|Turn::(append|commit)|with_log"),
          ("work", r"^cielr::(tools|proc)|^std::process|^ignore|native::Turn::run_own"),
          ("parse", r"responses::(Client|Stream)|cielr::model"),
          ("dispatch", r"^cielr::(engine|main)")]
OWNERS = [(step, re.compile(p)) for step, p in OWNERS]
HANDOFF = {"futex", "epoll_pwait", "sched_yield"}
BY_NAME = {"fdatasync": "sync", "fsync": "sync", "preadv2": "request", "fadvise64": "request"}  # The last 2 read the log for the request.
NAMES = {}


def syscall(nr):
    if not NAMES:
        for h in "/usr/include/x86_64-linux-gnu/asm/unistd_64.h", "/usr/include/asm/unistd_64.h":
            if Path(h).exists(): NAMES.update((int(n), name) for name, n in re.findall(r"__NR_(\w+)\s+(\d+)", Path(h).read_text()))
    return NAMES.get(nr, str(nr))


def plain(frame):
    """`cielr::engine::native::Turn::run` for `<cielr::engine::native::Turn<..> as Trait>::run::<..>::{closure#0}`."""
    out, depth, start = [], 0, frame.startswith("<")
    for i, c in enumerate(frame):
        depth += (c == "<") - (c == ">" and frame[i - 1] != "-")
        if depth == 0 or (start and depth == 1): out.append(c)
        if start and depth == 0: start = False
    return re.sub(r" as [^>]*", "", "".join(out)).replace("<", "").replace(">", "").replace("::::", "::")


def owner(name, stack):
    if name in BY_NAME: return BY_NAME[name]
    stack = [plain(f) for f in stack]
    if name == "recvfrom" and any("poll_receive" in f for f in stack): return "parse"
    for frame in stack:
        for step, pattern in OWNERS:
            if pattern.search(frame): return step
    if name in HANDOFF: return "dispatch"
    # The compiler put the tool or the writer to the client into the start of its thread.
    if name == "write" and "std::fs::File::write_all" in stack: return "lines"
    # The pool wakes the main thread with a `write` of its own.
    return "dispatch" if name == "write" and not any("fs" in f for f in stack) else "work"


class Thread:
    def __init__(self): self.on, self.off, self.woken, self.calls, self.faults, self.pid = [], [], [], [], [], 0


def read_trace(path, others=()):
    """Every thread's times on and off a CPU, who woke it when, and its system calls as [enter, exit, name, step]. Leaves out the calls of the processes `others`."""
    threads, cache, head = collections.defaultdict(Thread), {}, re.compile(r"^\s*(.*?)\s+(-?\d+)/(\d+)\s+\[(\d+)\]\s+([\d.]+):\s+(\S+):\s(.*)$")
    event = None
    def done():
        if event and event[1] == "enter":
            key = (event[4], *event[3]); step = cache.get(key) or cache.setdefault(key, owner(event[4], event[3]))
            t = threads[event[0]]; t.calls.append([event[2], None, event[4], "lines" if event[5] else step, key[1:]])
    with gzip.open(path, "rt", errors="replace") as f:
        for line in f:
            if line[:1] == "\t" or not line.strip():
                if event and line.strip(): event[3].append(line.split(None, 1)[1].strip() if len(line.split(None, 1)) > 1 else "?") if not line.lstrip().startswith("ffffffff") else None
                continue
            m = head.match(line)
            if not m: continue
            done(); event = None
            comm, pid, tid, cpu, at, what, rest = m.groups(); tid, at = int(tid), float(at); t = threads[tid]; what = what.split(":")[-1].split("/")[0]
            if what in ("sys_enter", "sys_exit", "page_fault_user") and int(pid) in others: continue
            if what == "sys_enter": t.pid = int(pid); nr, fd = re.search(r"NR (-?\d+) \(([0-9a-f]+)", rest).groups(); name = syscall(int(nr)); event = (tid, "enter", at, [], name, fd == "1" and name in ("write", "writev", "sendto", "sendmsg"))
            elif what == "sys_exit":
                t.pid = int(pid)
                if t.calls and t.calls[-1][1] is None: t.calls[-1][1] = at
            elif what == "page_fault_user": m = re.search(r"address=(?:0x)?([0-9a-f]+)", rest); t.faults.append((at, int(m[1], 16) if m else 0))
            elif what == "sched_switch":
                m = re.search(r":(\d+) \[-?\d+\] (\S+) ==> .*:(\d+) \[", rest)
                prev, state, new = int(m[1]), m[2], int(m[3])
                threads[prev].off.append((at, state)); threads[new].on.append(at)
            else:
                m = re.search(r"(?: pid=|:)(\d+) ", rest); threads[int(m[1])].woken.append((at, tid, int(pid)))
    done(); return threads


def before(list_, at):
    """The last entry of `list_` at or before `at`."""
    i = bisect.bisect_right(list_, at, key=lambda x: x if isinstance(x, float) else x[0]); return list_[i - 1] if i else None


def spans(t, a, b, pid):
    """Splits the time from `a` to `b`, in which thread `t` ran, into (step, seconds). What it does before a system call belongs to it."""
    if t.pid != pid:  # Until its `execve` the new process is still cielR's code.
        exec_ = next((c[1] or b for c in t.calls if c[2] == "execve"), a)
        if exec_ > a: yield "work", min(exec_, b) - a
        if b > exec_: yield "command", b - max(exec_, a)
        return
    i, at = bisect.bisect_left(t.calls, a, key=lambda c: c[1] or c[0]), a
    while at < b:
        if i >= len(t.calls): yield "other", b - at; return
        enter, leave, name, step, _ = t.calls[i]; leave = leave or b
        if enter > at: yield step, min(enter, b) - at; at = min(enter, b)
        if at < b and leave > at: yield "dispatch" if name in HANDOFF else step, min(leave, b) - at; at = min(leave, b)
        i += 1


def path(threads, main, pid, start, end, waits=None):
    """Walks back from `end` in thread `main` to `start`, over who woke whom. Returns the seconds of each step, and adds each wait for a woken thread to `waits`."""
    out, tid, at = collections.Counter(), main, end
    for _ in range(100000):
        t = threads[tid]; on = before(t.on, at)
        if on is None or on <= start:
            for step, s in spans(t, start, at, pid): out[step] += s
            return out
        for step, s in spans(t, on, at, pid): out[step] += s
        off = before(t.off, on); woken = before(t.woken, on)
        if off and off[1].startswith("R"): out["cpu wait"] += on - max(off[0], start); at = off[0]
        elif woken and (not off or woken[0] >= off[0]):
            out["wake"] += on - max(woken[0], start); by = threads[woken[1]]
            if waits is not None: waits.add((tid, woken[0]))
            if woken[1] in threads and by.pid and woken[1] != tid and woken[1]: tid, at = woken[1], woken[0]
            elif off:  # The kernel woke it: a disk, a timer or the network.
                call = before(t.calls, off[0]); step = "command" if t.pid != pid else call[3] if call else "other"
                out[step] += woken[0] - max(off[0], start); at = off[0]
            else: return out
        elif off: out["other"] += on - max(off[0], start); at = off[0]
        else: return out
        if at <= start: return out
    return out


def steps(file):
    rows = [json.loads(l) for l in open(file)]
    for row in rows:
        if not row["trace"]: continue
        data = Path(file).parent / (Path(row["trace"]).name + ".gz"); threads = read_trace(data, row["others"]); pid = row["pid"]; print(data.name, row["label"], file=sys.stderr, flush=True)
        ours = [t for t in threads.values() if t.pid]; roles = {tid: "main" if tid == pid else "command" if t.pid != pid else "writer" if collections.Counter(c[3] for c in t.calls).get("lines", 0) * 3 > len(t.calls) else "pool" for tid, t in threads.items() if t.pid}
        for w in row["windows"]:
            main = threads[pid]
            # The request begins with the first bytes that go out on a socket other than the client's. A `write` of the main thread only wakes a thread.
            sent = next((c for c in main.calls if c[0] > w["last"] and c[2] in ("writev", "sendto", "sendmsg") and c[3] != "lines"), None)
            end = sent[1] if sent else w["first"]
            waits = set(); w["path"] = {k: v * 1e3 for k, v in path(threads, pid, pid, w["last"], end, waits).items()}; w["inside"] = (end - w["last"]) * 1e3
            cpu, calls, faults, names = collections.Counter(), collections.Counter(), 0, collections.Counter()
            for t in ours:
                own = [any(a <= f[1] < b for a, b in row["program"]) for f in t.faults if w["last"] <= f[0] <= end]; faults += len(own); w["own"] = w.get("own", 0) + sum(own)
                for on in t.on[max(0, bisect.bisect_left(t.on, w["last"]) - 1):]:
                    if on > end: break
                    i = bisect.bisect_right(t.off, on, key=lambda o: o[0]); off = t.off[i][0] if i < len(t.off) else end
                    if off <= w["last"]: continue
                    for step, s in spans(t, max(on, w["last"]), min(off, end), pid): cpu[step] += s * 1e3
                for c in t.calls[bisect.bisect_left(t.calls, w["last"], key=lambda c: c[0]):]:
                    if c[0] > end: break
                    step = "command" if t.pid != pid and not c[4] else "dispatch" if c[2] in HANDOFF else c[3]; calls[step] += 1; names[f"{step} {c[2]}"] += 1
            # Every wait of a woken thread: who, for how long, whether the next request waited for it, how long it had slept, and what woke it.
            w["waits"] = []
            for tid, t in threads.items():
                if tid not in roles: continue
                for at, waker, _ in t.woken:
                    if not w["last"] <= at <= end: continue
                    i = bisect.bisect_left(t.on, at); off = before(t.off, at)
                    if i == len(t.on) or t.on[i] > end: continue
                    call = before(threads[waker].calls, at) if waker in roles else None
                    names_ = [n for n in map(plain, call[4]) if n.startswith("cielr::") and "backtrace" not in n and "::acp::peer" not in n] if call else []
                    w["waits"].append([roles[tid], (t.on[i] - at) * 1e3, (tid, at) in waits, (at - off[0]) * 1e3 if off else None, roles.get(waker, "kernel"), " < ".join(re.sub(r"::\{closure#\d+\}", "", n.removeprefix("cielr::")) for n in names_[:2])])
            w |= {"cpu": dict(cpu), "calls": dict(calls), "faults": faults, "names": dict(names.most_common(25)), "wakes": sum(w["last"] <= x[0] <= end for t in ours for x in t.woken)}
    Path(file).write_text("".join(json.dumps(r) + "\n" for r in rows))



def table(paths):
    """What each call costs from outside, and below it the steps of the traced plays."""
    rows, order = {}, []
    for p in paths:
        for l in open(p):
            d = json.loads(l)
            for cold in (False, True):
                w = [x for x in d["windows"] if x["cold"] == cold]
                if w: rows[d["folder"], cold, d["count"], d["tool"], d["label"], bool(d["trace"])] = w
    for k in rows:
        if (k[0], k[1], k[2]) not in order: order.append((k[0], k[1], k[2]))
    labels = list(dict.fromkeys(k[4] for k in rows)); mid = lambda w, f: st.median(map(f, w))
    for where in order:
        folder, cold, count = where
        print(f"\n### `{folder}`, {'cold' if cold else 'warm'}, {count} call{'s' * (count > 1)} in the answer\n\n| Tool | Binary | Elapsed ms (middle half) | CPU ms | System calls | Switches | Page faults |\n| --- | --- | --- | --- | --- | --- | --- |")
        for tool in TOOLS:
            for label in labels:
                w, t = rows.get((*where, tool, label, False)), rows.get((*where, tool, label, True))
                if not w: continue
                ms = sorted((x["first"] - x["last"]) * 1e3 for x in w); d = lambda *i: mid(w, lambda x: sum(x["after"][j] - x["before"][j] for j in i)); big = d(2)
                calls = f"{mid(t, lambda x: sum(x.get('calls', {}).values())):.0f}" if t else "-"
                print(f"| {tool} | {label} | {st.median(ms):.2f} ({ms[len(ms) // 4]:.2f} to {ms[-1 - len(ms) // 4]:.2f}) | {d(0):.2f} | {calls} | {d(3, 4):.0f} | {d(1):.0f}{f' and {big:.0f} from the disk' if big else ''} |")
        if not any(k[:3] == where and k[5] for k in rows): continue
        used = [s for s in STEPS if any(x.get("path", {}).get(s, 0) > 0.02 for k, w in rows.items() if k[:3] == where and k[5] for x in w)]
        print(f"\nWhere the time goes, in ms of the traced plays:\n\n| Tool | Binary | {' | '.join(used)} | All |\n|{' --- |' * (len(used) + 3)}")
        for tool in TOOLS:
            for label in labels:
                if t := rows.get((*where, tool, label, True)):
                    print(f"| {tool} | {label} | " + " | ".join(f"{mid(t, lambda x: x['path'].get(s, 0)):.2f}" for s in used) + f" | {mid(t, lambda x: x['inside']):.2f} |")


def waits(paths):
    """The waits for woken threads that the next request waited for: how often in 1 call, and how long each takes."""
    print("| Folder | Tool | Binary | Woken thread | By | In 1 round | ms, median | 9 of 10 below |\n| --- | --- | --- | --- | --- | --- | --- | --- |")
    for p in paths:
        for l in open(p):
            d = json.loads(l)
            for cold in (False, True):
                w = [x for x in d["windows"] if x["cold"] == cold]; found = collections.defaultdict(list)
                for x in w:
                    for role, ms, path_, _, by, what in x.get("waits", []):
                        if path_: found[role, by if role == "main" else what or by].append(ms)
                name = f"{d['tool']}{' x4' if d['count'] == 4 else ''}{', cold' if cold else ''}"
                for (role, what), ms in sorted(found.items(), key=lambda x: -len(x[1])):
                    if len(ms) * 5 >= len(w): print(f"| {d['folder']} | {name} | {d['label']} | {role} | {what} | {len(ms) / len(w):.1f} | {st.median(ms):.3f} | {sorted(ms)[len(ms) * 9 // 10]:.3f} |")


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter); p.add_argument("what"); p.add_argument("files", nargs="+")
    p.add_argument("--tools", default=",".join(TOOLS)); p.add_argument("--pipes", action="store_true"); p.add_argument("--counts", default="1,4"); p.add_argument("--rounds", type=int, default=15); p.add_argument("--cold", type=int, default=0); p.add_argument("--trace")
    a = p.parse_args()
    if a.what == "play": a.binary, a.folder, a.out = a.files; play(a)
    if a.what == "steps": [steps(f) for f in a.files]
    if a.what == "table": table(a.files)
    if a.what == "waits": waits(a.files)
