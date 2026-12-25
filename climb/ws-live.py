#!/usr/bin/env python3
"""Tries cielR's WebSocket on the real ChatGPT plan, with few requests. Needs a cielR binary of this branch and CIELR_HOME, where cielR is
signed in.

  ws-live.py step1 <binary>     at most 10 requests: does the plan take the socket, `previous_response_id` and an image?
  ws-live.py step2 <binary>     at most 150: a task of 18 requests, 3 times over HTTP and 3 times over the socket. In the first 2 over the
                                socket each request goes out again as a whole one over HTTP, to compare the tokens the plan counts. The
                                third has none, since a whole request can fill the cache that the next one reads.
  ws-live.py used               how many requests are used

The binary counts a request in $CIELR_HOME/ws-live/count before its first byte goes out, its own retries too, and sends none past the
limit: 160 in all, over every start. Opening a socket counts as a request. The first answer that says that the plan's limit is reached stops this script, also at later starts,
until `--after-reset`. It reads no sign-in file and prints numbers only, and the provider's words when it refuses something. cielR keeps
the threads in its own session folder, as always. Their texts are made up here."""
import argparse, fcntl, json, os, queue, random, statistics, struct, subprocess, sys, tempfile, threading, time, zlib
from pathlib import Path

ALL, STEP1, STEP2, ROUNDS, RUNS, COMPARED = 160, 10, 150, 18, 3, 2
WORDS = "amber basil cedar delta ember fjord grove hazel inlet jade karst lotus maple north ocean pearl quartz river stone tulip".split()

class Refused(Exception): pass

