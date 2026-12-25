"""Plays Ciel, the providers and MCP servers for the shipped `cielr`, whose functions and constants
`layout.py` notes: session.py <cielr binary> open | turns
Prints how many MiB of the binary the process held at the end of some parts.

cielR runs the code that it runs for a user, so nothing here is simpler than there. Ciel's lines have
the shape of `reference/wire/`, with Ciel's own MCP server in each activation. The providers have
their real names, which cielR asks a name server for, and certificates like the real ones.

For that the session has a network of its own (Linux only, no root needed), with nothing else on it.
So no request can reach a provider either.
"""

import base64
import contextlib
import ctypes
import fcntl
import functools
import inspect
import json
import os
import queue
import random
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
sys.path.insert(0, str(ROOT / "scripts/judge"))
import chatgpt  # noqa: E402
import tree  # noqa: E402
from run import Workspace, prose  # noqa: E402

WIRE = ROOT / "reference/wire"
CIEL, PROXY = 8931, 3128
AUTHORITIES = Path("/etc/ssl/certs/ca-certificates.crt")
# The keys of the chains that these hosts have, from the root on. Many other servers have RSA only.
CHAINS = {
    "google": (["P-384", "P-256", "P-256"], ["api.openai.com", "api.anthropic.com"]),
    "letsencrypt": (["P-384", "P-384", "P-256"], ["auth.openai.com"]),
    "rsa": ([4096, 2048, 2048], ["tools.example.com"]),
}
MODELS = {"chatgpt": "gpt-6-astra", "openai": "gpt-6-sol", "anthropic": "claude-opus-5-6"}
KEYS = {"openai": "OPENAI_API_KEY", "anthropic": "ANTHROPIC_API_KEY"}
PICTURE = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
# Under valgrind an answer can take minutes.
PATIENCE = 900


def own_network(folder):
    """Moves this process into a network of its own, with the session's name server and authorities."""
    libc = ctypes.CDLL(None, use_errno=True)

    def call(name, *arguments):
        if getattr(libc, name)(*arguments):
            raise OSError(ctypes.get_errno(), f"{name}: {os.strerror(ctypes.get_errno())}")

    user, group = os.getuid(), os.getgid()
    call("unshare", 0x10000000 | 0x20000 | 0x40000000)  # CLONE_NEWUSER, CLONE_NEWNS, CLONE_NEWNET
    for name, text in ("setgroups", "deny"), ("uid_map", f"{user} {user} 1"), ("gid_map", f"{group} {group} 1"):
        Path("/proc/self", name).write_text(text)
    call("mount", b"none", b"/", None, 1 << 18 | 1 << 14, None)  # MS_PRIVATE, MS_REC
    (folder / "resolv.conf").write_text("nameserver 127.0.0.1\n")
    for source, target in (folder / "resolv.conf", "/etc/resolv.conf"), (folder / "authorities.pem", AUTHORITIES):
        call("mount", bytes(source), os.path.realpath(target).encode(), None, 1 << 12, None)  # MS_BIND
    with socket.socket() as any_socket:
        fcntl.ioctl(any_socket, 0x8914, struct.pack("16sh", b"lo", 1))  # SIOCSIFFLAGS, IFF_UP


def certificates(folder):
    """A certificate with its chain for each group of hosts, and the machine's authorities with ours."""
    def openssl(*arguments):
        subprocess.run(["openssl", *map(str, arguments)], cwd=folder, check=True, capture_output=True)

    trusted = [AUTHORITIES.read_text()]
    for name, (keys, hosts) in CHAINS.items():
        for place, key in enumerate(keys):
            here, above = f"{name}{place}", f"{name}{place - 1}"
            kind = ["rsa", "-pkeyopt", f"rsa_keygen_bits:{key}"] if isinstance(key, int) else ["ec", "-pkeyopt", f"ec_paramgen_curve:{key}"]
            new = ["req", "-newkey", *kind, "-nodes", "-keyout", f"{here}.key", "-subj", f"/CN={here}"]
            if place == 0:
                openssl(*new, "-x509", "-out", f"{here}.pem", "-addext", "keyUsage=critical,keyCertSign")
                trusted.append((folder / f"{here}.pem").read_text())
                continue
            leaf = place == len(keys) - 1
            (folder / "extensions").write_text(
                "subjectAltName=" + ",".join(f"DNS:{host}" for host in hosts) + "\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n"
                if leaf else "basicConstraints=critical,CA:TRUE,pathlen:0\nkeyUsage=critical,keyCertSign\n")
            openssl(*new, "-out", "request")
            openssl("x509", "-req", "-in", "request", "-CA", f"{above}.pem", "-CAkey", f"{above}.key", "-CAcreateserial",
                    "-out", f"{here}.pem", "-extfile", "extensions", "-sha384" if keys[place - 1] == "P-384" else "-sha256")
        (folder / f"{name}.pem").write_text((folder / f"{name}2.pem").read_text() + (folder / f"{name}1.pem").read_text())
    (folder / "authorities.pem").write_text("".join(trusted))


