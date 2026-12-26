"""Breaks the model's answer at every place on every route, and notes for each turn how many requests the model got and what the client heard.
Run it like differ.py, as in `python3 -B climb/cuts.py <main> <new> --seeds 260 --jobs 40 --keep <folder>`: each seed is 1 kind of break, 260 seeds are all of them, and that takes about 40 minutes on a GitHub runner, most of it cielR's own waits.
`--only asides` plays only the summary and the Auto reviewer, and the lines `KIND` and `TURN` in the notes of the kept sessions hold the result."""
import copy, json, sys
import differ as d
from differ import Reply, json_reply, WORK

def responses(n):
    at = lambda i: {"output_index": i, "item_id": f"item_{n}_{i}"}
    def item(i, whole, start, *deltas): return [{"type": "response.output_item.added", **at(i), "item": {**whole, **start}}, *({**x, **at(i)} for x in deltas), {"type": "response.output_item.done", **at(i), "item": whole}]
    think = {"type": "reasoning", "id": f"item_{n}_0", "encrypted_content": "Z0FB" * 4, "summary": [{"type": "summary_text", "text": "Some thought"}]}
    text = {"type": "message", "id": f"item_{n}_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "First words and more", "annotations": []}]}
    call = {"type": "function_call", "id": f"item_{n}_2", "call_id": f"broken_{n}", "namespace": "cielr", "name": "write", "arguments": '{"path":"never.txt","content":"x"}', "status": "completed"}
    return ([{"type": "response.created", "response": {"id": f"resp_{n}", "status": "in_progress"}}],
        item(0, think, {"summary": []}, {"type": "response.reasoning_summary_text.delta", "summary_index": 0, "delta": "Some thought"}),
        item(0, {**think, "summary": []}, {}),
        item(1, text, {"content": [], "status": "in_progress"}, {"type": "response.output_text.delta", "content_index": 0, "delta": "First words"}, {"type": "response.output_text.delta", "content_index": 0, "delta": " and more"}),
        item(2, call, {"arguments": "", "status": "in_progress"}, {"type": "response.function_call_arguments.delta", "delta": '{"path":"never'}, {"type": "response.function_call_arguments.delta", "delta": '.txt","content":"x"}'}))

def anthropic(n):
    def item(i, block, *deltas): return [{"type": "content_block_start", "index": i, "content_block": block}, *({"type": "content_block_delta", "index": i, "delta": x} for x in deltas), {"type": "content_block_stop", "index": i}]
    empty = {"type": "thinking", "thinking": "", "signature": ""}; signed = {"type": "signature_delta", "signature": "c2ln"}
    return ([{"type": "message_start", "message": {"id": f"msg_{n}", "type": "message", "role": "assistant", "content": [], "stop_reason": None, "usage": {"input_tokens": 9, "output_tokens": 1}}}],
        item(0, empty, {"type": "thinking_delta", "thinking": "Some thought"}, signed), item(0, empty, signed),
        item(1, {"type": "text", "text": ""}, {"type": "text_delta", "text": "First words"}, {"type": "text_delta", "text": " and more"}),
        item(2, {"type": "tool_use", "id": f"broken_{n}", "name": "write", "input": {}}, {"type": "input_json_delta", "partial_json": '{"path":"never'}, {"type": "input_json_delta", "partial_json": '.txt","content":"x"}'}))

PLACES = {
    "after the head of the answer": lambda b, t, s, x, c: [],
    "after the first event": lambda b, t, s, x, c: b,
    "after the start of a thinking item": lambda b, t, s, x, c: b + t[:1],
    "in a thinking item": lambda b, t, s, x, c: b + t[:2],
    "after a finished thinking item": lambda b, t, s, x, c: b + t,
    "after the start of a silent thinking item": lambda b, t, s, x, c: b + s[:1],
    "after a finished silent thinking item": lambda b, t, s, x, c: b + s,
    "in the arguments of a call after silent thinking": lambda b, t, s, x, c: b + s + c[:2],
    "after the start of a text": lambda b, t, s, x, c: b + x[:1],
    "in a text": lambda b, t, s, x, c: b + x[:2],
    "after a finished text": lambda b, t, s, x, c: b + x,
    "after the start of a call": lambda b, t, s, x, c: b + c[:1],
    "in the arguments of a call": lambda b, t, s, x, c: b + c[:2],
    "after a finished call": lambda b, t, s, x, c: b + c,
    "after thinking, text and a call, before the end": lambda b, t, s, x, c: b + t + x + c,
}
CODES = [408, 409, 425, 429, 500, 501, 502, 503, 504, 505, 507, 520, 522, 529, 599, 400, 404]
KINDS = [(p, h) for p in ("before the request was read", "after the request, before the answer") for h in ("reset", "eof", "notify")]
KINDS += [(p, h) for p in PLACES for h in ("reset", "eof", "notify", "end", "server error", "rate limit")]
KINDS += [(f"HTTP {c}", h) for c in CODES for h in ("words", "empty")]
ALL = [(p, h, often) for p, h in KINDS for often in ("once", "always")]

def broken(w, place, how):
    w.answers += 1; n = w.answers
    if place == "before the request was read": r = Reply(end=how, read=0); r.wire = lambda: []; return r
    if place == "after the request, before the answer": return Reply(before=[("cut", how)])
    if place.startswith("HTTP"): return json_reply(int(place[5:]), {"error": {"message": "Busy."}} if how == "words" else b"")
    events = PLACES[place](*(anthropic if w.route_id == "anthropic" else responses)(n)); parts = [d.write_event(e, w.rng, True) for e in events]
    if how == "end": return Reply(parts)
    if how in ("server error", "rate limit"):
        code = {"server error": ("server_error", "overloaded_error"), "rate limit": ("rate_limit_exceeded", "rate_limit_error")}[how][w.route_id == "anthropic"]
        e = {"type": "error", "error": {"type": code, "message": "Busy."}} if w.route_id == "anthropic" else {"type": "response.failed", "response": {"id": f"resp_{n}", "status": "failed", "error": {"code": code, "message": "Busy."}}}
        return Reply([*parts, d.write_event(e, w.rng, True)])
    return Reply([*parts, ("cut", how)])

def cuts(w):
    place, how, often = ALL[(w.seed - 1) % len(ALL)]; a = w.agent(); sid = w.new(a); w.holds = False; (WORK / "a.txt").write_text("a\n")
    w.note(f"KIND {w.route_id} | {place} | {how} | {often}")
    bad = lambda: [broken(w, place, how) for _ in range(9 if often == "always" else 1)]
    good = lambda *items: w.says(list(items) or [("text", "All is well.")], plain=True, hold=False, cuts=False)
    turns = [("on a new connection", bad), ("good", lambda: [good()]), ("on a kept connection", bad), ("after a tool call", lambda: [good(("call", "read", {"path": "a.txt"})), *bad()]), ("last", lambda: [good()])]
    if often == "always": del turns[2]
    for name, replies in turns:
        before, since = len(w.server.requests), len(a.lines); r = w.turn(a, sid, replies() + ([good()] if often == "once" else []))
        asked = sum(q["kind"] == "model" for q in w.server.requests[before:]); shown = []
        for _, m in a.lines[since:]:
            u = a.update(m) if isinstance(m, dict) else {}
            if u.get("sessionUpdate") in ("agent_message_chunk", "agent_thought_chunk"):
                kind = u["sessionUpdate"][6:-6]; text = (u.get("content") or {}).get("text", "")
                if shown and shown[-1][0] == kind: shown[-1][1] += text
                else: shown.append([kind, text])
            elif u.get("sessionUpdate"): shown.append([u["sessionUpdate"], ""]) if not shown or shown[-1][0] != u["sessionUpdate"] else None
        r = r or {}; e = r.get("error"); out = {"error": {**e, "data": {k: v for k, v in (e.get("data") or {}).items() if k != "turnId"}}} if e else {"stopReason": (r.get("result") or {}).get("stopReason")}
        w.note("TURN " + json.dumps({"turn": name, "requests": asked, "answer": out, "shown": [s for s in shown if s[0] in ("message", "thought")]}, ensure_ascii=False).replace("broke", "BROKE"))  # differ.py takes a note with the word for a fault of the case
    w.note(f"FILES {sorted(p.name for p in WORK.iterdir())}")

def asides(w):
    """The same for the request of a summary and of the Auto reviewer: `/compact`, a turn after it, and a call that a review decides on."""
    place, how, often = ALL[(w.seed - 1) % len(ALL)]; a = w.agent(); sid = w.new(a, mode="auto"); w.holds = False; w.policy = lambda agent, message: {"outcome": {"outcome": "cancelled"}}
    w.note(f"KIND {w.route_id} | {place} | {how} | {often}"); count = 9 if often == "always" else 1; seen = 0
    good = lambda *items: w.says(list(items) or [("text", "All is well.")], plain=True, hold=False, cuts=False)
    def say(name, replies, content=None):
        nonlocal seen
        r = w.turn(a, sid, replies, content) or {}; new = w.server.requests[seen:]; seen = len(w.server.requests); e = r.get("error")
        out = {"error": {**e, "data": {k: v for k, v in (e.get("data") or {}).items() if k != "turnId"}}} if e else {"stopReason": (r.get("result") or {}).get("stopReason")}
        w.note("TURN " + json.dumps({"turn": name, "requests": " ".join(q["kind"] for q in new), "answer": out, "shown": []}, ensure_ascii=False).replace("broke", "BROKE"))
    say("before", [good()])
    w.script([broken(w, place, how) for _ in range(count)], "summary"); say("/compact", [], "/compact"); w.script([], "summary"); say("after /compact", [good()])
    w.script([broken(w, place, how) for _ in range(count)], "review"); say("a call with a review", [good(("call", "bash", {"command": "echo x > made.txt"})), good()]); w.script([], "review"); say("last", [good()])
    w.note(f"FILES {sorted(p.name for p in WORK.iterdir())}")

for n in [n for n in vars(d) if n.startswith("case_")]: delattr(d, n)
for route in ("chatgpt", "openai", "anthropic"):
    def case(w): cuts(w)
    case.route = route; case.__name__ = f"case_{route}"; case.__doc__ = cuts.__doc__; setattr(d, case.__name__, case)
def case_asides(w): asides(w)
case_asides.route = "chatgpt"; d.case_asides = case_asides
d.TRIES, d.MORE = 2, 2
usual = d.play
def play(*a):  # without the empty folder for tool output, which main makes with every thread
    t = usual(*a)
    if "cielR's folder" in t: t["cielR's folder"] = [l for l in t["cielR's folder"] if not l.endswith(".out/ 0o700")]
    return t
d.play = play
if __name__ == "__main__":
    sys.exit(d.main())