class State:
    """The count, which the binary reads and writes too, and the lines it notes."""
    def __init__(self):
        home = os.environ.get("CIELR_HOME") or sys.exit("CIELR_HOME is not set")
        self.dir = Path(home).resolve() / "ws-live"; self.dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.lock = open(self.dir / "lock", "w")
        try: fcntl.flock(self.lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError: sys.exit("another ws-live.py runs")
        self.count, self.log, self.stopped = self.dir / "count", self.dir / "log", self.dir / "stopped"
        if not self.count.exists():
            if self.log.exists(): sys.exit(f"{self.count} is gone, so nobody knows how many requests are used")
            self.count.write_text("0 0\n")
    def used(self): return int(self.count.read_text().split()[0])
    def allow(self, more): used = self.used(); self.count.write_text(f"{used} {min(ALL, used + more)}\n")
    def lines(self): return [json.loads(l) for l in self.log.read_text().splitlines()] if self.log.exists() else []

class Cielr:
    def __init__(self, state, binary, work, socket, compare, model):
        env = {k: v for k, v in os.environ.items() if k not in ("CIELR_WEBSOCKET", "CIELR_LIVE_COMPARE")}; env["CIELR_LIVE"] = str(state.dir)
        if socket: env["CIELR_WEBSOCKET"] = "1"
        if compare: env["CIELR_LIVE_COMPARE"] = "1"
        self.state, self.id, self.text, self.asked, self.lines = state, 0, "", 0, queue.Queue()
        self.p = subprocess.Popen([binary, "acp", "--route", "chatgpt"], env=env, cwd=work, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        threading.Thread(target=self.read, daemon=True).start()
        self.call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        new = self.call("session/new", {"cwd": str(work), "mcpServers": []}); self.sid = new["sessionId"]
        offers = {o["id"]: [v["value"] for v in o.get("options", [])] for o in new["configOptions"]}
        if model not in offers.get("model", []): self.p.kill(); sys.exit(f"cielR offers no {model}, but {', '.join(offers.get('model', []))}. Name one with --model")
        self.set("model", model)
        if "low" in offers.get("reasoningEffort", []): self.set("reasoningEffort", "low")
    def read(self):
        for line in self.p.stdout: self.lines.put(line)
        self.lines.put(None)
    def set(self, what, value): self.call("session/set_config_option", {"sessionId": self.sid, "configId": what, "value": value})
    def write(self, message): self.p.stdin.write(json.dumps({"jsonrpc": "2.0", **message}).encode() + b"\n"); self.p.stdin.flush()
    def call(self, method, params):
        self.id += 1; self.write({"id": self.id, "method": method, "params": params}); end = time.monotonic() + 900
        while True:
            try: line = self.lines.get(timeout=max(0, end - time.monotonic()))
            except queue.Empty: self.p.kill(); raise Refused("no answer in 15 minutes")
            if line is None: raise Refused("cielR ended")
            m = json.loads(line)
            if m.get("id") == self.id and "method" not in m:
                if "error" in m: self.p.kill(); self.refuse(m["error"])
                return m["result"]
            update = m.get("params", {}).get("update", {})
            if update.get("sessionUpdate") == "agent_message_chunk": self.text += update["content"].get("text", "")
            if "id" in m and "method" in m:  # A question or an approval. The task needs none.
                self.asked += 1; self.write({"id": m["id"], "result": {"outcome": {"outcome": "cancelled"}}})
    def refuse(self, error):
        said = json.dumps(error.get("data", {})); last = (self.state.lines() or [{}])[-1]
        if "usage_limit" in said or last.get("class") == "UsageLimit":
            self.state.stopped.write_text("usage limit\n"); raise Refused(f"the plan's usage limit is reached. Nothing more goes out until --after-reset\n  {error.get('message')}")
        kind = (error.get("data") or {}).get("class") or (error.get("data") or {}).get("errorClass") or error.get("code")
        # A message about the sign-in can name the account.
        raise Refused(f"class {kind}, code {last.get('code')}" + ("" if kind == "auth" else f"\n  {error.get('message')}"))
    def prompt(self, text):
        """Returns the answer, the seconds it took, and the lines of its requests."""
        self.text = ""; before, used, at = len(self.state.lines()), self.state.used(), time.monotonic()
        self.call("session/prompt", {"sessionId": self.sid, "prompt": [{"type": "text", "text": text}], "_meta": {"cielr": {"request": {"from": "user", "text": text}}}})
        took, lines = time.monotonic() - at, self.state.lines()[before:]
        if self.state.used() - used != len(lines) or not lines: self.p.kill(); sys.exit(f"the binary counted {self.state.used() - used} requests and noted {len(lines)}. Stopped, because the count has to be right")
        return self.text, took, lines
    def end(self):
        self.p.stdin.close()
        try: self.p.wait(20)
        except subprocess.TimeoutExpired: self.p.kill()

def picture(path):
    """Red on the left, blue on the right."""
    part = lambda kind, data: struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    rows = (b"\0" + b"\xe0\x10\x10" * 128 + b"\x10\x10\xe0" * 128) * 256
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + part(b"IHDR", struct.pack(">IIBBBBB", 256, 256, 8, 2, 0, 0, 0)) + part(b"IDAT", zlib.compress(rows)) + part(b"IEND", b""))

def tokens(lines):
    """The difference of each request over the socket to the whole one that followed it."""
    return [a["input"] - b["input"] for a, b in zip(lines, lines[1:]) if a["way"] == "socket" and b["way"] == "compared" and "input" in a and "input" in b]
def judge(differences):
    if not differences: return "TOKENS NOT COMPARED"
    other = [d for d in differences if d]
    return f"the tokens agree on all {len(differences)} requests" if not other else f"THE TOKENS DIFFER on {len(other)} of {len(differences)} requests, by {min(other):+} to {max(other):+}"
def share(lines): return 100 * sum(l["cached"] for l in lines) / max(1, sum(l["input"] for l in lines))
def left(text): text = text.lower(); return "red" in text and "blue" in text and text.index("red") < text.index("blue")

def step1(a, state):
    state.allow(STEP1); word = random.choice(WORDS) + str(random.randrange(100, 999))
    with tempfile.TemporaryDirectory(prefix="ws-live-") as work:
        work = Path(work); (work / "first.txt").write_text(f"The word is {word}. The next file is picture.png.\n"); picture(work / "picture.png")
        c = Cielr(state, a.binary, work, True, True, a.model)
        text, _, lines = c.prompt("Read first.txt. It names another file. Read that one too, with a call of its own. Then answer in 1 line: the word, the color of the picture's left half, and the color of its right half. Run no commands and change nothing.")
        again, _, more = c.prompt("Answer with the word alone. Read nothing."); c.end(); lines += more
    over = [l for l in lines if l["way"] == "socket" and "input" in l]; pieces = [l for l in over if not l["whole"]]
    print(f"the socket: accepted, {len(over)} requests over it")
    print("previous_response_id: " + (f"accepted, {len(pieces)} requests sent only what is new, {statistics.median(l['sent'] for l in pieces):.0f} bytes in the median" if pieces else "NOT USED"))
    if repeated := sum(l["whole"] for l in over) - 1: print(f"  {repeated} requests over the socket went out whole again")
    print("an image: " + ("accepted, and the model saw it" if left(text) else "THE MODEL DID NOT NAME ITS COLORS"))
    print("the history: " + ("known in both turns" if word in text and word in again else "THE MODEL DID NOT KNOW THE WORD"))
    print(judge(tokens(lines))); return bool(pieces) and left(text) and word in text and word in again and not any(tokens(lines))

def step2(a, state):
    need = ROUNDS * (2 * RUNS + COMPARED) + RUNS
    if ALL - state.used() < need: sys.exit(f"step 2 takes about {need} requests, and only {ALL - state.used()} of {ALL} are left")
    state.allow(STEP2); rows, differences = [], []; rng = random.Random(7)
    for run in range(2 * RUNS):
        socket, turn = run % 2 == 1, run // 2; compare = socket and turn < COMPARED
        with tempfile.TemporaryDirectory(prefix="ws-live-") as work:
            work = Path(work); picture(work / "picture.png"); code = [rng.choice(WORDS) + str(rng.randrange(100, 999)) for _ in range(2)]; last = ROUNDS - 2
            for n in range(1, last + 1):
                told = f"The first word is {code[0]}.\n" if n == 1 else f"The second word is {code[1]}.\n" if n == last else ""
                (work / f"step-{n:02}.txt").write_text(told + " ".join(rng.choice(WORDS) for _ in range(330)) + f"\nThe next file is {f'step-{n + 1:02}.txt' if n < last else 'picture.png'}.\n")
            c = Cielr(state, a.binary, work, socket, compare, a.model)
            text, took, lines = c.prompt("Read step-01.txt. Each file names the next one in its last line. Read them one after the other, each with a call of its own, until you have seen the picture. Then answer in 1 line: the first word, the second word, the color of the picture's left half, and the color of its right half. Run no commands and change nothing."); c.end()
        own = [l for l in lines if l["way"] != "compared" and "input" in l]; differences += tokens(lines); good = all(w in text for w in code) and left(text)
        rows.append((socket, own, took if not compare else None, good))
        print(f"run {run + 1}, {'socket' if socket else 'HTTP  '}{', compared' if compare else '          '}: {len(own):2} requests, task {'succeeded' if good else 'FAILED'}, first token {statistics.median(l['first_ms'] or l['ms'] for l in own):6.0f} ms in the median, {share(own):5.1f}% cached, {sum(l['input'] for l in own)} tokens in, {sum(l['sent'] for l in own) / 1e3:.0f} KB sent" + (f", {took:.1f} s" if not compare else ""), flush=True)
    for socket in (False, True):
        mine = [r for r in rows if r[0] == socket]; own = [l for r in mine for l in r[1]]; later = [l for r in mine for l in r[1][1:]]
        print(f"{'socket' if socket else 'HTTP'}: {sum(r[3] for r in mine)} of {len(mine)} tasks succeeded, first token {statistics.median(l['first_ms'] or l['ms'] for l in later):.0f} ms in the median after a run's first request, {share(own):.1f}% cached, {sum(l['sent'] for l in own) / 1e3:.0f} KB sent")
    print(judge(differences)); return all(r[3] for r in rows) and not any(differences)

def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter); p.add_argument("step", choices=["step1", "step2", "used"]); p.add_argument("binary", nargs="?"); p.add_argument("--model", default="gpt-6-luna"); p.add_argument("--after-reset", action="store_true"); a = p.parse_args()
    state = State()
    if a.step == "used": print(f"{state.used()} of {ALL} requests are used"); return
    if a.after_reset: state.stopped.unlink(missing_ok=True)
    if state.stopped.exists(): sys.exit("an earlier start reached the plan's usage limit. Start again with --after-reset once it has reset")
    if state.used() >= ALL: sys.exit(f"all {ALL} requests are used")
    a.binary = str(Path(a.binary or sys.exit("name the binary")).resolve())
    if b"CIELR_LIVE_COMPARE" not in Path(a.binary).read_bytes(): sys.exit("this binary counts no requests. Take one of climb/ws-prototype")
    before = state.used(), len(state.lines()); good = False
    try: good = {"step1": step1, "step2": step2}[a.step](a, state)
    except Refused as why: print(f"REFUSED: {why}")
    finally:
        state.allow(0); lines = state.lines()[before[1]:]
        print(f"{a.step} took {state.used() - before[0]} requests and {sum(l.get('input', 0) for l in lines)} input tokens, {sum(l.get('cached', 0) for l in lines)} of them cached. {state.used()} of {ALL} requests are used")
    sys.exit(0 if good else 1)
main()