def answer_names():
    """A name server for which every name is this machine. It has no IPv6 address of any."""
    server = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    server.bind(("127.0.0.1", 53))
    while True:
        asked, client = server.recvfrom(512)
        end = asked.index(b"\0", 12) + 5
        found = asked[end - 3] == 1  # the type A
        record = b"\xc0\x0c\0\1\0\1\0\0\0\x3c\0\4\x7f\0\0\1" if found else b""
        server.sendto(asked[:2] + b"\x81\x80\0\1\0" + bytes([found]) + b"\0\0\0\0" + asked[12:end] + record, client)


class Provider(BaseHTTPRequestHandler):
    """Answers the providers' requests on port 443 and those to Ciel's MCP server on its own port. The
    session scripts what the model says."""

    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True

    def setup(self):
        if self.server.tls:
            self.request = self.server.tls.wrap_socket(self.request, server_side=True)
        self.server.open.append(self.request)
        super().setup()

    def do_HEAD(self):
        self.answer(200)

    def do_POST(self):
        body = self.body()
        if self.path.endswith("/token"):
            return self.answer(200, {"access_token": "token-2", "refresh_token": "refresh-2", "expires_in": 3600,
                                     "scope": "chatgpt.tokens.use.direct"})
        if self.path == "/mcp":
            return self.tools(json.loads(body))
        items = self.server.script.get_nowait() if not self.server.script.empty() else ["The script has no answer left."]
        if isinstance(items, int):
            return self.answer(items, {"error": {"type": "overloaded_error", "message": "Try again."}}, {"retry-after": "1"})
        self.start("text/event-stream")
        self.server.answers += 1
        write = anthropic if self.path == "/v1/messages" else responses
        for event in write(items, self.server.answers):
            if event == "cut":
                self.close_connection = True
                return self.request.shutdown(socket.SHUT_RDWR)
            if isinstance(event, threading.Event):
                event.wait(PATIENCE)
                continue
            time.sleep(0.003)
            self.piece(event)
        self.wfile.write(b"0\r\n\r\n")

    def do_DELETE(self):
        self.answer(200)

    def body(self):
        if "content-length" in self.headers:
            return self.rfile.read(int(self.headers["content-length"]))
        parts = []
        while size := int(self.rfile.readline(), 16):
            parts.append(self.rfile.read(size))
            self.rfile.readline()
        self.rfile.readline()
        return b"".join(parts)

    def start(self, kind):
        self.send_response(200)
        self.send_header("content-type", kind)
        self.send_header("transfer-encoding", "chunked")
        self.send_header("x-request-id", "req_1")
        self.end_headers()

    def piece(self, event):
        data = f"event: {event.get('type', 'message')}\ndata: {json.dumps(event)}\n\n".encode()
        self.wfile.write(b"%x\r\n%s\r\n" % (len(data), data))

    def answer(self, status, body=None, headers={}):
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        for name, value in {"content-type": "application/json", "content-length": len(data), **headers}.items():
            self.send_header(name, str(value))
        self.end_headers()
        self.wfile.write(data)

    def tools(self, asked):
        """Ciel's MCP server lists more tools after a search, and answers in event streams. The other
        server answers in plain JSON."""
        ciel = not self.server.tls
        method, name = asked.get("method"), asked.get("params", {}).get("name")
        if "id" not in asked:
            return self.answer(202)
        self.server.searched |= name == "tool_search"
        names = ["tool_search", "delegate_task", "task_status", "link_pull_request"] + ["open_preview"] * self.server.searched
        result = tool_answer(method, name, names if ciel else ["search_issues", "comment"])
        message = {"jsonrpc": "2.0", "id": asked["id"], "result": result}
        if method == "initialize":
            return self.answer(200, message, {"mcp-session-id": "mcp-1"})
        if not ciel:
            return self.answer(200, message)
        self.start("text/event-stream")
        self.piece(message)
        self.wfile.write(b"0\r\n\r\n")

    def log_message(self, *_):
        pass


