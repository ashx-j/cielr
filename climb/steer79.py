"""Review of #79. Usage: steer79.py <main> <new> fixed | fuzz <first seed> <count> [jobs] [route]
`fixed` prints what a client and the next request see in chosen sequences. `fuzz` plays random turns with steers and
checks rules on the result: 1 answer for each prompt, a prompt is in the history exactly when its answer said kept, once
and in the order sent, and no update of a turn comes after its marker."""
import collections, json, random, re, resource, signal, subprocess, sys, threading, time
from pathlib import Path
import differ as d
from differ import Reply, WORK, HOME, WAIT, Lost, cancel, json_reply

real = subprocess.Popen
def popen(*args, **more): return real(*args, **{**more, "restore_signals": False})  # SIGXFSZ stays ignored, so a full file is an error
def texts(request):
    body = json.loads(request["body"])
    if "messages" in body: return [b["text"] for m in body["messages"] if m["role"] == "user" and isinstance(m["content"], list) for b in m["content"] if b.get("type") == "text"]
    return [p.get("text", "") for i in body["input"] if i.get("role") == "user" for p in i["content"]]
def tags(request): return re.findall(r"\[\[(P\d+)\]\]", "\n".join(texts(request)))
def brief(m):
    if m.get("method") == "session/update":
        u = m["params"]["update"]; mark = (m["params"].get("_meta") or {}).get("cielr") or {}
        text = (u.get("content") or {}).get("text") if isinstance(u.get("content"), dict) else None
        return f"update {u['sessionUpdate']}" + (f" {text!r}" if text else "") + (f" {u.get('status')}" if u.get("status") else "") + (" turnEnd" if mark.get("turnEnd") else "")
    if "result" in m and "stopReason" in m["result"]: return f"{m['result']['stopReason']} kept={m['result']['_meta']['cielr']['kept']} tokens={m['result']['usage']['totalTokens']} turn={'turnId' in m['result']['_meta']['cielr']}"
    if "error" in m: e = m["error"].get("data") or m["error"]; return f"ERROR {e.get('class')} kept={e.get('kept')} turn={'turnId' in e}: {e.get('message')}"
    return "?"

class Play:
    def __init__(self, w): self.w, self.out, self.count, self.sent = w, [], 0, {}
    def start(self, mode="full"): self.a = self.w.agent(); self.sid = self.w.new(self.a, mode=mode); self.seen = len(self.a.lines)
    def prompt(self, extra="", send=True):
        self.count += 1; tag = f"P{self.count}"; m = self.w.prompt(self.a, self.sid, f"[[{tag}]] {extra}".strip()); self.sent[m["id"]] = tag
        if send: self.a.send(m); self.say(f"client sends {tag}")
        return m
    def say(self, text): self.flush(); self.out.append(text)
    def flush(self):
        lines = self.a.lines[self.seen:] if hasattr(self, "a") else []; self.seen = getattr(self, "seen", 0) + len(lines)
        for _, m in lines:
            if isinstance(m, dict): self.out.append("   cielr: " + (f"answer to {self.sent[m['id']]}: " if m.get("id") in self.sent and "method" not in m else "") + brief(m))
    def next(self):
        """A last prompt, and which prompts its request holds."""
        self.w.script([]); m = self.prompt(); self.a.answer(m); self.flush(); self.out.append(f"=> the next request holds {tags(self.w.server.requests[-1])}")

def gated(w, items, at, end="completed", tail=()):
    r = w.says(items, end=end, plain=True, hold=False); here, go = threading.Event(), threading.Event(); r.tail = 0
    r.parts[at:at] = [("reached", here), ("gate", go)]; return r, here, go

def fix_kill(w):
    p = Play(w); p.start(); w.turn(p.a, p.sid, [], "earlier")
    r, here, go = gated(w, [("text", "One two three.")], 3); w.script([r]); p.prompt(); here.wait(WAIT); time.sleep(.2)
    p.prompt(); time.sleep(.3); p.say("kill -9"); p.a.end("kill"); p.flush()
    p.a = w.agent(); w.resume(p.a, p.sid); p.seen = len(p.a.lines); p.next(); return p.out
