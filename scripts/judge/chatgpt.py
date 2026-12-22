"""The ChatGPT route's side of a run: a fake sign-in, a fake Responses server and a 150,000
token thread.

`run.py` needs these of a route: `ARGS`, `sign_in`, `cache_status`, `env`, `thread_150k` and an
`Upstream` with `turn`, `requests`, `inputs`, `front` and `errors`. A Claude route adds a module with the same names, whose
`Upstream` speaks Anthropic's API to the real `claude` binary, as spike/claude-persistent.mjs does.
"""

import base64
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ARGS = ["acp", "--route", "chatgpt"]
MODEL = "gpt-6-astra"
TOOLS = "read bash edit write grep find ls ask_user todo_write propose_plan".split()

# Headers that differ from run to run.
OWN_HEADERS = ["authorization", "host", "content-length"]

# How long the fake model thinks before its first event, and between 2 pieces of text.
THINKING, BETWEEN = 0.05, 0.01


def env(upstream):
    return {"CIELR_TEST_RESPONSES_URL": f"http://127.0.0.1:{upstream.server.server_port}/v1/responses"}


def sign_in(home):
    """A sign-in that is not due for a refresh."""
    tokens = {"access_token": "judge-token", "expires_at": int(time.time()) + 86400}
    account = {"id": 1, "client_id": "judge", "subject": "judge", "tokens": tokens,
               "scopes": ["chatgpt.tokens.use.direct"]}
    route = {"host_id": "urn:uuid:00000000-0000-4000-8000-000000000000", "current": 1,
             "registrations": [account]}
    write(home / "auth.json", json.dumps({"chatgpt": route}))


def cache_status(home, version):
    """The status cache `cielr status` would write."""
    model = {"id": MODEL, "label": "GPT-6 Astra", "default": True, "contextWindow": 272000,
             "efforts": ["low", "medium", "high"], "defaultEffort": "medium", "images": True}
    write(home / "status/chatgpt.json", json.dumps({
        "format": 1, "version": version, "route": "chatgpt", "builtAtMs": 0, "state": "ready",
        "claude": {"claudePath": None, "configDir": None}, "detail": "",
        "checkedAt": "2026-12-01T12:00:00Z", "models": [model]}))


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(0o600)


def message(role, *content):
    return {"type": "message", "role": role, "content": list(content)}


def text_part(text):
    return {"type": "input_text", "text": text}


def output_item(call_id, name, output):
    return {"type": "function_call_output", "call_id": call_id, "namespace": "cielr",
            "name": name, "output": output}


def call_item(call_id, name, arguments):
    return {"type": "function_call", "id": f"fc_{call_id}", "call_id": call_id, "namespace": "cielr",
            "name": name, "arguments": json.dumps(arguments), "status": "completed"}


def reasoning_item(id, secret):
    return {"type": "reasoning", "id": f"rs_{id}", "encrypted_content": secret,
            "summary": [{"type": "summary_text", "text": "Next step."}]}


def answer_item(id, text):
    return {"type": "message", "id": f"msg_{id}", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]}


