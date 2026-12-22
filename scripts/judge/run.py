"""Runs one scenario against one cielr binary and prints its numbers as JSON.

Usage: run.py <cielr binary, built with the fake-endpoint feature> <scenario> <seed> [idle seconds]

`measure.py` starts it in a sandbox, with the cgroup it may use at CGROUP. It starts the binary as
`cielr acp`, plays Ciel over its stdio and the model through a fake server, and fails when a
request, an update or the workspace is not what the script says, so work that was skipped cannot
look like a saving. The measured tree is every process below this one, also one whose parent
died, without the 4 other cielRs that run beside it.
"""

import ctypes
import hashlib
import json
import os
import queue
import random
import resource
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter, defaultdict
from pathlib import Path
from statistics import median
from typing import Callable, NamedTuple

import chatgpt as route
import tree

IDLE = 2
CGROUP = Path("/tmp/cgroup/cielr")
WORDS = "alpha beta gamma delta sigma store fetch parse token index queue panic width chunk".split()


class Scenario(NamedTuple):
    """What a run does. Every run then idles, and prompts the same process once more."""
    # Tool rounds of the first turn, each a list of the workspace's calls. None for no turn.
    rounds: Callable | None = lambda work, rng: []
    # The thread is resumed and holds 150,000 tokens. Otherwise it is new.
    resumed: bool = False
    # Runs a round averages, for a scenario whose memory differs from run to run.
    runs: int = 1


def two_reads_and_a_command(work, _):
    return [[work.read(8000), work.read(16000)], [work.bash()]]


def twenty_rounds(work, rng):
    # 10 calls in a random order, then the same kinds and sizes backwards. Every request holds the
    # results before it, and this way the bytes of all 21 together hardly depend on the order.
    kinds = [(work.read, 4000), (work.read, 12000), (work.read, 22000), (work.grep,), (work.write,),
             (work.edit,), *[(work.bash,)] * 4]
    rng.shuffle(kinds)
    return [[call(*size)] for call, *size in [*kinds, *reversed(kinds)]]


# To add a scenario, add a line here, then set new allowances with `judge.sh --noise --write`.
SCENARIOS = {
    "idle": Scenario(rounds=None),
    "short": Scenario(rounds=two_reads_and_a_command),
    # The heap it leaves behind differs by up to 20% between equal runs.
    "rounds": Scenario(rounds=twenty_rounds, runs=3),
    "resume": Scenario(resumed=True),
}


def prose(rng):
    """Returns a function that writes `size` characters of code-like lines."""
    def write(size):
        text = ""
        while len(text) < size:
            a, b, c = rng.choices(WORDS, k=3)
            text += f'\tlet {a}_{rng.randrange(1000)} = {b}("{c}", {rng.getrandbits(32)});\n'
        return text[:size - 1] + "\n"
    return write


