"""Runs one scenario against one cielr binary and prints its numbers as JSON.

Usage: run.py <cielr binary, built with the fake-endpoint feature> <scenario> <seed> [idle seconds]

It starts the binary as `cielr acp`, plays Ciel over its stdio and the model through a fake
server, and fails when a request, an update or the workspace is not what the script says, so
work that was skipped cannot look like a saving. This process is outside what it measures: the
measured tree is every process below it, also one whose parent died.
"""

import ctypes
import json
import os
import queue
import random
import resource
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from statistics import median

import chatgpt as route
import tree

IDLE = 4
WORDS = "alpha beta gamma delta sigma store fetch parse token index queue panic width chunk".split()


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
    """A running `cielr acp`, driven as Ciel drives it."""

    def __init__(self, binary, scratch, upstream):
        env = {"HOME": f"{scratch}/user", "CIELR_HOME": f"{scratch}/home", "PATH": "/usr/bin:/bin",
               "LANG": "C.UTF-8", **{k: v for k, v in os.environ.items() if k in ("SSL_CERT_FILE", "MIMALLOC_PURGE_DELAY", "MIMALLOC_ARENA_EAGER_COMMIT")}, **route.env(upstream)}
        self.log = open(scratch / "stderr", "w+")
        self.started = time.time()
        self.process = subprocess.Popen([binary, *route.ARGS], env=env, cwd=scratch / "work",
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.log)
        self.lines, self.updates, self.id = queue.Queue(), [], 0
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
            return sent, at, message["result"]

    def initialize(self):
        """Returns the milliseconds from the spawn to the answer."""
        _, at, _ = self.call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        return (at - self.started) * 1000

    def end(self):
        self.process.stdin.close()
        route.want(self.process.wait(10) == 0, "cielr did not exit with 0")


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


def script(scenario, work, rng, prose):
    """The model's answers to the scenario's prompt: tool rounds, then a text."""
    rounds = []
    if scenario == "short":
        rounds = [[work.read(8000), work.read(16000)], [work.bash()]]
    if scenario == "rounds":
        # 10 calls in a random order, then the same kinds and sizes backwards. Every request holds
        # the results before it, and this way the bytes of all 21 together hardly depend on the order.
        kinds = [(work.read, 4000), (work.read, 12000), (work.read, 22000), (work.grep,), (work.write,),
                 (work.edit,), *[(work.bash,)] * 4]
        rng.shuffle(kinds)
        rounds = [[call(*size)] for call, *size in [*kinds, *reversed(kinds)]]
    return [*((calls, []) for calls in rounds), ([], [prose(40) for _ in range(20)])]


def main(binary, scenario, seed, idle):
    # Processes that lose their parent become children of this one, so they still count.
    ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)  # PR_SET_CHILD_SUBREAPER
    sys.setswitchinterval(0.0002)
    version = subprocess.run([binary, "--version"], capture_output=True, text=True, check=True).stdout.split()[1]
    # tmpfs, so the disk's speed is not measured. fsync then costs nothing, so a candidate gains
    # nothing by leaving one out.
    scratch = Path(tempfile.mkdtemp(prefix="cielr-judge-", dir="/dev/shm"))
    try:
        rng = random.Random(seed)
        write = prose(rng)
        for folder in "home", "user", "work":
            (scratch / folder).mkdir()
        # A copy of its own. Code pages that 2 running processes share would not count as private.
        binary = shutil.copy(binary, scratch / "cielr")
        route.sign_in(scratch / "home", version)
        work = Workspace(scratch / "work", rng, write)
        run = starts if scenario == "starts" else turn
        return run(binary, scenario, scratch, work, rng, write, idle)
    finally:
        for pid in tree.descendants(os.getpid()):
            os.kill(pid, signal.SIGKILL)
        shutil.rmtree(scratch)


def starts(binary, _, scratch, work, rng, write, __):
    """3 processes that each load the 150,000 token thread and end."""
    session, items, front = route.thread_150k(scratch / "home", work.folder, rng, write)
    upstream = route.Upstream(items, front)
    numbers = {"initialize_ms": [], "resume_ms": []}
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    for _ in range(3):
        acp = Acp(binary, scratch, upstream)
        numbers["initialize_ms"].append(acp.initialize())
        numbers["resume_ms"].append(resume(acp, session, work))
        acp.end()
    return {**numbers, "cpu_ms": cpu_ms(before)}


def resume(acp, session, work):
    params = {"sessionId": session, "cwd": str(work.folder), "mcpServers": []}
    sent, at, _ = acp.call("session/resume", params)
    return (at - sent) * 1000


def cpu_ms(before):
    """CPU of every child since `before`, with the children each of them waited for."""
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    return (after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime) * 1000