def fix_kill_first(w):
    p = Play(w); p.start()
    r, here, go = gated(w, [("text", "One two three.")], 3); w.script([r]); p.prompt(); here.wait(WAIT); time.sleep(.2)
    p.prompt(); time.sleep(.3); p.say("kill -9"); p.a.end("kill"); p.flush()
    p.a = w.agent(); p.out.append(f"resume: {'result' if 'result' in w.resume(p.a, p.sid) else 'error'}"); p.seen = len(p.a.lines); p.next(); return p.out
def fix_disk(w):
    p = Play(w); p.start(); w.turn(p.a, p.sid, [], "earlier")
    r, here, go = gated(w, [("text", "One two three.")], 3); w.script([r]); p.prompt(); here.wait(WAIT); time.sleep(.2)
    size = (HOME / f"sessions/{p.sid}.jsonl").stat().st_size; resource.prlimit(p.a.p.pid, resource.RLIMIT_FSIZE, (size, resource.RLIM_INFINITY))
    second = p.prompt(); time.sleep(.3); p.say("the disk is full, the response ends"); go.set(); p.a.answer(second); p.flush()
    resource.prlimit(p.a.p.pid, resource.RLIMIT_FSIZE, (resource.RLIM_INFINITY, resource.RLIM_INFINITY)); p.say("the disk has room again"); p.next(); return p.out
def refused(end, at=3):
    def run(w):
        p = Play(w); p.start(); w.turn(p.a, p.sid, [], "earlier")
        r, here, go = gated(w, [("text", "One two three.")], at, end); w.script([r]); p.prompt(); here.wait(WAIT); time.sleep(.2)
        second = p.prompt(); time.sleep(.3); p.say(f"the response ends as {end}"); go.set(); p.a.answer(second); p.flush(); p.next(); return p.out
    return run
def http_refused(w):
    p = Play(w); p.start(); w.turn(p.a, p.sid, [], "earlier"); go = threading.Event(); here = threading.Event()
    r = json_reply(400, {"error": {"type": "invalid_request_error", "message": "no"}}); r.before = [("reached", here), ("gate", go)]; w.script([r]); p.prompt(); here.wait(WAIT)
    second = p.prompt(); time.sleep(.2); p.say("HTTP 400"); go.set(); p.a.answer(second); p.flush(); p.next(); return p.out
def fix_second(w):
    """The request that carries a steer is refused, after the first response had a tool call."""
    p = Play(w); p.start(); (WORK / "a.txt").write_text("a")
    r, here, go = gated(w, [("text", "I read."), ("call", "read", {"path": "a.txt"})], 3)
    bad = {"anthropic": "refusal"}.get(w.route_id, "incomplete:content_filter"); r2, here2, go2 = gated(w, [("text", "No no no.")], 3, bad)
    w.script([r, r2]); p.prompt(); here.wait(WAIT); time.sleep(.1); p.prompt(); time.sleep(.2); p.say("response 1 ends"); go.set(); here2.wait(WAIT); time.sleep(.2)
    third = p.prompt(); time.sleep(.2); p.say("response 2 ends refused"); go2.set(); p.a.answer(third); p.flush(); p.next(); return p.out

def ended(how):
    def run(w):
        p = Play(w); p.start(); w.turn(p.a, p.sid, [], "earlier")
        r, here, go = gated(w, [("text", "One two three.")], 3); w.script([r]); p.prompt(); here.wait(WAIT); time.sleep(.2)
        p.prompt(); time.sleep(.3); p.say(how); p.a.end(how); p.flush()
        p.a = w.agent(); w.resume(p.a, p.sid); p.seen = len(p.a.lines); p.next(); return p.out
    return run

FIXED = {"SIGTERM during the response": (ended("term"), 1), "stdin closes during the response": (ended("eof"), 1), "kill during the response": (fix_kill, 3), "kill during a thread's first response": (fix_kill_first, 1), "full disk": (fix_disk, 3), "HTTP 400 for the request": (http_refused, 3),
  "refusal at the end": (lambda w: refused({"anthropic": "refusal"}.get(w.route_id, "incomplete:content_filter"))(w), 3),
  "failed after output": (lambda w: refused({"anthropic": "error:invalid_request_error"}.get(w.route_id, "failed:invalid_prompt"))(w), 3),
  "overflow after output": (lambda w: refused({"anthropic": "failed:request_too_large"}.get(w.route_id, "failed:context_length_exceeded"))(w), 3),
  "steer's request refused": (fix_second, 3)}