class Acp:
    """A running `cielr acp`, driven as Ciel drives it. A `measured` one joins the run's cgroup."""

    def __init__(self, scratch, upstream, measured=False):
        env = {"HOME": f"{scratch}/user", "CIELR_HOME": f"{scratch}/home", "PATH": "/usr/bin:/bin",
               "LANG": "C.UTF-8", **route.env(upstream)}
        self.log = open(scratch / "stderr", "w+")
        self.upstream = upstream
        procs = os.open(CGROUP / "cgroup.procs", os.O_WRONLY) if measured else None
        clock, tick = os.pipe()

        def join():
            if measured:
                os.write(procs, b"0")
            # Joining a cgroup can take 10 ms, so a start counts from here.
            os.write(tick, str(time.time()).encode())

        self.process = subprocess.Popen([scratch / "cielr", *route.ARGS], env=env, cwd=scratch / "work", preexec_fn=join,
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.log)
        self.started = float(os.read(clock, 64))
        # From here on no sample shows this program's memory, which the child had until its exec.
        self.running = time.time() + 0.002
        # The updates of this prompt, and all the client got: every answer, and every prompt's updates.
        self.lines, self.updates, self.shown, self.id = queue.Queue(), [], [], 0
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.process.stdout:
            self.lines.put((time.time(), line))
        self.lines.put((time.time(), b""))

    def call(self, method, params):
        """Sends a request and returns when it was sent, when it was answered, and the answer."""
        self.id += 1
        line = json.dumps({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params})
        sent = time.time()
        self.process.stdin.write(line.encode() + b"\n")
        self.process.stdin.flush()
        while True:
            at, line = self.lines.get(timeout=60)
            message = json.loads(line) if line else {"error": f"cielr ended: {self.log.read()[-300:]}"}
            if message.get("method") == "session/update":
                self.updates.append((at, message["params"]["update"]))
                continue
            route.want(message.get("id") == self.id and "result" in message, f"{method}: {message}")
            self.shown.append([method, message["result"]])
            return sent, at, message["result"]

    def initialize(self):
        """Returns the milliseconds from the spawn to the answer."""
        _, at, _ = self.call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        return (at - self.started) * 1000

    def new(self, cwd):
        """Returns when the thread was there."""
        _, at, thread = self.call("session/new", {"cwd": str(cwd), "mcpServers": []})
        self.session = thread["sessionId"]
        self.call("session/set_config_option", {"sessionId": self.session, "configId": "mode", "value": "full"})
        return at

    def resume(self, session, cwd):
        """Returns the milliseconds to the answer."""
        self.session = session
        sent, at, _ = self.call("session/resume", {"sessionId": session, "cwd": str(cwd), "mcpServers": []})
        return (at - sent) * 1000

    def say(self, prompt, cwd, answers):
        """Sends a prompt, checks what the model was asked and what the client was shown, and
        returns when the prompt left, when each request had arrived, and each text's delay in ms."""
        upstream, first = self.upstream, len(self.upstream.requests)
        upstream.turn(prompt, cwd, answers)
        upstream.text_sent.clear()
        self.updates.clear()
        params = {"sessionId": self.session, "prompt": [{"type": "text", "text": prompt}]}
        try:
            sent, _, result = self.call("session/prompt", params)
        finally:
            route.want(not upstream.errors, f"the model's requests: {upstream.errors}")
        route.want(result["stopReason"] == "end_turn", f"the turn ended with {result}")
        route.want(not upstream.answers, f"{len(upstream.answers)} scripted answers were never asked for")
        chunks = [(at, update["content"]["text"]) for at, update in self.updates
                  if update["sessionUpdate"] == "agent_message_chunk"]
        route.want("".join(text for _, text in chunks) == "".join(answers[-1][1]),
                   "the client was not shown the model's text")
        done = [update for _, update in self.updates if update.get("status") == "completed"]
        route.want(len(done) == sum(len(calls) for calls, _ in answers), "not every call completed")
        self.shown.append(folded(self.updates))
        # From when a piece of text left the model until the client had received all of it.
        delays, due, had = [], 0, 0
        for left, piece in upstream.text_sent:
            due += len(piece)
            while had < due:
                at, text = chunks.pop(0)
                had += len(text)
            delays.append((at - left) * 1000)
        return sent, [at for at, _ in upstream.requests[first:]], delays

    def end(self):
        self.process.stdin.close()
        route.want(self.process.wait(10) == 0, "cielr did not exit with 0")


def folded(updates):
    """What a prompt's updates add up to: each call as its last update leaves it, the texts whole.
    How output is cut into updates depends on timing."""
    calls, texts, others = {}, defaultdict(str), {}
    for _, update in updates:
        kind = update["sessionUpdate"]
        if kind in ("tool_call", "tool_call_update"):
            calls.setdefault(update["toolCallId"], {}).update(update)
        elif "content" in update:
            texts[kind] += update["content"].get("text", "")
        else:
            others[kind] = update
    return [calls, texts, others]


def turn_ids(shown):
    """The id of each turn in order, from the answers to the prompts."""
    answers = [entry[1] for entry in shown if entry[0] == "session/prompt"]
    return [answer["_meta"]["cielr"]["turnId"] for answer in answers]


def without_ids(value, scratch, session, turns):
    """JSON without what is random in every run: the folder, the thread's id and the turns' ids."""
    text = json.dumps(value, sort_keys=True).replace(str(scratch), "").replace(session, "")
    for number, turn in enumerate(turns, 1):
        text = text.replace(turn, f"turn {number}")
    return text


def files_of(folder):
    return {str(path.relative_to(folder)): path.read_text() for path in folder.rglob("*") if path.is_file()}


class Workspace:
    """The working folder and the state it must be in once the scripted calls ran."""

    def __init__(self, folder, rng, prose):
        self.folder, self.rng, self.prose = folder, rng, prose
        # 24 files, 2 of each size, the same sizes for every seed under other names.
        sizes = [1000 * size for size in range(2, 26, 2)] * 2
        rng.shuffle(sizes)
        self.files = {f"src/{WORDS[n % 14]}_{n}.rs": prose(size) for n, size in enumerate(sizes)}
        self.unread = {path: len(text) for path, text in self.files.items()}
        self.files["AGENTS.md"] = "# Rules\n\n" + prose(1500)
        for path, text in self.files.items():
            target = folder / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text)

    def read(self, size):
        path = next(path for path, length in self.unread.items() if length == size)
        del self.unread[path]
        return "read", {"path": path}, [self.files[path].strip()]

    def bash(self):
        """A command that reads a file, writes one and notes when it ended."""
        path, name = self.rng.choice([*self.files]), f"out/{self.rng.getrandbits(32)}"
        self.files[name] = self.files[path]
        command = (f"mkdir -p out && cp {path} {name} && wc -c < {name} && "
                   f"echo $EPOCHREALTIME >> ../ended")
        return "bash", {"command": command}, [str(len(self.files[path]))]

    def grep(self):
        path = self.rng.choice([path for path in self.files if path.startswith("src/")])
        line = self.rng.choice(self.files[path].splitlines()[:-1])
        return "grep", {"pattern": line.strip(), "literal": True}, [path, line.strip()]

    def write(self):
        name = f"new/{self.rng.getrandbits(32)}.rs"
        self.files[name] = self.prose(4000)
        return "write", {"path": name, "content": self.files[name]}, []

    def edit(self):
        path = self.rng.choice([path for path in self.files if path.startswith("src/")])
        old = self.rng.choice(self.files[path].splitlines()[:-1])
        new = self.prose(60).rstrip()
        self.files[path] = self.files[path].replace(old, new)
        return "edit", {"path": path, "edits": [{"oldText": old, "newText": new}]}, []