class Upstream:
    """A fake Responses server that plays the model and checks every request.

    `history` holds what the next request's `input` must be, after the system prompt. An entry is
    an item, or for what cielR writes itself `(role or call id, texts it must hold)`.
    """

    def __init__(self, history=(), front=None):
        self.history = list(history)
        # What every request of the thread must hold besides its `input`, and the system prompt.
        # `front` gives what is known of it, and the first request the rest.
        self.known, self.front = front or {}, None
        self.answers = []
        # Of each request: what it held besides `front`. The judge compares it with main's.
        self.inputs = []
        # Of each request: when its body ended, its body's size. Of each piece of text: when it left.
        self.requests, self.text_sent, self.errors = [], [], []
        upstream = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            disable_nagle_algorithm = True

            def do_HEAD(self):
                self.send_response(200)
                self.send_header("content-length", "0")
                self.end_headers()

            def do_POST(self):
                body = self.read_body()
                upstream.requests.append((time.time(), len(body)))
                try:
                    answer = upstream.check(self.headers, json.loads(body))
                except Exception as error:
                    upstream.errors.append(f"request {len(upstream.requests)}: {error!r}"[:600])
                    self.send_response(400)
                    self.send_header("content-length", "2")
                    self.end_headers()
                    self.wfile.write(b"{}")
                    return
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("transfer-encoding", "chunked")
                self.end_headers()
                for event in upstream.events(answer):
                    data = f"data: {json.dumps(event)}\n\n".encode()
                    self.wfile.write(b"%x\r\n%s\r\n" % (len(data), data))
                self.wfile.write(b"0\r\n\r\n")

            def read_body(self):
                if "content-length" in self.headers:
                    return self.rfile.read(int(self.headers["content-length"]))
                body = bytearray()
                while size := int(self.rfile.readline(), 16):
                    body += self.rfile.read(size)
                    self.rfile.readline()
                self.rfile.readline()
                return bytes(body)

            def log_message(self, *_):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def turn(self, prompt, cwd, answers):
        """Scripts the model for one prompt. Each answer is `(calls, text pieces)`, each call
        `(tool, arguments, texts its output must hold)`."""
        self.history.append(("user", [prompt]))
        if len(self.history) == 1:
            self.history.append(("developer", [str(cwd)]))
        self.answers = list(answers)

    def check(self, headers, body):
        """Compares a request with `history` and returns the model's answer to it."""
        want(headers.get("authorization") == "Bearer judge-token", "the token is wrong")
        want(self.answers, "the script has no answer left")
        want(body["model"] == MODEL and body["stream"] is True, "the settings are wrong")
        system, *items = body.pop("input")
        self.inputs.append(items)
        sent = {name.lower(): value for name, value in headers.items()}
        front = {**body, "system": system["content"], "headers": sorted(
            f"{name}: {value}" for name, value in sent.items() if name not in OWN_HEADERS)}
        offered = [tool["name"] for group in body["tools"] for tool in group["tools"]]
        want(not set(TOOLS) - set(offered), f"tools are missing from {offered}")
        want(front.items() >= self.known.items(), "the system prompt or the tools are not the thread's")
        self.front = self.front or front
        want(front == self.front, "the system prompt, the tools or a setting changed during the thread")
        want(len(items) == len(self.history), f"{len(items)} items, not {len(self.history)}")
        for index, (item, wanted) in enumerate(zip(items, self.history)):
            want(matches(item, wanted), f"item {index} is {str(item)[:200]}, not {str(wanted)[:200]}")
        return self.answers.pop(0)

    def events(self, answer):
        """An answer as Responses events. What it adds to the thread goes into `history`."""
        calls, pieces = answer
        number = len(self.history)
        items = [reasoning_item(number, "c2VjcmV0" * 100)]
        if pieces:
            items.append(answer_item(number, "".join(pieces)))
        outputs = []
        for index, (tool, arguments, wanted) in enumerate(calls):
            call_id = f"call_{number}_{index}"
            items.append(call_item(call_id, tool, arguments))
            outputs.append((call_id, wanted))
        self.history += items + outputs

        time.sleep(THINKING)
        yield {"type": "response.created", "response": {"id": "resp", "status": "in_progress"}}
        for piece in pieces:
            time.sleep(BETWEEN)
            self.text_sent.append((time.time(), piece))
            yield {"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": piece}
        time.sleep(BETWEEN)
        for index, item in enumerate(items):
            yield {"type": "response.output_item.done", "output_index": index, "item": item}
        yield {"type": "response.completed", "response": {"id": "resp", "status": "completed", "usage": {
            "input_tokens": 1000, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 50,
            "output_tokens_details": {"reasoning_tokens": 10}, "total_tokens": 1050}}}


def want(ok, message):
    if not ok:
        raise ValueError(message)


def matches(item, wanted):
    if isinstance(wanted, dict):
        return plain(item) == plain(wanted)
    key, texts = wanted
    if item.get("call_id", item.get("role")) != key:
        return False
    parts = item["output"] if "output" in item else item["content"]
    held = parts if isinstance(parts, str) else "".join(part["text"] for part in parts)
    return all(text in held for text in texts)


def plain(item):
    """An item without the `type` a message may leave out and the detail level of its images."""
    drop = {"type", "detail"} if "role" in item else {"detail"}
    return {key: [plain(part) for part in value] if isinstance(value, list) else value
            for key, value in item.items() if key not in drop} if isinstance(item, dict) else item


