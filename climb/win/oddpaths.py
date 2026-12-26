"""oddpaths.py <base.exe> <head.exe>: what each mode does with a file that is named through a junction, a `subst` drive, `\\\\?\\` or an 8.3 name.

Plays the same calls with both binaries in a folder of its own under PC_ROOT and prints where their answers, their questions or the disk
differ. `--all` prints every case. It makes a drive letter only when that one is free, and takes it away again. The builds are those of pc.py."""
import argparse, ctypes, json, os, re, subprocess, sys
from pathlib import Path
import pc, winlab, lab
k32 = winlab.k32; LETTER = "Q:"
FORMS = "plain", "junction", "subst", "verbatim", "8.3"; MODES = "full", "ask", "auto", "plan"

def short(p):
    b = ctypes.create_unicode_buffer(1024); assert k32.GetShortPathNameW(str(p), b, 1024), p; assert "~" in b.value, f"no 8.3 name for {p}"; return b.value

class Script:
    """Answers a review with a block, so that its reason shows in the question, and everything else from the turn's script."""
    def __init__(self, model, items): self.model, self.items, self.reviews = model, list(items), 0
    def pop(self, _):
        if b"propose_plan" in self.model.keep[-1][2]: return self.items.pop(0)
        self.reviews += 1; return [{"text": json.dumps({"decision": "block", "reason": "lab"})}]
    def __iter__(self): return iter(self.items)

class Client(pc.Acp):
    asked = ()
    def wait(self):
        while True:
            line = self.p.stdout.readline(); assert line, "cielR ended: " + (self.lab.dir / "err").read_text()[-400:]
            j = json.loads(line); at = 0
            if j.get("method") == "session/request_permission":
                self.asked.append(j["params"]["toolCall"].get("title")); self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": j["id"], "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}}).encode() + b"\n"); self.p.stdin.flush()
            elif j.get("id") == self.id and "method" not in j: return at, j.get("result") or {"error": j["error"], "stopReason": "end_turn"}
            else: self.ups.append((at, j))

def session(l, cwd, mode):
    x = Client(l, [str(l.bin), "acp", "--route", "chatgpt"], l.env()); pc.RUNNING.append(x); x.asked = []; l.folder = cwd
    got = x.call("session/new", {"cwd": str(cwd), "mcpServers": []})[2]
    if "error" in got: return x, got["error"]
    x.sid = got["sessionId"]; x.call("session/set_config_option", {"sessionId": x.sid, "configId": "mode", "value": mode}); return x, None

def call(l, x, name, args):
    x.asked, x.ups = [], []; l.model.keep = []; items = [[{"call": name, "args": args}], [{"text": "ok"}]]; l.model.script = script = Script(l.model, items); seen = len(l.model.keep)
    x.send("session/prompt", {"sessionId": x.sid, "prompt": [{"type": "text", "text": "go"}], "_meta": {"cielr": {"request": {"from": "user", "text": "go"}}}}); x.wait()
    last = [json.loads(b) for _, _, b in l.model.keep if b"propose_plan" in b][-1]["input"]; out = next((i for i in reversed(last) if i.get("type") == "function_call_output"), {}).get("output")
    status = [u["params"]["update"]["status"] for _, u in x.ups if (u.get("params", {}).get("update") or {}).get("sessionUpdate") == "tool_call_update" and "status" in u["params"]["update"]]
    return {"status": status[-1] if status else None, "asked": list(x.asked), "reviews": script.reviews, "output": out if isinstance(out, str) else json.dumps(out)}