# An MCP server of the user's own is a program that reads lines. It gets this function's text too.
def tool_answer(method, name, names):
    text = {"type": "string", "description": "What to look for."}
    schema = {"type": "object", "properties": {"text": text}, "required": ["text"]}
    if method == "initialize":
        return {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "tools", "version": "1"}}
    if method == "tools/list":
        return {"tools": [{"name": name, "description": f"Does {name}.", "inputSchema": schema} for name in names]}
    return {"content": [{"type": "text", "text": f"ran {name}"}]}


NOTES = inspect.getsource(tool_answer) + """
import json, sys
for line in sys.stdin:
    asked = json.loads(line)
    if "id" in asked:
        result = tool_answer(asked["method"], asked.get("params", {}).get("name"), ["add_note", "find_notes"])
        print(json.dumps({"jsonrpc": "2.0", "id": asked["id"], "result": result}), flush=True)
"""


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, port, tls=None):
        super().__init__(("127.0.0.1", port), Provider)
        # What the model says to the next requests, each a list of items or the status of a refusal.
        self.tls, self.script, self.open, self.answers, self.searched = tls, queue.Queue(), [], 0, False
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def handle_error(self, *_):
        if not isinstance(sys.exception() if hasattr(sys, "exception") else sys.exc_info()[1], OSError):
            super().handle_error(*_)

    def drop(self):
        """Closes every connection, as a server does with an idle one. cielR resumes the TLS session."""
        while self.open:
            with contextlib.suppress(OSError):
                self.open.pop().shutdown(socket.SHUT_RDWR)


def pieces(text, size=5):
    return [text[at:at + size] for at in range(0, len(text), size)]


def responses(items, number):
    """An answer of OpenAI's. An item is a text, a call `(tool, arguments, ...)`, or a mark that goes
    through as it is. Each answer starts with a thought."""
    yield {"type": "response.created", "response": {"id": f"resp_{number}", "status": "in_progress"}}
    done = []
    for index, item in enumerate([None, *items]):
        at = {"output_index": index, "item_id": f"item_{number}_{index}"}
        if item is None:
            whole = {"type": "reasoning", "id": at["item_id"], "encrypted_content": "c2VjcmV0" * 100,
                     "summary": [{"type": "summary_text", "text": "I look at the files first."}]}
            empty, kind, text = {"summary": []}, "reasoning_summary_text", whole["summary"][0]["text"]
            place = {"summary_index": 0}
        elif isinstance(item, tuple):
            space, _, name = item[0].rpartition(".")
            text, kind, place = json.dumps(item[1]), "function_call_arguments", {}
            whole = {"type": "function_call", "id": at["item_id"], "call_id": f"call_{number}_{index}",
                     "namespace": space or "cielr", "name": name, "arguments": text, "status": "completed"}
            empty = {"arguments": "", "status": "in_progress"}
        elif item == "cut" or isinstance(item, threading.Event):
            yield item
            continue
        else:
            text, kind, place = item, "output_text", {"content_index": 0}
            whole = {"type": "message", "id": at["item_id"], "role": "assistant", "status": "completed",
                     "content": [{"type": "output_text", "text": text, "annotations": []}]}
            empty = {"content": [], "status": "in_progress"}
        yield {"type": "response.output_item.added", **at, "item": {**whole, **empty}}
        for piece in pieces(text):
            yield {"type": f"response.{kind}.delta", **at, **place, "delta": piece}
        yield {"type": f"response.{kind}.done", **at, **place, "arguments" if kind.startswith("function") else "text": text}
        yield {"type": "response.output_item.done", **at, "item": whole}
        done.append(whole)
    yield {"type": "response.completed", "response": {"id": f"resp_{number}", "status": "completed", "output": done, "usage": {
        "input_tokens": 9600, "input_tokens_details": {"cached_tokens": 9000}, "output_tokens": 90,
        "output_tokens_details": {"reasoning_tokens": 20}, "total_tokens": 9690}}}


