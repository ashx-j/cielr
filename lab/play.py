"""Plays shipped cielR binaries on the Claude route with the real Claude Code.

play.py <rounds> <mode> <name>=<binary>...   mode: open, ENOSYS or EPERM, the answer to pidfd_open.

cielR and Claude Code run as shipped. HTTPS_PROXY leads to a proxy in here that answers for
api.anthropic.com with a certificate of its own and refuses every other host."""
import base64, collections, ctypes, errno, http.server, json, os, queue, re, shutil, signal
import socket, ssl, struct, subprocess, sys, tempfile, threading, time

CLAUDE = os.path.realpath(os.path.expanduser("~/.local/bin/claude"))
libc = ctypes.CDLL(None, use_errno=True)
PIDFD_OPEN = 434
LAB = os.path.abspath(sys.argv[0] + "/../ca")

# ---------------------------------------------------------------- the fake server

seen, refused = collections.Counter(), collections.Counter()
bodies = {}  # tag -> requests with it, newest last


class Model(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def plain(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def do_GET(self):
        seen[f"{self.command} {self.path.split('?')[0]}"] += 1
        self.plain(200, {})

    do_HEAD = do_GET

    def do_POST(self):
        path = self.path.split("?")[0]
        seen[f"POST {path}"] += 1
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        if path != "/v1/messages":
            return self.plain(200, {"input_tokens": 10} if "count" in path else {})
        assert self.headers["authorization"] == "Bearer sk-ant-oat01-fake", "not the made-up sign-in"
        asked = json.loads(body)
        # The last tag of the user's messages decides, and whether its call was answered.
        what, tag, done = None, None, False
        for message in asked["messages"]:
            content = message["content"]
            blocks = [{"type": "text", "text": content}] if isinstance(content, str) else content
            for block in blocks:
                if message["role"] == "user" and block["type"] == "text":
                    for found in re.finditer(r"\[\[(\w+) (\w+)(?: (\S+))?\]\]", block["text"]):
                        what, tag, extra, done = found[1], found[2], found[3], False
                if block["type"] == "tool_result":
                    done = json.dumps(block["content"])
        bodies.setdefault(tag, []).append(asked)
        if what == "TOOL" and not done:
            return self.stream([("bash", f"echo out-{tag}; sh -c 'sleep 0.05'; exit 0")], tag)
        if what == "SLEEP" and not done:
            script = base64.b64decode(extra).decode()
            return self.stream([("bash", script)], tag)
        if what == "TOOL":
            ok = "saw the result" if f"out-{tag}" in done else f"WRONG RESULT {done}"
            return self.stream([("text", f"{tag}: {ok}")], tag)
        if what == "HANG":
            return self.stream([("text", f"{tag}: part")], tag, hang=True)
        return self.stream([("text", f"{tag}: said")], tag)

    def stream(self, blocks, tag, hang=False):
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("transfer-encoding", "chunked")
        self.end_headers()

        def event(kind, **data):
            text = f"event: {kind}\ndata: {json.dumps({'type': kind, **data})}\n\n".encode()
            self.wfile.write(b"%x\r\n%s\r\n" % (len(text), text))
            self.wfile.flush()

        number = sum(seen.values())
        event("message_start", message={"id": f"msg_{number}_{tag}", "type": "message",
              "role": "assistant", "model": "claude-opus-5-5", "content": [], "stop_reason": None,
              "usage": {"input_tokens": 10, "output_tokens": 1, "cache_read_input_tokens": 100,
                        "cache_creation_input_tokens": 5}})
        for index, (kind, value) in enumerate(blocks):
            if kind == "text":
                start = {"type": "text", "text": ""}
                delta = {"type": "text_delta", "text": value}
            else:
                start = {"type": "tool_use", "id": f"toolu_{tag}", "name": "mcp__cielr__bash", "input": {}}
                delta = {"type": "input_json_delta", "partial_json": json.dumps({"command": value})}
            event("content_block_start", index=index, content_block=start)
            event("content_block_delta", index=index, delta=delta)
            if hang:
                try:
                    for _ in range(300):
                        time.sleep(0.2)
                        event("ping")
                except OSError:
                    pass
                self.close_connection = True
                return
            event("content_block_stop", index=index)
        reason = "end_turn" if blocks[-1][0] == "text" else "tool_use"
        event("message_delta", delta={"stop_reason": reason}, usage={"output_tokens": 7})
        event("message_stop")
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()


def proxy():
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(f"{LAB}/server.pem", f"{LAB}/server.key")
    context.set_alpn_protocols(["http/1.1"])
    listener = socket.create_server(("127.0.0.1", 0), backlog=64)

    class Quiet(http.server.HTTPServer):
        def __init__(self):
            pass

    server = Quiet()
    server.server_name, server.server_port = "api.anthropic.com", 443

    def serve(connection):
        try:
            head = b""
            while b"\r\n\r\n" not in head:
                more = connection.recv(1)
                if not more:
                    return
                head += more
            target = head.split()[1].decode()
            if head.split()[0] != b"CONNECT" or target != "api.anthropic.com:443":
                refused[target] += 1
                connection.sendall(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n")
                return
            connection.sendall(b"HTTP/1.1 200 OK\r\n\r\n")
            with context.wrap_socket(connection, server_side=True) as tls:
                Model(tls, ("127.0.0.1", 0), server)
        except OSError:
            pass
        finally:
            connection.close()

    def accept():
        while True:
            connection, _ = listener.accept()
            os.set_inheritable(connection.fileno(), False)
            threading.Thread(target=serve, args=(connection,), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()
    return listener.getsockname()[1]


# ---------------------------------------------------------------- processes

def stats():
    found = {}
    for name in os.listdir("/proc"):
        if name.isdigit():
            try:
                text = open(f"/proc/{name}/stat").read()
            except OSError:
                continue
            comm, rest = text[text.index("(") + 1:text.rindex(")")], text[text.rindex(")") + 2:].split()
            found[int(name)] = (rest[0], int(rest[1]), comm)
    return found


def below(root):
    """The processes that `root` started, and theirs: id -> (state, parent, name)."""
    all_, found, new = stats(), {}, {root}
    while new:
        new = {pid for pid, (_, parent, _) in all_.items() if parent in new and pid not in found}
        found.update({pid: all_[pid] for pid in new})
    return found


def until(check, seconds, what):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        value = check()
        if value:
            return value
        time.sleep(0.01)
    raise Wrong(f"{what} did not come in {seconds} s")


def gone(pid):
    """Whether the process ended, reaped or not."""
    now = stats().get(pid)
    return now is None or now[0] in "ZX"


def refuse(code):
    """Has the kernel answer pidfd_open with `code`, as the tests of src/proc.rs do."""
    step = lambda *parts: struct.pack("HBBI", *parts)
    steps = step(0x20, 0, 0, 0) + step(0x15, 0, 1, PIDFD_OPEN) + step(6, 0, 0, 0x50000 | code) + step(6, 0, 0, 0x7FFF0000)
    buffer = ctypes.create_string_buffer(steps, len(steps))

    class Program(ctypes.Structure):
        _fields_ = [("len", ctypes.c_ushort), ("filter", ctypes.c_void_p)]

    program = Program(4, ctypes.addressof(buffer))

    def install(kept=buffer):
        zero = ctypes.c_ulong(0)
        assert libc.prctl(38, ctypes.c_ulong(1), zero, zero, zero) == 0
        assert libc.prctl(22, ctypes.c_ulong(2), ctypes.byref(program)) == 0
        assert libc.syscall(PIDFD_OPEN, os.getpid(), 0) == -1 and ctypes.get_errno() == code
    return install


# ---------------------------------------------------------------- the client

slow_ends = []


class Wrong(Exception):
    pass


class Cielr:
    def __init__(self, binary, port, mode):
        self.dir = tempfile.mkdtemp(prefix="play-", dir=os.environ.get("PLAY_IN", "/tmp"))
        for folder in ("home", "user", "work", "claude", "tmp"):
            os.mkdir(f"{self.dir}/{folder}")
        # A made-up sign-in, as the tests of the Claude route write it.
        with open(f"{self.dir}/claude/.credentials.json", "w") as file:
            json.dump({"claudeAiOauth": {"accessToken": "sk-ant-oat01-fake", "refreshToken": "sk-ant-ort01-fake",
                       "expiresAt": int((time.time() + 6 * 3600) * 1000), "scopes": ["user:inference", "user:profile"],
                       "subscriptionType": "max"}}, file)
        proxy_url = f"http://127.0.0.1:{port}"
        env = {"PATH": os.environ["PATH"], "LANG": "C.UTF-8", "HOME": f"{self.dir}/user", "TMPDIR": f"{self.dir}/tmp",
               "CIELR_HOME": f"{self.dir}/home", "CIELR_CLAUDE_PATH": CLAUDE, "CIELR_CLAUDE_CONFIG_DIR": f"{self.dir}/claude",
               "HTTPS_PROXY": proxy_url, "HTTP_PROXY": proxy_url, "NODE_EXTRA_CA_CERTS": f"{LAB}/ca.pem"}
        self.errors = open(f"{self.dir}/stderr", "w+")
        self.child = subprocess.Popen([binary, "acp", "--route", "claude"], env=env, cwd=f"{self.dir}/work",
                                      stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.errors,
                                      preexec_fn=None if mode == "open" else refuse(getattr(errno, mode)))
        self.lines, self.id, self.log = queue.Queue(), 0, []
        self.said, self.times, self.facts, self.ever = [], {}, {}, set()
        threading.Thread(target=self.read, daemon=True).start()
        self.ask("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        self.session = self.ask("session/new", {"cwd": f"{self.dir}/work", "mcpServers": []})["result"]["sessionId"]
        answer = self.ask("session/set_config_option", {"sessionId": self.session, "configId": "mode", "value": "full"})
        assert "result" in answer, answer

    def read(self):
        for line in self.child.stdout:
            self.lines.put(json.loads(line))
        self.lines.put(None)

    def send(self, method, params, answer=True):
        message = {"jsonrpc": "2.0", "method": method, "params": params}
        if answer:
            self.id += 1
            message["id"] = self.id
        self.child.stdin.write(json.dumps(message).encode() + b"\n")
        self.child.stdin.flush()
        return self.id

    def next(self, seconds=30):
        try:
            line = self.lines.get(timeout=seconds)
        except queue.Empty:
            raise Wrong(f"no line for {seconds} s") from None
        if line is None:
            raise Wrong("stdout ended")
        self.log.append(line)
        return line

    def answer(self, id_, seconds=30):
        self.updates = []
        while True:
            line = self.next(seconds)
            if line.get("id") == id_ and "method" not in line:
                return line
            self.updates.append(line)

    def ask(self, method, params):
        return self.answer(self.send(method, params))

    def prompt(self, text):
        return self.send("session/prompt", {"sessionId": self.session, "prompt": [{"type": "text", "text": text}]})

    def text(self):
        chunks = [u["params"]["update"] for u in self.updates if "update" in u.get("params", {})]
        return "".join(c["content"]["text"] for c in chunks if c["sessionUpdate"] == "agent_message_chunk")

    def tools(self):
        last = {}
        for u in self.updates:
            update = u.get("params", {}).get("update", {})
            if update.get("sessionUpdate") in ("tool_call", "tool_call_update") and "status" in update:
                last[update["toolCallId"]] = update["status"]
        return ",".join(last.values())

    def note(self, what, answer, times=None):
        """Keeps what a client sees of a turn's end, without what differs from run to run."""
        if "error" in answer:
            end = f"error {answer['error'].get('data', {}).get('class')}: {answer['error']['message']}"
        else:
            end = answer["result"].get("stopReason", json.dumps(answer["result"]))
        tools = self.tools()
        self.said.append(f"{what}: {end} | {self.text()}" + (f" | bash {tools}" if tools else ""))

    def turn(self, what, kind="SAY"):
        started = time.monotonic()
        answer = self.answer(self.prompt(f"[[{kind} {what}]]"))
        self.times[what] = time.monotonic() - started
        self.note(what, answer)
        return self.tidy(what)

    def claude(self):
        found = []
        for pid, (state, parent, _) in below(self.child.pid).items():
            try:
                if parent == self.child.pid and state != "Z" and os.readlink(f"/proc/{pid}/exe") == CLAUDE:
                    found.append(pid)
            except OSError:
                pass
        return found

    def look(self):
        now = below(self.child.pid)
        self.ever.update(now)
        return now

    def tidy(self, what):
        """No zombie, and nothing but Claude Code below cielR."""
        def clean():
            return all(state != "Z" and pid in keep for pid, (state, _, _) in self.look().items())
        keep = self.claude()
        end = time.monotonic() + 2
        while not clean():
            if time.monotonic() > end:
                self.said.append(f"{what}: LEFT {sorted((s, n) for p, (s, _, n) in self.look().items() if p not in keep or s == 'Z')}")
                return
            time.sleep(0.01)

    def driver(self):
        """How this program hears of a child's exit."""
        fds = [os.readlink(f"/proc/{self.child.pid}/fd/{fd}") for fd in os.listdir(f"/proc/{self.child.pid}/fd")]
        caught = int(re.search(r"SigCgt:\s*(\w+)", open(f"/proc/{self.child.pid}/status").read())[1], 16)
        names = sorted(signal.Signals(n + 1).name for n in range(31) if caught >> n & 1)
        self.facts["pidfds"] = sum("pidfd" in fd for fd in fds)
        self.facts["threads"] = len(os.listdir(f"/proc/{self.child.pid}/task"))
        self.facts["caught"] = " ".join(names)

    def hang(self, tag):
        """Starts a turn whose answer never ends, and waits for its first words."""
        id_ = self.prompt(f"[[HANG {tag}]]")
        started = time.monotonic()
        while time.monotonic() - started < 30:
            line = self.next()
            if f"{tag}: part" in json.dumps(line):
                self.look()
                return id_
        raise Wrong("no words")

    def sleep(self, tag):
        """Starts a turn whose bash runs with a child of its own and one in the background."""
        script = f"sleep 300 & echo $! >{tag}.back; sh -c 'echo $$ >{tag}.own; sleep 300; :'; echo never"
        id_ = self.prompt(f"[[SLEEP {tag} {base64.b64encode(script.encode()).decode()}]]")
        paths = [f"{self.dir}/work/{tag}.{end}" for end in ("back", "own")]
        until(lambda: all(os.path.exists(p) and open(p).read().endswith("\n") for p in paths), 30, "the command")
        self.driver()
        time.sleep(0.02)
        self.look()
        self.sleepers = [pid for pid, (_, _, name) in self.look().items() if name == "sleep"]
        if len(self.sleepers) != 2:
            raise Wrong(f"{len(self.sleepers)} sleeps: {self.look()}")
        return id_

    def finish(self, what, limit):
        """Waits for the exit of cielR, and for all that it ever started to be gone."""
        started, claude = time.monotonic(), self.claude()[:1]
        started, seen_end = time.monotonic(), None
        while (code := self.child.poll()) is None:
            if claude and not seen_end:
                try:
                    state = open(f"/proc/{claude[0]}/stat").read().rsplit(")", 1)[1].split()[0]
                except OSError:
                    state = "X"
                if state in "ZX":
                    seen_end = time.monotonic() - started
            if time.monotonic() - started > limit:
                raise Wrong(f"cielR still runs {limit} s after {what}")
            time.sleep(0.001)
        self.times[f"exit after {what}"] = time.monotonic() - started
        if self.times[f"exit after {what}"] > 0.1:
            slow_ends.append((self.name, round(1000 * self.times[f"exit after {what}"]), round(1000 * seen_end) if seen_end else None))
        left = lambda: [pid for pid in self.ever if not gone(pid)]
        end = started + 2
        while left() and time.monotonic() < end:
            time.sleep(0.005)
        self.times[f"all gone after {what}"] = time.monotonic() - started
        names = stats()
        rest = sorted(names[pid][2] for pid in left() if pid in names)
        self.said.append(f"{what}: exit {code}, left behind: {', '.join(rest) or 'nothing'}")
        for pid in left():
            os.kill(pid, signal.SIGKILL)
        errors = open(f"{self.dir}/stderr").read().strip()
        if errors:
            self.said.append(f"stderr: {errors[:300]}")

    def end(self, what="the end of stdin"):
        self.look()
        self.child.stdin.close()
        self.finish(what, 10)

    def cancel(self, id_, what):
        started = time.monotonic()
        self.send("session/cancel", {"sessionId": self.session}, answer=False)
        answer = self.answer(id_)
        self.times[f"{what}, answered"] = time.monotonic() - started
        self.note(what, answer)


# ---------------------------------------------------------------- the situations

def turns_and_close(c):
    c.turn("one", "TOOL")
    c.driver()
    c.turn("two")
    c.turn("three", "TOOL")
    started = time.monotonic()
    c.note("close", c.ask("session/close", {"sessionId": c.session}))
    c.times["close"] = time.monotonic() - started
    c.tidy("close")
    c.said.append(f"Claude Code after the close: {len(c.claude())}")
    c.end()


def end_after_a_turn(c):
    c.turn("one", "TOOL")
    c.end()


def cancel_text(c):
    c.cancel(c.hang("one"), "stop in the answer")
    c.tidy("stop in the answer")
    c.turn("two", "TOOL")
    c.end()


def cancel_bash(c):
    c.cancel(c.sleep("one"), "stop in bash")
    c.tidy("stop in bash")
    c.turn("two", "TOOL")
    c.end()


def close_in(start):
    def play(c):
        id_ = getattr(c, start)("one")
        close = c.send("session/close", {"sessionId": c.session})
        answers = {}
        while len(answers) < 2:
            line = c.next()
            if line.get("id") in (id_, close) and "method" not in line:
                answers[line["id"]] = line
        c.updates = []
        c.note("the turn", answers[id_])
        c.note("the close", answers[close])
        c.tidy("close")
        c.end()
    return play


def end_in(start):
    def play(c):
        getattr(c, start)("one")
        c.end(f"the end of stdin in {start}")
    return play


def signalled(number, start):
    def play(c):
        c.turn("zero")
        getattr(c, start)("one")
        c.child.send_signal(number)
        c.finish(f"{number.name} in {start}", 10)
    return play


def claude_dies(number, start):
    def play(c):
        c.turn("zero")
        id_ = getattr(c, start)("one")
        [claude] = c.claude()
        started = time.monotonic()
        os.kill(claude, number)
        answer = c.answer(id_)
        c.times["death to answer"] = time.monotonic() - started
        c.note("Claude Code died", answer)
        c.tidy("Claude Code died")
        c.turn("two", "TOOL")
        if c.claude() == [claude]:
            c.said.append("the same Claude Code")
        c.end()
    return play


def claude_dies_idle(c):
    c.turn("zero")
    [claude] = c.claude()
    os.kill(claude, signal.SIGKILL)
    until(lambda: gone(claude), 5, "the death of Claude Code")
    time.sleep(0.5)
    c.said.append("a zombie until the next prompt" if claude in stats() else "reaped at once")
    c.turn("two", "TOOL")
    c.end()


KILL, TERM = signal.SIGKILL, signal.SIGTERM
SITUATIONS = {
    "1 turns, then close, then end of stdin": turns_and_close,
    "2a stop in the middle of an answer": cancel_text,
    "2b stop in the middle of bash": cancel_bash,
    "3a end of stdin after a turn": end_after_a_turn,
    "3b close in the middle of an answer": close_in("hang"),
    "3c close in the middle of bash": close_in("sleep"),
    "3d end of stdin in the middle of an answer": end_in("hang"),
    "3e end of stdin in the middle of bash": end_in("sleep"),
    "4a SIGTERM in the middle of an answer": signalled(TERM, "hang"),
    "4b SIGTERM in the middle of bash": signalled(TERM, "sleep"),
    "4c SIGKILL in the middle of an answer": signalled(KILL, "hang"),
    "4d SIGKILL in the middle of bash": signalled(KILL, "sleep"),
    "5a Claude Code is killed in an answer": claude_dies(KILL, "hang"),
    "5b Claude Code is killed in bash": claude_dies(KILL, "sleep"),
    "5c Claude Code ends at a SIGTERM in an answer": claude_dies(TERM, "hang"),
    "5d Claude Code is killed between 2 turns": claude_dies_idle,
}


only = os.environ.get('ONLY', '').split()
SITUATIONS = {k: v for k, v in SITUATIONS.items() if not only or k.split()[0] in only}


def main():
    rounds, mode = int(sys.argv[1]), sys.argv[2]
    binaries = dict(pair.split("=") for pair in sys.argv[3:])
    # What cielR leaves behind becomes a child of this process, and stays visible.
    assert libc.prctl(36, ctypes.c_ulong(1), 0, 0, 0) == 0
    port, results, shown, bad = proxy(), {}, 0, 0
    for round_ in range(rounds):
        for situation, play in SITUATIONS.items():
            for name in sorted(binaries, reverse=round_ % 2 == 1):
                said = times = facts = None
                c = None
                try:
                    c = Cielr(binaries[name], port, mode)
                    c.name = name
                    play(c)
                    said = " // ".join(c.said)
                except Exception as error:
                    said = f"BROKEN {type(error).__name__}: {error} after {' // '.join(c.said) if c else 'nothing'}"
                    if shown < 6:
                        shown += 1
                        print("BROKEN", name, situation, error, json.dumps(c.log[-4:] if c else None)[:1500],
                              open(f"{c.dir}/stderr").read()[-1500:] if c else "", flush=True)
                finally:
                    if c:
                        for pid in list(c.look()) + ([c.child.pid] if c.child.poll() is None else []):
                            try:
                                os.kill(pid, signal.SIGKILL)
                            except ProcessLookupError:
                                pass
                        c.child.wait()
                        shutil.rmtree(c.dir, ignore_errors=True)
                kept = results.setdefault((situation, name), [])
                kept.append((said, c.times if c else {}, c.facts if c else {}))
                # The orphans that ended.
                try:
                    while os.waitpid(-1, os.WNOHANG)[0]:
                        pass
                except ChildProcessError:
                    pass
    print(f"\n=== pidfd_open: {mode}, {rounds} rounds")
    for situation in SITUATIONS:
        print(f"\n## {situation}")
        sets = {}
        for name in sorted(binaries):
            runs = results[situation, name]
            counted = collections.Counter(said for said, _, _ in runs)
            sets[name] = set(counted)
            for said, count in counted.most_common():
                print(f"  {name} {count}x {said}")
            keys = dict.fromkeys(key for _, times, _ in runs for key in times)
            middle = lambda key: sorted(times[key] for _, times, _ in runs if key in times)
            print(f"  {name} ms median/max: " + ", ".join(
                f"{key} {middle(key)[len(middle(key)) // 2] * 1000:.0f}/{middle(key)[-1] * 1000:.0f}" for key in keys))
            slow = {key: [round(t * 1000) for t in middle(key) if t > 0.1] for key in keys if key.startswith(("exit", "close", "death", "stop"))}
            print(f"  {name} over 100 ms: {({k: v for k, v in slow.items() if v}) or 'none'}")
            facts = collections.Counter(json.dumps(facts) for _, _, facts in runs if facts)
            for fact, count in facts.most_common(2):
                print(f"  {name} {count}x {fact}")
        same = len(set(map(frozenset, sets.values()))) == 1
        clean = not any(re.search("BROKEN|LEFT|WRONG", said) or "left behind: nothing" not in said for one in sets.values() for said in one)
        bad += not (same and clean)
        print(f"  -> {'SAME' if same else 'DIFFERENT'}, {'clean' if clean else 'NOT CLEAN'}")
    print(f"\n{bad} of {len(SITUATIONS)} situations differ or are not clean")
    for name in sorted(binaries):
        print(f"slow ends of {name}, (cielR, Claude Code) in ms:", [one[1:] for one in slow_ends if one[0] == name])
    print("requests:", dict(seen), "refused hosts:", dict(refused))


main()