def neighbours(scratch, cwd):
    """4 other cielRs of the same binary that each finished a turn and now idle. Ciel runs a
    process per open thread, and they share the binary's pages."""
    started = []
    for _ in range(4):
        acp = Acp(scratch, route.Upstream())
        acp.initialize()
        acp.new(cwd)
        acp.say("Hello.", cwd, [([], ["Hi."])])
        started.append(acp)
    return started


def childless(pids):
    """Fails when one of the cielRs beside the measured one has a child, which nothing counts."""
    children = [child for pid in pids for child in tree.descendants(pid)]
    route.want(not children, f"an idle cielR beside the measured one has the processes {children}")


def cpu_ms():
    """CPU of every child that was waited for, with the children each of them waited for."""
    used = resource.getrusage(resource.RUSAGE_CHILDREN)
    return (used.ru_utime + used.ru_stime) * 1000


def cgroup_cpu_ms():
    return int(tree.read(CGROUP / "cpu.stat").split()[1]) / 1000


def cgroup_mib():
    """What the cgroup's processes allocated and the files they hold in memory, swapped or not."""
    stat = dict(line.split() for line in tree.read(CGROUP / "memory.stat").splitlines())
    return (int(stat["anon"]) + int(stat["shmem"]) + int(tree.read(CGROUP / "memory.swap.current"))) / 2**20


def main(binary, name, seed, idle):
    # Processes that lose their parent become children of this one, so they still count.
    ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)  # PR_SET_CHILD_SUBREAPER
    sys.setswitchinterval(0.0002)
    # tmpfs, so the disk's speed is not measured. fsync then costs nothing, so a candidate gains
    # nothing by leaving one out. The sandbox's own, so it is gone when the sandbox is.
    scratch = Path(tempfile.mkdtemp(prefix="cielr-judge-", dir="/dev/shm"))
    rng = random.Random(seed)
    write = prose(rng)
    for folder in "home", "user", "work":
        (scratch / folder).mkdir()
    version = subprocess.run([binary, "--version"], capture_output=True, text=True, check=True)
    route.sign_in(scratch / "home", version.stdout.split()[1])
    # A copy of its own, so no cielR outside this run shares its pages.
    shutil.copy(binary, scratch / "cielr")
    work = Workspace(scratch / "work", rng, write)
    cold = cold_start(scratch, work.folder) if name == "starts" else Counter()
    beside = neighbours(scratch, work.folder)
    run = starts if name == "starts" else turns
    numbers = run(name, scratch, work, rng, write, idle, {acp.process.pid for acp in beside})
    # The CPU of the cold start counts with the other starts.
    numbers |= {**cold, "cpu_ms": numbers["cpu_ms"] + cold["cpu_ms"]}
    for acp in beside:
        acp.end()
    return numbers


def cold_start(scratch, cwd):
    """A first start and its first thread, before anything used this copy of the binary and with
    nothing but the sign-in in the home folder."""
    before = cpu_ms()
    acp = Acp(scratch, route.Upstream(), measured=True)
    acp.initialize()
    at = acp.new(cwd)
    acp.end()
    return {"cold_start_ms": [(at - acp.started) * 1000], "cpu_ms": cpu_ms() - before}


def starts(_, scratch, work, rng, write, __, ___):
    """3 processes that each load the 150,000 token thread and end."""
    session, items, front = route.thread_150k(scratch / "home", work.folder, rng, write)
    upstream = route.Upstream(items, front)
    numbers = {"initialize_ms": [], "resume_ms": []}
    before, inside = cpu_ms(), cgroup_cpu_ms()
    for _ in range(3):
        acp = Acp(scratch, upstream, measured=True)
        numbers["initialize_ms"].append(acp.initialize())
        numbers["resume_ms"].append(acp.resume(session, work.folder))
        acp.end()
    used = cpu_ms() - before
    return {**numbers, "cpu_ms": used, "hidden_cpu_ms": cgroup_cpu_ms() - inside - used}