def fuzz(w):
    rng = w.rng; w.holds = False; p = Play(w); p.start(); a, sid = p.a, p.sid; (WORK / "a.txt").write_text("a\n"); bad, notes = [], []
    prompts, story, compacts = [], [], 0
    w.policy = lambda agent, m: (time.sleep(rng.random() * .02), {"result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}})[1]
    for turn in range(4):
        w.option(a, sid, "mode", rng.choice(["full", "full", "ask", "auto"])); replies = []; cancels = rng.random() < .3; kinds = []
        for _ in range(rng.randrange(1, 6)):
            kind = rng.choice(["text", "tools", "tools", "tools", "retry", "cutearly", "cutlate", "overflow", "big", "refuse", "failed", "slowtext"]); kinds.append(kind)
            items = [("think", "hm hm"), ("text", w.prose(60, 0))]; usage = [2000, 0, 100, 0]
            if kind in ("tools", "big"): items += [("call", "read", {"path": "a.txt"}), ("call", "bash", {"command": f"echo x; sleep 0.0{rng.randrange(1, 9)}"}), ("call", "write", {"path": f"f{rng.randrange(3)}.txt", "content": "x"})][:rng.randrange(1, 4)]
            if kind == "big": usage = [271000, 0, 100, 0]
            if kind == "retry": replies.append(json_reply(503, {"error": {"message": "Later."}}, [("retry-after-ms", str(rng.randrange(0, 80)))])); continue
            if kind == "overflow": replies.append(json_reply(400, {"error": {"code": "context_length_exceeded", "type": "invalid_request_error", "message": "prompt is too long"}})); continue
            end = {"refuse": "refusal" if w.route_id == "anthropic" else "incomplete:content_filter", "failed": "failed:server_error"}.get(kind, "completed")
            r = w.says(items, end=end, plain=True, hold=False, usage=usage)
            if kind == "cutearly": r.parts = r.parts[:1] + [("cut", "fin")]; r.tail = 0
            elif kind == "cutlate": r.parts = r.parts[:rng.randrange(3, len(r.parts))] + [("cut", "fin")]; r.tail = 0
            else:
                for _ in range(rng.randrange(0, 4)): r.parts.insert(rng.randrange(0, len(r.parts) + 1 - r.tail), ("sleep", rng.random() * .03))
            replies.append(r)
        def summary(request): r = w.says([("text", "## Goal\nSum.")], plain=True); r.before = [("sleep", rng.random() * .05)]; return r
        w.script([summary] * 9, kind="summary"); w.script(replies); mine = [p.prompt()]; story.append(mine[0]["id"])
        for _ in range(rng.choice([1, 1, 2, 3, 5])):
            time.sleep(rng.choice([0, 0, .002, .01, .03, .08]) * rng.random() * 2); mine += [p.prompt(send=False) for _ in range(rng.choice([1, 1, 2]))]
            a.send(*[m for m in mine if m["id"] not in story]); story += [m["id"] for m in mine]
        if cancels:
            time.sleep(rng.random() * .1); a.send(cancel(sid))
            if rng.random() < .5: mine.append(p.prompt())
        for m in mine: a.answer(m)
        prompts += mine; notes.append(" ".join(kinds) + (" +cancel" if cancels else ""))
    w.script([]); w.option(a, sid, "mode", "full")
    last = p.prompt(); a.answer(last); held = tags(w.server.requests[-1]); a.quiet(.1)
    answers = collections.Counter(m["id"] for _, m in a.lines if isinstance(m, dict) and "method" not in m and m.get("id") in p.sent)
    said = {m["id"]: m for _, m in a.lines if isinstance(m, dict) and "method" not in m and m.get("id") in p.sent}; want = []
    for m in prompts:
        tag = p.sent[m["id"]]; got = said[m["id"]]; mark = got["result"]["_meta"]["cielr"] if "result" in got else got["error"]["data"]
        if answers[m["id"]] != 1: bad.append(f"{tag} got {answers[m['id']]} answers")
        if mark["kept"]: want.append(tag)
    kept_summary = any("The user's own messages" in t or "<user_messages>" in t for t in texts(w.server.requests[-1]))
    # A compaction may leave old prompts to its summary. Then a summary request held each of them.
    told = set(re.findall(r"\[\[(P\d+)\]\]", "".join(d.text_of(r["body"]) for r in w.server.requests if r["kind"] == "summary" and r["body"])))
    if held != [t for t in want if t in held or t not in told] + [p.sent[last["id"]]]: bad.append(f"history {held} but kept {want}, summarized {sorted(told)}")
    ended = set()
    for _, m in a.lines:
        if not isinstance(m, dict): continue
        mark = (m.get("params", {}).get("_meta") or {}).get("cielr") or {}
        if mark.get("turnId") in ended: bad.append("an update after its turn's marker: " + brief(m))
        if mark.get("turnEnd"): ended.add(mark["turnId"])
        if m.get("id") in p.sent and "method" not in m:
            named = (m["result"]["_meta"]["cielr"] if "result" in m else m["error"]["data"]).get("turnId")
            if named: p.named = getattr(p, "named", set()) | {named}
    if getattr(p, "named", set()) - ended: bad.append("a named turn never ended")
    # The log is what a resume reads.
    a.end("kill"); b = w.agent(); w.resume(b, sid); w.turn(b, sid, [], "after the kill"); again = tags(w.server.requests[-1])
    if again != held: bad.append(f"after a kill the history holds {again}, before {held}")
    early = sum("result" in s and s["result"]["stopReason"] == "end_turn" for s in said.values())
    return {"bad": bad, "turns": notes, "out": p.out, "prompts": len(prompts), "kept": len(want), "early": early, "held": held}

def job(case, seed, route, binary):
    def run():
        subprocess.Popen = popen; signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
        d.ROOT.mkdir(parents=True); (d.ROOT / "cielr").write_bytes(binary); (d.ROOT / "cielr").chmod(0o755)
        w = d.World(seed, "review79", route)
        try: result = case(w)
        except Lost: result = {"bad": ["LOST " + "; ".join(w.notes)]}
        for a in w.agents:
            if a.exit is None: a.end("kill")
        return result
    return run
def play(jobs, files, many):
    import os, pickle, selectors
    waiting, live, chooser = collections.deque(jobs), {}, selectors.DefaultSelector()
    while waiting or live:
        while waiting and len(live) < many: key, run = waiting.popleft(); out, pid = d.in_child(run, files); chooser.register(out, 1); live[out] = (key, pid, [])
        for event, _ in chooser.select():
            key, pid, parts = live[event.fd]; data = os.read(event.fd, 1 << 20)
            if data: parts.append(data); continue
            chooser.unregister(event.fd); os.close(event.fd); os.waitpid(pid, 0); del live[event.fd]; yield key, pickle.loads(b"".join(parts)) if parts else {"bad": ["no trace"]}

if __name__ == "__main__":
    sides = {"main": Path(sys.argv[1]).read_bytes(), "new": Path(sys.argv[2]).read_bytes()}; files = d.certificates(); sys.stdout.reconfigure(line_buffering=True)
    if sys.argv[3] == "fixed":
        jobs = [((name, route, side), job(case, 1, route, sides[side])) for name, (case, n) in FIXED.items() for route in ["chatgpt", "openai", "anthropic"][:n] for side in sides]
        for key, out in play(jobs, files, 1):
            print("\n### " + ", ".join(key)); print("\n".join(out) if isinstance(out, list) else json.dumps(out, indent=1))
    else:
        first, count = int(sys.argv[4]), int(sys.argv[5]); many = int(sys.argv[6]) if len(sys.argv) > 6 else 1; total = collections.Counter()
        jobs = [((seed, route, side), job(fuzz, seed, route, sides[side])) for seed in range(first, first + count) for route in ["chatgpt", "openai", "anthropic"] for side in sides]
        for key, r in play(jobs, files, many):
            total[key[2], "plays"] += 1; total[key[2], "prompts"] += r.get("prompts", 0); total[key[2], "kept"] += r.get("kept", 0); total[key[2], "bad"] += bool(r.get("bad") or r.get("broken"))
            if r.get("bad") or r.get("broken"): print("BAD", key, json.dumps({k: v for k, v in r.items() if k != "out"})); print("\n".join("    " + l for l in r.get("out", [])[-0:]) if "-v" in sys.argv else "", end="")
        print(dict(total))