def anthropic(items, number):
    """An answer of Anthropic's, with the same items."""
    yield {"type": "message_start", "message": {
        "id": f"msg_{number}", "type": "message", "role": "assistant", "content": [], "stop_reason": None,
        "usage": {"input_tokens": 600, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 9000, "output_tokens": 1}}}
    for index, item in enumerate([None, *items]):
        if item is None:
            block = {"type": "thinking", "thinking": "", "signature": ""}
            deltas = [{"type": "thinking_delta", "thinking": "I look at the files first."},
                      {"type": "signature_delta", "signature": "c2lnbmF0dXJl"}]
        elif isinstance(item, tuple):
            space, _, name = item[0].rpartition(".")
            block = {"type": "tool_use", "id": f"toolu_{number}_{index}", "name": f"mcp__{space}__{name}" if space else name, "input": {}}
            deltas = [{"type": "input_json_delta", "partial_json": piece} for piece in pieces(json.dumps(item[1]))]
        else:
            block = {"type": "text", "text": ""}
            deltas = [{"type": "text_delta", "text": piece} for piece in pieces(item)]
        yield {"type": "content_block_start", "index": index, "content_block": block}
        yield from ({"type": "content_block_delta", "index": index, "delta": delta} for delta in deltas)
        yield {"type": "content_block_stop", "index": index}
    called = any(isinstance(item, tuple) for item in items)
    yield {"type": "message_delta", "delta": {"stop_reason": "tool_use" if called else "end_turn", "stop_sequence": None},
           "usage": {"output_tokens": 90}}
    yield {"type": "message_stop"}


def proxy():
    """An HTTP proxy that passes everything on to the providers."""
    def copy(source, target):
        with contextlib.suppress(OSError):
            while data := source.recv(1 << 16):
                target.sendall(data)
            target.shutdown(socket.SHUT_WR)

    def serve(client):
        head = b""
        while b"\r\n\r\n" not in head:
            head += client.recv(4096)
        client.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
        server = socket.create_connection(("127.0.0.1", 443))
        threading.Thread(target=copy, args=[server, client], daemon=True).start()
        copy(client, server)

    listener = socket.create_server(("127.0.0.1", PROXY))
    while True:
        threading.Thread(target=serve, args=[listener.accept()[0]], daemon=True).start()


