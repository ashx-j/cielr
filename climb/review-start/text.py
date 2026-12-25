"""Random prompts on the release, the base and the head: the same answer, and the same bytes in the request?"""
from rev import *
import random, hashlib
begin(); BS = ("release", "base", "head"); N = int(sys.argv[1])
def setup(h):
    c = h.dir / "user/.agents/skills/deploy"; c.mkdir(parents=True); (c / "SKILL.md").write_text("---\nname: deploy\ndescription: Deploys.\n---\nDeploy with $ARGUMENTS now.\n")
    for base in (h.work / ".claude/commands", h.home / "commands", h.dir / "user/.claude/commands", h.work / ".agents/commands", h.home / "prompts"):
        base.mkdir(parents=True, exist_ok=True); (base / "fix.md").write_text("---\ndescription: Fixes.\n---\nFix this: $ARGUMENTS\n")
    s = h.work / ".agents/skills/look"; s.mkdir(parents=True); (s / "SKILL.md").write_text("---\nname: look\ndescription: Looks.\n---\nLook well.\n")
rng = random.Random(int(sys.argv[2]) if len(sys.argv) > 2 else 1)
P = ["/fix it", "$fix it", "/fix", "$look", "/look at x", "$deploy a b", "/deploy", "/compact", "$compact", "/nothing", " /fix x", "\n\n$look", "\u3000/fix y", "\ufeff/fix z", "\u00a0/fix n", "\u200b/fix w", "say hi", "a > /fix", "a >/fix", ">", "<", "/", "$", "<a>", "</a>", "\n", "\t", "User message:", "\n\nUser message:\n", "[Attached file", "<br/>", "x" * 1100, "é" * 300, "1 > 0", "`$look`", "[Ciel: the agent in Ciel thread \"x\" sent this message, not the user.]\n"]
T = ["user_request", "t3_code_instructions", "mode", "runtime_info", "external_mcp_app_1", "a", "x-y"]
def block(d=0): t = rng.choice(T); sep = rng.choice(["", "\n", " "]); return f"<{t}>{sep}{text(d + 1)}{sep}</{t}>"
def text(d=0): return "".join(rng.choice(P) if rng.random() < .6 or d > 2 else block(d) for _ in range(rng.randrange(1, 4))) if rng.random() < .9 else "\n\n".join(block(d) for _ in range(2)) + rng.choice(["", "\n", "\n\n/fix q", " tail"])
def content(): return [{"type": "text", "text": text() * rng.choice([1, 1, 1, 1, 40])} if rng.random() < .93 else {"type": "resource_link", "uri": "file:///a b", "name": "a"} for _ in range(rng.choice([1, 1, 2, 3]))]
W = []
for i, b in enumerate(BS):
    h = Home(b); setup(h); W.append((h, Provider(proxy=True, port=0)))
xs = []
def norm(body, h): s = body.decode().replace(str(h.dir), "DIR"); s = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "ID", s); return re.sub(r"\d\d:\d\d(:\d\d)?", "TIME", s)
for h, p in W: x = h.start(HTTPS_PROXY=f"http://127.0.0.1:{p.port}"); x.new(); xs.append(x)
print("commands:", [c["name"] for _, u in xs[0].ups if (c0 := u["params"].get("update", {})).get("sessionUpdate") == "available_commands_update" for c in c0["availableCommands"]])
bad = quick = 0; kinds = {}
for n in range(N):
    c = content(); meta = rng.choice([None, None, {"from": "user", "text": "hi"}, {"from": "other", "text": ""}]); r = []
    if n % 40 == 39:
        for x in xs: x.new()
    for x, (h, p) in zip(xs, W):
        k = len(p.reqs); q = {"sessionId": x.sid, "prompt": c}
        if meta: q["_meta"] = {"cielr": {"request": meta}}
        a = got(x.call("session/prompt", q)[1]); u = [json.dumps(y["params"].get("update"))[:300] for _, y in x.ups if y["params"].get("update", {}).get("sessionUpdate") not in ("usage_update",)]; x.ups.clear()
        r.append((a, [hashlib.sha1(norm(z[2], h).encode()).hexdigest()[:8] for z in p.reqs[k:]], [re.sub(r"[0-9a-f-]{36}", "ID", y) for y in u])); last = [z[2] for z in p.reqs[k:]]
        p.reqs[:] = [z if m >= k else None for m, z in enumerate(p.reqs)] if 0 else p.reqs
    kinds[r[0][0][:40]] = kinds.get(r[0][0][:40], 0) + 1
    if len({json.dumps(z) for z in r}) > 1: bad += 1; print("DIFF", n, json.dumps(c)[:300], r, flush=True)
    if bad > 5: break
logs = [[re.sub(r"[0-9a-f-]{36}|\"at\":\d+|\d{13}", "", l) for q in sorted((h.home / "sessions").glob("*.jsonl"), key=lambda q: q.stat().st_mtime) for l in q.read_text().replace(str(h.dir), "DIR").splitlines()] for h, _ in W]
print(n + 1, "prompts,", bad, "differ", kinds, "log lines", [len(l) for l in logs])
# ---- how long may `build` take on the thread of the runtime?
L = 32000
hard = {"plain": "x " * (L // 2), "<a> open": "<a>" * (L // 3), "<a></a>": "<a></a>\n" * (L // 8), "</a>": "</a>" * (L // 4), "nested": "<a>" * (L // 8) + "</a>" * (L // 8), "User message": "\n\nUser message:\n" * (L // 16), "Attached": "\n\n[Attached " * (L // 12), ">": ">" * L, "names": "".join(f"<a{i}>x</a{i}>" for i in range(L // 14)), "long names": "".join(f"<a{i}>" for i in range(L // 7)), "spaces": "a" + " " * (L - 9) + ">", "sender": "[" * L, "é": "é" * (L // 2)}
for name, t in hard.items():
    out = []
    for x, (h, p) in zip(xs, W):
        x.new(); x.ask(); v = []
        for _ in range(9): k = len(p.ev); s = x.write(x.prompt(t)); x.wait(x.id); v.append(next((e[0] for e in p.ev[k:] if e[2] == "request"), s) - s)
        out.append(round(sorted(v)[4] * 1e3, 2))
    print(f"32 KB of {name:14}", dict(zip(BS, out)), flush=True)