def turns(name, scratch, work, rng, write, idle, skip):
    """A thread's life: its start, a turn, idle time, and a second turn of the same process."""
    scenario, me = SCENARIOS[name], os.getpid()
    if scenario.resumed:
        session, items, front = route.thread_150k(scratch / "home", work.folder, rng, write)
        upstream = route.Upstream(items, front)
    else:
        upstream = route.Upstream()
    before, inside = cpu_ms(), cgroup_cpu_ms()
    sampler = tree.Sampler(me, skip)
    sampler.start()
    acp = Acp(scratch, upstream, measured=True)
    numbers = {"initialize_ms": [acp.initialize()]}
    # A request of the 150,000 token thread takes much longer, so it is timed under its own name.
    requests = numbers.setdefault("resumed_request_ms" if scenario.resumed else "first_request_ms", [])
    if scenario.resumed:
        numbers["resume_ms"] = [acp.resume(session, work.folder)]
        loaded = time.time()
        time.sleep(1)
        numbers["loaded_own_mib"] = median(sampler.own(loaded + 0.5, time.time()))
    else:
        acp.new(work.folder)
    ready = time.time()

    if scenario.rounds:
        # Tool rounds, then a text in 20 pieces.
        answers = [*((calls, []) for calls in scenario.rounds(work, rng)), ([], [prose(rng)(40) for _ in range(20)])]
        sent, arrived, numbers["text_to_update_ms"] = acp.say(write(300), work.folder, answers)
        requests.append((arrived[0] - sent) * 1000)
        if (notes := scratch / "ended").exists():
            # From the command's last act to the end of the next request.
            numbers["tool_to_request_ms"] = [(min(at for at in arrived if at > end) - end) * 1000
                                             for end in map(float, notes.read_text().split())]

    sampler.wait = sampler.IDLE
    time.sleep(idle / 2)
    pids = tree.descendants(me, skip)
    switched = tree.switches(pids)
    half = time.time()
    time.sleep(idle / 2)
    numbers["idle_switches"] = tree.switches(pids) - switched
    numbers["idle_own_mib"] = median(sampler.own(half, time.time()))
    childless(skip)
    numbers["binary_mib"] = tree.file_pages(acp.process.pid, scratch / "cielr")
    numbers["hidden_mib"] = cgroup_mib() - tree.memory(tree.descendants(me, skip))[1]

    sampler.wait = sampler.BUSY
    sent, arrived, _ = acp.say(write(300), work.folder, [([work.read(10000)], []), ([], ["Read ", "it."])])
    (requests if scenario.resumed else numbers.setdefault("woken_request_ms", [])).append((arrived[0] - sent) * 1000)
    time.sleep(0.5)
    answered = time.time()
    acp.end()
    sampler.stop()
    ended = time.time()
    numbers["pss_mib_s"] = sampler.mib_seconds(acp.running, ended)
    numbers["peak_own_mib"] = max(sampler.own(acp.running, ended))
    if scenario.resumed:
        numbers["request_peak_own_mib"] = max(sampler.own(ready, answered))
    numbers["request_bytes"] = sum(size for _, size in upstream.requests)
    leftovers = tree.descendants(me, skip)
    route.want(not leftovers, f"processes outlived cielr: {leftovers}")
    numbers["cpu_ms"] = cpu_ms() - before
    numbers["hidden_cpu_ms"] = cgroup_cpu_ms() - inside - numbers["cpu_ms"]

    route.want(files_of(work.folder) == work.files, "the workspace is not as the calls leave it")
    # What the thread's log holds: a new process must send the whole thread again.
    later = Acp(scratch, upstream)
    later.initialize()
    later.resume(acp.session, work.folder)
    later.say("And now?", work.folder, [([], ["Done."])])
    later.end()

    # All that the model and the client got.
    sent = {**upstream.front, "messages and tool results": upstream.inputs, "client updates": acp.shown + later.shown}
    front = {part: without_ids(value, scratch, acp.session, turn_ids(sent["client updates"])) for part, value in sent.items()}
    if not scenario.resumed:
        # At 4 bytes a token, without the project's own file.
        rules = json.dumps(work.files["AGENTS.md"].strip())[1:-1]
        numbers["prompt_tokens"] = len(front["system"].replace(rules, "")) / 4
        numbers["front_tokens"] = numbers["prompt_tokens"] + len(front["tools"]) / 4
    # The judge compares each part of each run with main's.
    numbers["front"] = {part: hashlib.sha256(value.encode()).hexdigest()[:16] for part, value in front.items()}
    return numbers


if __name__ == "__main__":
    binary, name, seed, *idle = sys.argv[1:]
    print(json.dumps(main(os.path.abspath(binary), name, seed, float(idle[0]) if idle else IDLE)))
