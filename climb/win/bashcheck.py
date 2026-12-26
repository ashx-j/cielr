"""e2e.py <base exe> <new exe>: when the comparison runs, what it costs, and what a prompt right after the first turn with bash loses."""
import json, os, statistics as st, subprocess, sys, time
from pathlib import Path
sys.path[:0] = [os.environ["LAB"] + "/climb/win", os.environ["LAB"] + "/climb"]
sys.argv = [sys.argv[0], *sys.argv[1:]]; import pc
ask = 'ps -ef | wc -l >/dev/null; echo "$MSYSTEM|$EXEPATH|$PLINK_PROTOCOL|$HOME|$0"; ls -l /proc/$PPID/exe 2>/dev/null | sed "s/.*-> //"'
pc.winlab.RATE = pc.winlab.cycles_per_ms()
rows = {"base": [], "new": []}
for i in range(8):
    for label, exe in (("base", sys.argv[1]), ("new", sys.argv[2])):
        l = pc.Lab(exe, 100 + i, name=f"e2e-{label}", pin=False); x = l.open(); x.turn([[{"text": "warm"}]])
        def cpu(x): return x.since(x.look())
        home = [p for p in Path(l.dir).rglob("auth.json")][0].parent; kept = home / "git-bash.json"
        s, r, e = x.turn([[{"call": "bash", "args": {"command": ask}}], [{"text": "ok"}]]); first = len(x.ups)
        # A prompt that comes at once, while the comparison runs.
        look = x.look(); s2, r2, e2 = x.turn([[{"text": "at once"}]]); t = time.perf_counter()
        while label == "new" and time.perf_counter() - t < 5 and not (kept.exists() and kept.stat().st_size): time.sleep(.002)
        done = time.perf_counter(); time.sleep(.3); used = x.since(look)
        s3, r3, e3 = x.turn([[{"text": "later"}]])
        x.turn([[{"call": "bash", "args": {"command": ask}}], [{"text": "ok"}]]); outs = [b["content"]["text"] for _, u in x.ups for b in ((u.get("params", {}).get("update") or {}).get("content") or []) if isinstance(b, dict) and b.get("type") == "content" and "|" in b["content"].get("text", "")]
        x.end(); rows[label].append({"at once": (r2 - s2) * 1e3, "later": (r3 - s3) * 1e3, "checked after": (done - e) * 1e3, "cielR cpu ms": used["cpu ms"]})
        if i == 0: print(label, [o.split("\n")[0].replace(str(l.dir).replace("\\", "/"), "<at>")[:150] for o in outs][-2:], kept.read_text()[:300] if kept.exists() else "no file")
        l.close()
for k, v in rows.items(): print(k, {n: "%.2f (%.2f to %.2f)" % (st.median(q := [r[n] for r in v]), min(q), max(q)) for n in v[0]})