def play(exe):
    l = pc.Lab(exe, "odd", name="odd", pin=False); work = l.dir / "work"; out = {}
    places = {"inside": work / "a long folder name", "outside": l.dir / "outside of the project", "private": l.dir / "home"}
    # cielR's home gets a name that has a short form too.
    os.rename(l.dir / "home", l.dir / "private home folder"); places["private"] = l.dir / "private home folder"; usual = l.env; l.env = lambda: usual() | {"CIELR_HOME": str(places["private"])}
    for place, at in places.items(): at.mkdir(exist_ok=True); (at / "f.txt").write_text("needle one\ntwo\n"); subprocess.run(["cmd", "/c", "mklink", "/J", str(work / f"to_{place}"), str(at)], check=True, capture_output=True)
    subprocess.run(["cmd", "/c", "mklink", "/J", str(l.dir / "to_work"), str(work)], check=True, capture_output=True)
    drives = k32.GetLogicalDrives(); assert not drives >> (ord(LETTER[0]) - 65) & 1, f"{LETTER} is in use"
    subprocess.run(["subst", LETTER, str(l.dir)], check=True)
    def clean(t):
        for a, b in ((str(l.dir), "<lab>"), (str(l.dir).replace("\\", "\\\\"), "<lab>"), (str(l.dir).replace("\\", "/"), "<lab>"), (short(l.dir) if "~" in k(l.dir) else "\0", "<lab8.3>")): t = t.replace(a, b)
        return re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}", "<id>", t)
    def k(p): b = ctypes.create_unicode_buffer(1024); k32.GetShortPathNameW(str(p), b, 1024); return b.value
    def named(place, form):
        at = places[place]; inner = at.relative_to(l.dir)
        return {"plain": str(at), "junction": str(work / f"to_{place}"), "subst": f"{LETTER}\\{inner}", "verbatim": f"\\\\?\\{at}", "8.3": str(at.parent / Path(short(at)).name)}[form]
    try:
        for mode in MODES:
            x, error = session(l, work, mode); assert not error, error
            for place, at in places.items():
                for form in FORMS:
                    d = named(place, form); (at / "f.txt").write_text("needle one\ntwo\n"); (at / "new.txt").unlink(missing_ok=True)
                    for name, args in (("read", {"path": d + "\\f.txt"}), ("ls", {"path": d}), ("grep", {"pattern": "needle", "path": d}), ("find", {"pattern": "*.txt", "path": d}), ("edit", {"path": d + "\\f.txt", "edits": [{"oldText": "two", "newText": "zwei"}]}), ("write", {"path": d + "\\new.txt", "content": "new\n"})):
                        r = call(l, x, name, args); r["disk"] = [(at / "f.txt").read_text(), (at / "new.txt").exists()]; out[f"{mode}, {place}, {form}, {name}"] = json.loads(clean(json.dumps(r)))
            x.end()
        for form, cwd in {"plain": str(work), "junction": str(l.dir / "to_work"), "subst": f"{LETTER}\\work", "verbatim": f"\\\\?\\{work}", "8.3 parent": str(places["inside"].parent / Path(short(places["inside"])).name)}.items():
            for mode in "ask", "auto":
                x, error = session(l, cwd, mode)
                if error: out[f"{mode}, cwd as {form}"] = json.loads(clean(json.dumps(error))); x.end(); continue
                real = places["inside"] if form == "8.3 parent" else work; (real / "c.txt").write_text("needle c\ntwo\n"); (real / "made").exists() and (real / "made/n.txt").unlink()
                for name, args in (("read", {"path": "c.txt"}), ("read", {"path": str(real / "c.txt")}), ("ls", {}), ("find", {"pattern": "c.txt"}), ("grep", {"pattern": "needle c"}), ("edit", {"path": "c.txt", "edits": [{"oldText": "two", "newText": "zwei"}]}), ("write", {"path": "made/n.txt", "content": "n\n"}), ("bash", {"command": "pwd"})):
                    out[f"{mode}, cwd as {form}, {name}{' by its plain path' if 'path' in args and args['path'][1:2] == ':' else ''}"] = json.loads(clean(json.dumps(call(l, x, name, args) | {"disk": [(real / "c.txt").read_text(), (real / "made/n.txt").exists()]})))
                x.end()
    finally:
        subprocess.run(["subst", LETTER, "/d"], check=True); pc.stop(l)
        for p in [work / f"to_{n}" for n in places] + [l.dir / "to_work"]: os.rmdir(p)  # Only the junction, never what it leads to.
        l.close()
    return out

if __name__ == "__main__":
    p = argparse.ArgumentParser(); p.add_argument("base"); p.add_argument("head"); p.add_argument("--all", action="store_true"); a = p.parse_args(); sys.stdout.reconfigure(encoding="utf-8")
    winlab.RATE = 1; pc.threading.excepthook = lambda e: None if issubclass(e.exc_type, OSError) else pc.threading.__excepthook__(e)
    base, head = play(a.base), play(a.head); differ = [c for c in base if base[c] != head[c]]
    for c in base if a.all else differ: print(f"{c}\n   base {json.dumps(base[c], ensure_ascii=False)[:700]}" + (f"\n   head {json.dumps(head[c], ensure_ascii=False)[:700]}" if c in differ else "\n   head the same"))
    print(f"{len(base)} cases, {len(differ)} differ")
    print("\nPrivate folder, not refused:", *[c for c in head if ", private, " in c and head[c]["status"] != "failed" and c.split(", ")[3] in ("read", "edit", "write", "ls", "grep")] or ["none"], sep="\n  ")
    print("\nHow the calls of the head ended, in the order of the forms " + ", ".join(FORMS) + ":")
    for m in MODES:
        for where in "inside", "outside", "private": print(f"  {m}, {where}: " + "; ".join(f"{t} " + "".join({"completed": "+", "failed": "-"}.get(head[f"{m}, {where}, {f}, {t}"]["status"], "?") + ("w" if t in ("write", "edit") and (head[f"{m}, {where}, {f}, {t}"]["disk"][1] if t == "write" else "zwei" in head[f"{m}, {where}, {f}, {t}"]["disk"][0]) else "") for f in FORMS) for t in ("read", "ls", "grep", "find", "edit", "write")))
    print("\nQuestions of the head:"); [print(f"  {c}: {r['asked']}{' after a review' if r.get('reviews') else ''}") for c, r in head.items() if r.get("asked")]