class Ciel:
    """Ciel's side of a running `cielr acp`. Its messages are those of `reference/wire/`."""

    def __init__(self, scratch, provider, work, route, **env):
        self.scratch, self.provider, self.work, self.route = scratch, provider, work, route
        env = {"HOME": f"{scratch}/user", "CIELR_HOME": f"{scratch}/home", "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8",
               "CIEL_THREAD_ID": "thread-1", **({KEYS[route]: "sk-layout"} if route in KEYS else {}), **env}
        self.errors = open(scratch / "stderr", "w+")
        self.process = subprocess.Popen([scratch / "cielr", "acp", "--route", route], env=env, cwd=work.folder,
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.errors)
        self.heard, self.news, self.number = [], threading.Condition(), 1 << 30
        threading.Thread(target=self.read, daemon=True).start()
        lines = (json.loads(line)["message"] for line in open(WIRE / "close-and-resume.ndjson") if '"from":"client"' in line)
        self.fixture = {line["method"]: line["params"] for line in lines}
        self.call("initialize", self.fixture["initialize"])

    def read(self):
        for line in self.process.stdout:
            with self.news:
                self.heard.append(json.loads(line))
                self.news.notify_all()
        with self.news:
            self.heard.append(None)
            self.news.notify_all()

    def wait(self, wanted, since=0):
        with self.news:
            while True:
                for message in self.heard[since:]:
                    if message is None:
                        self.errors.seek(0)
                        raise SystemExit(f"cielr ended: {self.errors.read()[-600:]}")
                    if wanted(message):
                        return message
                since = len(self.heard)
                if not self.news.wait(PATIENCE):
                    raise SystemExit(f"cielr went silent after {self.heard[-1:]}")

    def update(self, since=0, **fields):
        """Waits for an update with these fields."""
        self.wait(lambda message: fields.items() <= message.get("params", {}).get("update", {}).items(), since)

    def turns_end(self, since, count):
        """Waits until that many turns ended. A command that ends in the background starts one of its own."""
        ends = []

        def ended(message):
            if message.get("params", {}).get("_meta", {}).get("cielr", {}).get("turnEnd"):
                ends.append(message)
            return len(ends) == count
        self.wait(ended, since)

    def send(self, method, params, **number):
        line = json.dumps({"jsonrpc": "2.0", **number, "method": method, "params": params})
        self.process.stdin.write(line.encode() + b"\n")
        self.process.stdin.flush()

    def ask(self, method, params):
        """Sends a request and returns a function that waits for its answer."""
        self.number += 1
        number = self.number
        self.send(method, params, id=number)
        return lambda: self.wait(lambda message: message.get("id") == number and "method" not in message)

    def call(self, method, params):
        answer = self.ask(method, params)()
        if "result" not in answer:
            raise SystemExit(f"{method}: {answer}")
        return answer["result"]

    def activate(self, method, **more):
        """Opens a thread as Ciel does, with its own MCP server and the options of the user's choice."""
        params = {**self.fixture["session/resume"], "cwd": str(self.work.folder), **more}
        if method == "session/new":
            del params["sessionId"]
        server = params["mcpServers"][0]
        server["url"] = f"http://127.0.0.1:{CIEL}/mcp"
        # Only the routes that load a tool late in a way of their own get the second header.
        server["headers"] = [{**header, "value": "Bearer ciel" if header["value"] == "<any>" else header["value"]}
                             for header in server["headers"][:1 if self.route == "anthropic" else 2]]
        result = self.call(method, params)
        self.session = result.get("sessionId", params.get("sessionId"))
        for option, value in ("model", MODELS[self.route]), ("reasoningEffort", "high"), ("mode", "full"):
            self.call("session/set_config_option", {"sessionId": self.session, "configId": option, "value": value})

    def prompt(self, text, *blocks, told=None):
        """Sends a prompt. The first one of a thread carries Ciel's instructions, `told`."""
        shown = text
        if told:
            shown = f"<t3_code_instructions>\n{told}\n</t3_code_instructions>\n\n<user_request>\n{text}\n</user_request>"
            blocks = [{"type": "text", "text": f"<runtime_info>{told[:500]}</runtime_info>"}, *blocks]
        return self.ask("session/prompt", {
            "sessionId": self.session, "prompt": [{"type": "text", "text": shown}, *blocks],
            "_meta": {"cielr": {"request": {"from": "user", "text": text}}}})

    def turn(self, text, *answers, told=None, ends="end_turn"):
        """A prompt and all that the model says to it."""
        self.script(*answers)
        self.ended(self.prompt(text, told=told), ends)

    def script(self, *answers):
        for answer in answers:
            self.provider.script.put(answer)

    def ended(self, answer, ends="end_turn"):
        answer, left = answer(), self.provider.script.qsize()
        if answer.get("result", {}).get("stopReason", "error") != ends or left:
            raise SystemExit(f"a turn ended with {answer}, and {left} answers are left")

    def show(self, what):
        time.sleep(0.5)
        held = tree.file_pages(self.process.pid, self.scratch / "cielr")
        print(f"{what}: {held:.2f} MiB of the binary in memory", flush=True)

    def end(self):
        self.call("session/close", {"sessionId": self.session})
        self.process.stdin.close()
        if self.process.wait(PATIENCE):
            raise SystemExit(f"cielr exited with {self.process.returncode}")


def everyday(start, work, write):
    """A new thread with every kind of tool, and then what often happens in one."""
    ciel = start("chatgpt")
    ciel.activate("session/new")
    told = write(5000)
    ciel.turn(
        "Repair the parser.",
        [work.grep(), ("find", {"pattern": "*.rs"}), ("ls", {})],
        [work.read(8000), work.read(24000)],
        [work.edit()],
        [work.write(), work.bash()],
        [("todo_write", {"todos": [{"content": "Test it", "status": "in_progress"}]})],
        [("ciel.tool_search", {"text": "preview"})],
        [("ciel.open_preview", {"text": "/"})],
        [write(800)],
        told=told)
    ciel.provider.drop()
    ciel.turn("And now?", [work.bash()], ["Done."])
    ciel.show("after a turn")

    since = len(ciel.heard)
    ciel.script([("bash", {"command": "sleep 1"})], ["Only that one."])
    first = ciel.prompt("Describe each file.")
    ciel.update(since, sessionUpdate="tool_call_update", status="in_progress")
    second = ciel.prompt("Only main.rs, see the picture.", {"type": "image", "data": PICTURE, "mimeType": "image/png"})
    first()
    ciel.ended(second)

    since, hold = len(ciel.heard), threading.Event()
    ciel.script(["Let me think.", hold])
    stopped = ciel.prompt("Rewrite it all.")
    ciel.update(since, sessionUpdate="agent_message_chunk")
    ciel.send("session/cancel", {"sessionId": ciel.session})
    ciel.ended(stopped, "cancelled")
    hold.set()

    ciel.turn("Go on.", 503, ["Here it", "cut"], ends="error")
    ciel.turn("Go on.", ["Here it is."])

    ciel.script([("bash", {"command": "sleep 2; echo built", "background": True})], ["I wait for it."], ["It is built."])
    since = len(ciel.heard)
    ciel.prompt("Build it.")()
    ciel.turns_end(since, 2)

    ciel.turn(
        "Look at the issues.",
        [("mcp.find_tools", {"query": "issues notes"})],
        [("tracker.search_issues", {"text": "parser"}), ("notes.add_note", {"text": "parser"})],
        ["One is open."])
    ciel.turn("/compact", ["The user had the parser repaired."])
    ciel.turn("Which file was it?", ["The parser."], told=told)
    ciel.end()