def thread_150k(home, cwd, rng, prose):
    """Writes the log of a thread of 150,000 tokens at 4 bytes each: 400 items in 40 turns and
    the environment item, with 120 tool results of up to 50 KB and 2 images of 1 MiB. Sizes,
    order and content follow `rng`, and the total stays the same. Returns the session's id, its
    items and its front.
    """
    id = f"judge-{rng.getrandbits(64):016x}"
    limit = 50 * 1024
    fixed = 40 * (400 + 800) + 80 * 1200
    # 2 results are at the limit, and the rest share what is left, most of them small.
    shares = [min(15, rng.paretovariate(1.2)) for _ in range(118)]
    left = 600_000 - fixed - 2 * limit
    sizes = [limit, limit, *(int(left * share / sum(shares)) for share in shares)]
    rng.shuffle(sizes)

    blobs = home / f"sessions/{id}.blobs"
    blobs.mkdir(parents=True)
    pictures, names = {}, {}
    # One image in a user message (by turn) and one in a tool result (by its number).
    for name, place in ("1.png", rng.randrange(40)), ("2.png", rng.randrange(40, 120)):
        data = b"\x89PNG\r\n\x1a\n" + rng.randbytes(1024 * 1024 - 8)
        (blobs / name).write_bytes(data)
        url = f"data:image/png;base64,{base64.b64encode(data).decode()}"
        pictures[place], names[url] = {"type": "input_image", "image_url": url}, name

    def stored(value):
        """An item as the log holds it, where an image names its file."""
        if isinstance(value, list):
            return [stored(part) for part in value]
        if not isinstance(value, dict):
            return value
        if "image_url" in value:
            return {"type": "input_image", "blob": names[value["image_url"]], "mime": "image/png"}
        return {key: stored(part) for key, part in value.items()}

    records, items = [], []

    def add(kind, item, **call):
        items.append(item)
        records.append({kind: {**call, "item": stored(item)} if call else stored(item)})

    for turn in range(40):
        ask = [text_part(prose(400))]
        if turn in pictures:
            ask.append(pictures[turn])
        add("user", message("user", *ask))
        if turn == 0:
            # cielR takes a thread without it, or with another cwd, for one that moved.
            add("user", message("developer", text_part(f"<environment>\ncwd: {cwd}\n</environment>")))
        for step in range(3):
            if step != 1:
                add("thinking", reasoning_item(f"{turn}_{step}", rng.randbytes(900).hex()[:1200]))
            number = turn * 3 + step
            call_id, tool = f"call_old_{number}", rng.choice(["read", "bash", "grep"])
            arguments = {"command": "make"} if tool == "bash" else {"path": "src", "pattern": "x"}
            output = prose(sizes[number])
            if number in pictures and number >= 40:
                output = [text_part(output), pictures[number]]
            add("tool_call", call_item(call_id, tool, arguments), callId=call_id, name=tool)
            add("tool_result", output_item(call_id, tool, output), callId=call_id)
        add("assistant", answer_item(f"{turn}", prose(800)))
        records.append({"turn_end": {"turnId": f"turn-{turn}", "used": (turn + 1) * 3750}})

    tools = [{"name": name, "description": prose(200), "parameters": {"type": "object", "properties": {}}}
             for name in TOOLS]
    front = {"system": prose(6000), "tools": [{
        "type": "namespace", "name": "cielr", "description": "cielR's own tools.",
        "tools": [{"type": "function", **tool, "strict": False} for tool in tools]}]}
    prefix = {"model": MODEL, "effort": "medium", "promptCacheKey": id, "systemPrompt": front["system"],
              "tools": [{"name": "cielr", "description": "cielR's own tools.", "tools": tools}]}
    header = {"version": 1, "sessionId": id, "cwd": str(cwd), "route": "chatgpt", "registration": "1"}
    lines = [header, *({"seq": seq, **record} for seq, record in enumerate([{"prefix": prefix}, *records], 1))]
    write(home / f"sessions/{id}.jsonl", "".join(json.dumps(line) + "\n" for line in lines))
    return id, items, front