def turn(binary, scenario, scratch, work, rng, write, idle):
    """A thread that is new or, for `resume`, holds 150,000 tokens, its turn, then idle time."""
    session, upstream = None, None
    if scenario == "resume":
        session, items, front = route.thread_150k(scratch / "home", work.folder, rng, write)
        upstream = route.Upstream(items, front)
    upstream = upstream or route.Upstream()
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    sampler = tree.Sampler(os.getpid())
    sampler.start()
    acp = Acp(binary, scratch, upstream)
    numbers = {"initialize_ms": [acp.initialize()]}

    if session:
        numbers["resume_ms"] = [resume(acp, session, work)]
        loaded = time.time()
        time.sleep(1)
        numbers["loaded_private_mib"] = median(sampler.private(loaded + 0.5, time.time()))
    else:
        session = acp.call("session/new", {"cwd": str(work.folder), "mcpServers": []})[2]["sessionId"]
    if scenario != "idle":
        if scenario != "resume":
            acp.call("session/set_config_option", {"sessionId": session, "configId": "mode", "value": "full"})
        answers = script(scenario, work, rng, write)
        prompt = write(300)
        sent = say(acp, session, upstream, work, prompt, answers)
        numbers |= latencies(scenario, acp, upstream, sent, scratch)
        numbers["peak_private_mib"] = max(sampler.private(sent, time.time()))
        numbers["request_bytes"] = sum(size for _, size in upstream.requests)
        numbers["first_request_bytes"] = upstream.requests[0][1]

    active = time.time()
    sampler.wait = sampler.IDLE
    time.sleep(idle / 2)
    pids = tree.descendants(os.getpid())
    switched = tree.switches(pids)
    time.sleep(idle / 2)
    end = time.time()
    numbers["idle_switches"] = tree.switches(pids) - switched
    numbers["idle_private_mib"] = median(sampler.private(end - idle / 2, end))
    sampler.stop()
    numbers["pss_mib_s"] = sampler.mib_seconds(acp.started, end)
    acp.end()
    leftovers = tree.descendants(os.getpid())
    route.want(not leftovers, f"processes outlived cielr: {leftovers}")
    numbers["cpu_ms"] = cpu_ms(before)

    route.want(files_of(work.folder) == work.files, "the workspace is not as the calls leave it")
    if scenario != "idle":
        # What the thread's log holds: a new process must send the whole thread again.
        later = Acp(binary, scratch, upstream)
        later.initialize()
        resume(later, session, work)
        say(later, session, upstream, work, "And now?", [([], ["Done."])])
        later.end()
    if scenario == "short":
        # What a new thread's requests start with, at 4 bytes a token, without the project's file.
        rules = work.files["AGENTS.md"].strip()
        system = upstream.front["system"].replace(str(scratch), "").replace(rules, "")
        tools = json.dumps(upstream.front["tools"])
        numbers |= {"front": system + tools, "prompt_tokens": len(system) / 4,
                    "front_tokens": (len(system) + len(tools)) / 4}
    return numbers


def say(acp, session, upstream, work, prompt, answers):
    """Sends a prompt, and checks what the model was asked and what the client was shown."""
    upstream.turn(prompt, work.folder, answers)
    acp.updates.clear()
    params = {"sessionId": session, "prompt": [{"type": "text", "text": prompt}]}
    try:
        sent, _, result = acp.call("session/prompt", params)
    finally:
        route.want(not upstream.errors, f"the model's requests: {upstream.errors}")
    route.want(result["stopReason"] == "end_turn", f"the turn ended with {result}")
    route.want(not upstream.answers, f"{len(upstream.answers)} scripted answers were never asked for")
    shown = "".join(update["content"]["text"] for _, update in acp.updates
                    if update["sessionUpdate"] == "agent_message_chunk")
    route.want(shown == "".join(answers[-1][1]), "the client was not shown the model's text")
    done = [update for _, update in acp.updates if update.get("status") == "completed"]
    route.want(len(done) == sum(len(calls) for calls, _ in answers), "not every call completed")
    return sent


def latencies(scenario, acp, upstream, sent, scratch):
    """The turn's delays in ms, each measured from the outside."""
    arrived = [at for at, _ in upstream.requests]
    name = "resumed_request_ms" if scenario == "resume" else "first_request_ms"
    numbers = {name: [(arrived[0] - sent) * 1000]}
    if (ended := scratch / "ended").exists():
        # From the command's last act to the end of the next request.
        numbers["tool_to_request_ms"] = [
            (min(at for at in arrived if at > end) - end) * 1000 for end in map(float, ended.read_text().split())]
    # From when a piece of text left the model until the client had received all of it.
    chunks = [(at, len(update["content"]["text"])) for at, update in acp.updates
              if update["sessionUpdate"] == "agent_message_chunk"]
    numbers["text_to_update_ms"], due, had = [], 0, 0
    for at_sent, piece in upstream.text_sent:
        due += len(piece)
        while had < due:
            at, size = chunks.pop(0)
            had += size
        numbers["text_to_update_ms"].append((at - at_sent) * 1000)
    return numbers


if __name__ == "__main__":
    binary, scenario, seed, *idle = sys.argv[1:]
    print(json.dumps(main(os.path.abspath(binary), scenario, seed, float(idle[0]) if idle else IDLE)))