def resumed(start, work, write, session):
    """A long thread that goes on behind a proxy, with a sign-in that is due for its refresh."""
    auth = start.args[0] / "home/auth.json"
    accounts = json.loads(auth.read_text())
    accounts["chatgpt"]["registrations"][0]["tokens"].update(refresh_token="refresh-1", expires_at=int(time.time()) - 60)
    auth.write_text(json.dumps(accounts))
    ciel = start("chatgpt", HTTPS_PROXY=f"http://127.0.0.1:{PROXY}")
    ciel.activate("session/resume", sessionId=session)
    ciel.turn("Read it again.", [work.read(10000)], [write(800)], told=write(5000))
    ciel.show("long thread")
    ciel.end()


def other_routes(start, work, write):
    for route in KEYS:
        ciel = start(route)
        ciel.activate("session/new")
        ciel.turn("Repair the parser.", [work.grep(), work.edit()], [("ciel.task_status", {"text": "1"}), work.bash()],
                  [write(800)], told=write(5000))
        ciel.end()


def sign_in(home, version):
    """The sign-in and the settings of the user, who has 2 MCP servers."""
    chatgpt.sign_in(home, version)
    status = json.loads((home / "status/chatgpt.json").read_text())
    for route, model in MODELS.items():
        models = [{**status["models"][0], "id": model}]
        chatgpt.write(home / f"status/{route}.json", json.dumps({**status, "route": route, "models": models}))
    chatgpt.write(home / "notes.py", NOTES)
    chatgpt.write(home / "mcp.json", json.dumps({"mcpServers": {
        "tracker": {"type": "http", "url": "https://tools.example.com/mcp", "headers": {"Authorization": "Bearer tracker"}},
        "notes": {"command": sys.executable, "args": [str(home / "notes.py")]}}}))


def tls(folder):
    """Picks the chain of the host that the client names."""
    contexts = {}
    for name, (_, hosts) in CHAINS.items():
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(folder / f"{name}.pem", folder / f"{name}2.key")
        context.set_alpn_protocols(["http/1.1"])
        contexts |= dict.fromkeys(hosts, context)

    def choose(connection, host, _):
        connection.context = contexts[host]
    context.sni_callback = choose
    return context


def main(binary, what):
    scratch = Path(tempfile.mkdtemp(prefix="cielr-layout-", dir="/dev/shm"))
    try:
        for folder in "home", "user", "work/.git", "tls":
            (scratch / folder).mkdir(parents=True)
        (scratch / "work/.git/HEAD").write_text("ref: refs/heads/main\n")
        shutil.copy(binary, scratch / "cielr")
        version = subprocess.run([scratch / "cielr", "--version"], capture_output=True, text=True, check=True)
        sign_in(scratch / "home", version.stdout.split()[1])
        certificates(scratch / "tls")
        own_network(scratch / "tls")
        threading.Thread(target=answer_names, daemon=True).start()
        threading.Thread(target=proxy, daemon=True).start()
        provider = Server(443, tls(scratch / "tls"))
        Server(CIEL)
        rng = random.Random(1)
        write = prose(rng)
        work = Workspace(scratch / "work", rng, write)
        start = functools.partial(Ciel, scratch, provider, work)
        if what == "open":
            ciel = start("chatgpt")
            ciel.activate("session/new")
            ciel.show("empty thread")
            return ciel.end()
        everyday(start, work, write)
        session, *_ = chatgpt.thread_150k(scratch / "home", work.folder, rng, write)
        resumed(start, work, write, session)
        other_routes(start, work, write)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    main(os.path.abspath(sys.argv[1]), sys.argv[2])
