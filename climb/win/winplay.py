"""Behavior of cielr.exe on Windows: the same session with every binary, compared with main's, and what others can do with a thread's
log while cielR has it open.

Usage: winplay.py <folder of exes> tools|files [--seeds 3] [--keep DIR]
"""
import argparse, base64, ctypes, difflib, json, os, random, re, shutil, subprocess, sys, threading, time
from pathlib import Path
import winlab, lab
from winlab import BASH, GIT, Lab, Model, ROOT, clear
k32 = winlab.k32
UUID = re.compile(r"\b[0-9a-f]{8}-[0-9a-f]{4}-([0-9a-f])[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}\b")

# ------------------------------------------------------------------------------------------------ tools

def tree(l):
    """Files that Windows has its own ways with. Adds to those of the lab."""
    w = l.dir / "work"; git = lambda *a, at=w: subprocess.run([str(GIT / "cmd/git.exe"), "-c", "user.name=x", "-c", "user.email=x@example.org", *a], cwd=at, check=True, capture_output=True)
    git("init", "-q", "-b", "main")
    put = {".gitignore": "*.log\r\nbuild/\r\n!keep.log\r\n/Only_Root.txt\r\nsub\\dir\r\n", ".git/info/exclude": "excluded.txt\n", "Only_Root.txt": "needle root\n", "deep/Only_Root.txt": "needle deep\n",
           "a.log": "needle log\n", "keep.log": "needle keep\n", "build/out.txt": "needle build\n", "Build2/OUT.TXT": "needle Build2\r\nsecond\r\n", "deep/.gitignore": "ignored_*\n!ignored_not.txt\n",
           "deep/ignored_a.txt": "needle\n", "deep/ignored_not.txt": "needle\n", "deep/.ignore": "by_ignore.txt\n", "deep/by_ignore.txt": "needle\n", "excluded.txt": "needle\n", "crlf.txt": "one\r\nneedle two\r\nthree\r\nfour\r\n",
           "mixed.txt": "one\r\nneedle\ntwo\r\n\nend", "bom.txt": "\ufeffneedle bom\r\nx\r\n", "Übung/näïve ☃.txt": "Straße needle ß\r\nСтрока NEEDLE\n", "with space/a b.txt": "needle spaced\n", ".hidden/x.txt": "needle hidden\n",
           "nested/.git/HEAD": "ref: refs/heads/main\n", "nested/.git/info/exclude": "nested_excluded.txt\n", "nested/nested_excluded.txt": "needle\n", "nested/b.log": "needle of a repo in the repo\n", "nested/ok.txt": "needle\n",
           "empty.txt": "", "one_long_line.txt": "x" * 9000 + "needle" + "y" * 9000 + "\n", "dup.txt": "same\nsame\n", "a[1].txt": "needle brackets\n", "UPPER.RS": "needle rs\n", "lower.rs": "needle rs\n"}
    for p, t in put.items(): l.put(p, t)
    l.put("utf16.txt", "needle utf16\r\n".encode("utf-16")); l.put("binary.bin", b"needle\0\1\2" * 50); l.put("latin.txt", "needle caf\xe9\r\n".encode("latin-1")); l.put("pic.png", base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="))
    l.put("readonly.txt", "needle readonly\n"); os.chmod(w / "readonly.txt", 0o444); subprocess.run(["attrib", "+h", "+s", str(w / "crlf.txt")]); subprocess.run(["attrib", "-h", "-s", str(w / "crlf.txt")]); subprocess.run(["attrib", "+h", str(w / "bom.txt")])
    far = l.dir / "outside"; far.mkdir(exist_ok=True); (far / "far.txt").write_bytes(b"needle outside\n"); (far / ".gitignore").write_bytes(b"far.txt\n")
    for link, to in (("junction_out", far), ("junction_in", w / "deep")): subprocess.run(["cmd", "/c", "mklink", "/J", str(w / link), str(to)], check=True, capture_output=True)
    for link, to, d in (("link.txt", w / "crlf.txt", False), ("linkdir", w / "deep", True), ("broken", w / "nothing", False)): os.symlink(to, w / link, d)
    long = "\\\\?\\" + str(w / "/".join(["l" * 60] * 5)).replace("/", "\\"); os.makedirs(long); open(long + "\\long.txt", "w").write("needle in a long path\n")
    excludes = l.dir / "user/.config/git"; excludes.mkdir(parents=True); (excludes / "ignore").write_bytes(b"by_user.txt\n"); l.put("by_user.txt", "needle\n")
    git("add", "-f", "crlf.txt"); git("commit", "-qm", "x"); git("worktree", "add", "-q", str(w / "tree"), "HEAD"); l.put("tree/excluded.txt", "needle in a worktree\n"); l.put("tree/t.log", "needle\n"); l.put("tree/seen.txt", "needle\n")

def tool_calls(l):
    w = str(l.dir / "work"); unix = "/" + w[0].lower() + w[2:].replace("\\", "/"); c = lambda n, **a: {"call": n, "args": a}; L = "l" * 60
    e = lambda p, *pairs: c("edit", path=p, edits=[{"oldText": a, "newText": b} for a, b in pairs])
    calls = [c("grep", pattern="needle"), c("grep", pattern="NEEDLE", ignoreCase=True), c("grep", pattern="needle", context=1), c("grep", pattern="needle", glob="*.txt"), c("grep", pattern="needle", glob="deep/**"), c("grep", pattern="needle", glob="deep\\*.txt"), c("grep", pattern="needle", glob="!*.txt"),
             c("grep", pattern="needle", glob="*.rs"), c("grep", pattern=r"^needle\r?$"), c("grep", pattern="two$"), c("grep", pattern="ß|Строка"), c("grep", pattern="needle", limit=3), c("grep", pattern="("), c("grep", pattern="a[1]", literal=True), c("grep", pattern="needle", path="deep"), c("grep", pattern="needle", path="DEEP"),
             c("grep", pattern="needle", path="deep\\"), c("grep", pattern="needle", path=w), c("grep", pattern="needle", path=unix + "/deep"), c("grep", pattern="needle", path="crlf.txt"), c("grep", pattern="needle", path="a.log"), c("grep", pattern="needle", path="junction_out"), c("grep", pattern="needle", path="junction_in"),
             c("grep", pattern="needle", path="linkdir"), c("grep", pattern="needle", path="link.txt"), c("grep", pattern="needle", path="build"), c("grep", pattern="needle", path="nested"), c("grep", pattern="needle", path="tree"), c("grep", pattern="needle", path="missing"), c("grep", pattern="needle", path="utf16.txt"), c("grep", pattern="needle", path="binary.bin"),
             c("grep", pattern="needle", path=L), c("grep", pattern="needle", path="with space"), c("grep", pattern="needle", path=".."), c("grep", pattern="needle", path="deep/../build"), c("grep", pattern="needle", path=".hidden"),
             c("find", pattern="*.txt"), c("find", pattern="**/*.TXT"), c("find", pattern="*.rs"), c("find", pattern="deep/*"), c("find", pattern="deep\\*"), c("find", pattern="**/long.txt"), c("find", pattern="*", limit=20), c("find", pattern="*", path="deep"), c("find", pattern="*", path=unix), c("find", pattern="*", path="junction_out"), c("find", pattern="*", path="tree"), c("find", pattern="*", path="Übung"),
             c("find", pattern="["), c("find", pattern=".git"), c("find", pattern="*", path="missing"), c("find", pattern="junction*"), c("find", pattern="a[1].txt"), c("find", pattern="*.log"),
             c("ls"), c("ls", path="deep"), c("ls", path="deep\\"), c("ls", path=".."), c("ls", path="junction_in"), c("ls", path="crlf.txt"), c("ls", path="missing"), c("ls", limit=5), c("ls", path=unix), c("ls", path=".git"), c("ls", path=w.lower()), c("ls", path=L + "/" + L),
             *[c("read", path=p) for p in ("crlf.txt", "mixed.txt", "bom.txt", "utf16.txt", "latin.txt", "binary.bin", "empty.txt", "one_long_line.txt", "Übung/näïve ☃.txt", "with space\\a b.txt", unix + "/crlf.txt", w + "\\crlf.txt", w.upper() + "\\CRLF.TXT", "link.txt", "broken", "junction_out/far.txt", "deep", "missing.txt", "pic.png", "crlf.txt.", "crlf.txt ", "NUL", "crlf.txt::$DATA", "C:crlf.txt", "a:b", L + "/" + "/".join([L] * 4) + "/long.txt", "../home/auth.json", "..\\HOME\\AUTH.JSON", "\\\\?\\" + w + "\\crlf.txt", "\\\\localhost\\c$\\Windows\\win.ini", "~/x", "../outside/far.txt")],
             c("read", path="crlf.txt", offset=2, limit=1), c("read", path="crlf.txt", offset=9), c("read", path="src/big.rs", offset=100, limit=30), c("read", path="src/big.rs"),
             e("crlf.txt", ("needle two\nthree", "zwei\ndrei")), e("mixed.txt", ("needle\ntwo", "n\n2")), e("bom.txt", ("needle bom", "b")), e("dup.txt", ("same", "x")), e("dup.txt", ("nothing", "x")), e("readonly.txt", ("needle", "x")), e("link.txt", ("four", "vier")), e("utf16.txt", ("needle", "x")), e("latin.txt", ("needle", "x")), e("a[1].txt", ("needle", "n1"), ("brackets", "b1")), e("a[1].txt", ("n1 b1", "z"), ("b1", "y")),
             e("missing.txt", ("a", "b")), e("Übung/näïve ☃.txt", ("Straße", "Gasse")), e("UPPER.rs", ("needle", "changed by another case")), e("src/big.rs", (l.files["src/big.rs"].splitlines()[500], "// changed")), e("deep", ("a", "b")), e("one_long_line.txt", ("needle", "n")),
             c("write", path="new/a/b.txt", content="x\r\ny\n"), c("write", path="new/a/b.txt", content="z"), c("write", path="crlf.txt", content="only\nlf\n"), c("write", path="readonly.txt", content="x"), c("write", path="new\\ü ☃.txt", content="ü"), c("write", path="CON", content="x"), c("write", path="bad?name", content="x"), c("write", path="deep", content="x"), c("write", path="junction_out/new.txt", content="x"), c("write", path="broken", content="x"), c("write", path=unix + "/viaunix.txt", content="u"), c("write", path="empty.txt", content=""), c("write", path="trailing.", content="x"),
             *[c("bash", command=x) for x in ("pwd; echo ü ☃; exit 3", "printf 'a\\r\\nb\\0c\\n'; sleep 0.3; echo err >&2; sleep 0.3", "seq 1 30000", "cat crlf.txt | od -c | head -3", "echo 'back\\slash' \"$HOME\" | wc -c", "printf '\\xff\\xfe bad utf8\\n'; printf 'half \\xe2\\x98'", "python -c 'print(\"☃\")' || echo no python", "yes 0123456789 | head -c 300000", "cmd //c echo hi", "head -c 200000 /dev/zero | tr '\\0' 'q'; echo; echo end", "true", "sleep 5 & echo bg", "rm -rf new && ls | sort | head -5")],
             c("bash", command="echo begin; sleep 20; echo end", timeout=1), c("grep", pattern="changed"), c("find", pattern="new/**")]
    return calls

ALONE = {"bash", "edit", "write"}

def play_tools(l):
    l.model.keep = []; tree(l); rng = l.rng; calls = tool_calls(l); x = l.open(); steps = []
    for call in calls: steps.append([call])
    for i in range(0, len(steps), 12):
        x.turn([[{"think": l.text(80)}, *s] for s in steps[i:i + 12]] + [[{"text": l.text(200)}]], images=1 if i == 24 else 0)
    reads = [c for c in calls if c["call"] not in ALONE]
    x.turn([[rng.choice(reads) for _ in range(5)] for _ in range(4)] + [[{"text": "ok"}]])
    x.turn([[{"text": "Summary. " + l.text(400)}]], text="/compact"); x.turn(lab.small(l)); sid = x.sid; x.end()
    x = l.start(); x.resume(sid); x.turn(lab.small(l)); x.turn(lab.coding(l)); fork = x.call("session/fork", {"sessionId": sid, "cwd": str(l.dir / "work"), "mcpServers": []})[2]; x.sid = fork["sessionId"]; x.turn(lab.small(l)); x.end(); ups = x.lines
    return ups

def trace(l, lines):
    """All that the model, the client and the disk saw, without what no 2 runs have in common."""
    ids, home = {}, l.dir / "home"
    def clean(t):
        t = UUID.sub(lambda m: m[0] if m[0].startswith("00000000") else ids.setdefault(m[0], f"<id {len(ids) + 1}>"), t)
        t = re.sub(r"\b20\d\d-\d\d-\d\d[T ]\d\d:\d\d:\d\d(?:\.\d+)?Z?|\b1[789]\d{8}(?:\d{3})?\b", "<time>", t); return re.sub(r"\b\d{5}\b(?=\D*port)", "<port>", t)
    out = {}
    for n, (line, headers, body) in enumerate(l.model.keep): out[f"request {n:03}"] = [clean(line.strip()), *map(clean, headers), *clean(body.decode()).replace("},{", "},\n{").split("\n")]
    # Calls that run at once end in any order, so what lies between 2 other messages is sorted by its call.
    out["messages"], calls = [], []
    for x in [clean(x.decode(errors="replace").strip()) for x in l.all_lines] + [""]:
        if (m := re.search(r'"tool_call_update","toolCallId":"([^"]+)"', x)): calls.append((m[1], x)); continue
        out["messages"] += [c for _, c in sorted(calls, key=lambda c: c[0])] + [x]; calls = []
    for p in sorted(home.rglob("*")):
        if p.is_file() and p.suffix == ".jsonl": out[f"log {clean(p.name)}"] = [clean(t) for t in p.read_text(encoding="utf-8").splitlines()]
        elif p.is_file(): out[f"file {clean(str(p.relative_to(home)))}"] = [str(p.stat().st_size)] if "chatgpt" not in p.name else ["-"]
    for p in sorted((l.dir / "work").rglob("*")):
        if ".git" not in p.parts and p.is_file() and not str(p).count("l" * 60): out[f"work {p.relative_to(l.dir / 'work')}"] = [repr(p.read_bytes()[:3000])]
    return out

def differences(a, b, most=3):
    out = []
    for name in [*a, *(k for k in b if k not in a)]:
        x, y = a.get(name, ["nothing"]), b.get(name, ["nothing"])
        if x == y: continue
        shown = 0; out.append(f"{name}: {len(x)} and {len(y)} lines")
        for kind, i, i2, j, j2 in difflib.SequenceMatcher(None, x, y, autojunk=False).get_opcodes():
            if kind == "equal" or shown >= most: continue
            shown += 1; p, q = "\n".join(x[i:i2]), "\n".join(y[j:j2]); at = next((k for k, (c, d) in enumerate(zip(p, q)) if c != d), min(len(p), len(q)))
            out += ["   A …" + p[max(0, at - 160):at + 200].replace("\n", "⏎"), "   B …" + q[max(0, at - 160):at + 200].replace("\n", "⏎")]
    return out

def session(exe, seed, play):
    l = Lab(exe, seed, name="same", pin=False); l.seed = seed; l.all_lines = []; begun = l.start
    class Seen(list):
        def append(self, x): super().append(x); l.all_lines.append(x)
    def start(*a):
        # The lines of every process, in their order.
        x = begun(*a); l.all_lines += x.lines; x.lines = Seen(x.lines); return x
    l.start = start
    try: play(l); return trace(l, None)
    except (Exception, SystemExit) as e: return {"broken": [f"{type(e).__name__} {e}"[:1500]]} | trace(l, None)
    finally: winlab.stop(l); subprocess.run(["attrib", "-r", str(l.dir / "work/readonly.txt")], capture_output=True); l.model.sock.close(); wipe(l.dir)

def wipe(folder):
    """Junctions and long paths too, which shutil does not take."""
    subprocess.run(["cmd", "/c", "rd", "/s", "/q", "\\\\?\\" + str(folder)], capture_output=True); clear(folder)

def tools(folder, a):
    names = sorted((f.stem for f in Path(folder).glob("*.exe")), key=lambda n: (n != "main", n)); bad = 0
    for seed in range(a.seed, a.seed + a.seeds):
        base = [session(Path(folder) / "main.exe", seed, play_tools) for _ in range(2)]
        noise = differences(*base); print(f"seed {seed}: main against main: {len(noise)} lines of difference, {len(base[0])} traces", *noise[:20], sep="\n", flush=True)
        if a.keep: Path(a.keep).mkdir(exist_ok=True); (Path(a.keep) / f"{seed}-main.json").write_text(json.dumps(base[0], indent=1))
        for n in names[1:]:
            seen = [differences(base[0], t := session(Path(folder) / f"{n}.exe", seed, play_tools))]
            if seen[0]: seen.append(differences(base[1], session(Path(folder) / f"{n}.exe", seed, play_tools)))
            best = min(seen, key=len)
            if a.keep and best: (Path(a.keep) / f"{seed}-{n}.json").write_text(json.dumps(t, indent=1))
            print(f"seed {seed}: {n}: " + ("the same" if not best else f"DIFFERENT in {len([b for b in best if not b.startswith('   ')])} traces"), *best[:60], sep="\n", flush=True)

# ------------------------------------------------------------------------------------------------ files

def attempt(act):
    try: r = act(); return "ok" if r is None or not isinstance(r, str) else r
    except OSError as e: return f"{type(e).__name__} {getattr(e, 'winerror', None) or e.errno}"
    except AssertionError as e: return f"no: {e}"
    except SystemExit as e: return UUID.sub("<id>", f"cielR: {e}")[:900]

def handle(path, access, share, act):
    """What `act` gives while another program has `path` open like this."""
    f = k32.CreateFileW; f.restype = ctypes.c_void_p; h = f(str(path), access, share, None, 3, 0, None)
    if h in (None, ctypes.c_void_p(-1).value): return f"the other program cannot open it: {ctypes.get_last_error()}"
    try: return act(h)
    finally: k32.CloseHandle(ctypes.c_void_p(h))

class Overlapped(ctypes.Structure): _fields_ = [("a", ctypes.c_void_p), ("b", ctypes.c_void_p), ("low", ctypes.c_uint32), ("high", ctypes.c_uint32), ("e", ctypes.c_void_p)]

def files_of(l): return sorted(re.sub(UUID, "<id>", p.name) for p in (l.dir / "home/sessions").iterdir() if p.name != ".last-prune")

READ, WRITE, SHARE_ALL = 0x80000000, 0x40000000, 7

def play_files(l):
    out, sessions = {}, l.dir / "home/sessions"; ok_turn = lambda x: (lambda: (x.turn(lab.small(l)), None)[1])
    def thread(state):
        """A cielR with an open thread in one of the states a client leaves it in."""
        l.rng = random.Random(state); x = l.open()
        if state == "new": return x
        x.turn(lab.small(l)); x.turn([[l.read(), l.read()], [{"text": l.text(400)}]])
        if state == "used": return x
        sid = x.sid; x.end(); x = l.start(); x.resume(sid)
        if state == "resumed, used": x.turn(lab.small(l))
        return x
    states = "new", "used", "resumed", "resumed, used"
    old = time.time() - 400 * 86400
    def replace(log): t = log.with_suffix(".other"); t.write_bytes(log.read_bytes()); os.replace(t, log)
    def delete(x): r = subprocess.run([str(l.bin), "sessions", "delete", x.sid], env=l.env(), capture_output=True, text=True); return f"exit {r.returncode} {UUID.sub('<id>', r.stderr.strip())[:200]}"
    def prune(x):
        os.utime(sessions / f"{x.sid}.jsonl", (old, old)); (sessions / ".last-prune").unlink(missing_ok=True); y = l.start(); time.sleep(1.5); there = (sessions / f"{x.sid}.jsonl").exists(); y.end(); return "kept" if there else "deleted"
    def move_folder(x): os.rename(sessions, l.dir / "home/moved"); os.rename(l.dir / "home/moved", sessions)
    acts = {"delete the log": lambda x: os.remove(sessions / f"{x.sid}.jsonl"), "rename the log": lambda x: os.rename(sessions / f"{x.sid}.jsonl", sessions / "renamed.txt"), "rename there and back": lambda x: (os.rename(sessions / f"{x.sid}.jsonl", sessions / "r.txt"), os.rename(sessions / "r.txt", sessions / f"{x.sid}.jsonl"), None)[2],
            "replace the log with a copy": lambda x: replace(sessions / f"{x.sid}.jsonl"), "cielr sessions delete": delete, "prune of another cielr": prune, "move the sessions folder": move_folder, "remove the sessions folder": lambda x: shutil.rmtree(sessions)}
    for state in states:
        for name, act in acts.items():
            x = thread(state); result = attempt(lambda: act(x)); left = files_of(l) if sessions.exists() else ["no folder"]; then = attempt(ok_turn(x)); again = "-" if then != "ok" else attempt(ok_turn(x)); after = files_of(l) if sessions.exists() else ["no folder"]
            out[f"{state}: {name}"] = {"result": result, "files": left, "next turn": then, "the one after": again, "files after": after}
            winlab.stop(l); shutil.rmtree(sessions, ignore_errors=True); left = l.dir / "home/moved"; shutil.rmtree(left, ignore_errors=True)
    # Another program has the log open, as an indexer, a backup or a scanner does.
    for state in "used", "resumed":
        for name, access, share in (("reads and shares all", READ, SHARE_ALL), ("reads and shares only reads", READ, 1), ("reads and shares nothing", READ, 0)):
            x = thread(state); log = sessions / f"{x.sid}.jsonl"; out[f"{state}: another program {name}"] = {"during": attempt(lambda: handle(log, access, share, lambda h: attempt(ok_turn(x)))), "after": attempt(ok_turn(x))}; winlab.stop(l)
        x = thread(state); log = sessions / f"{x.sid}.jsonl"
        def locked(h):
            o = Overlapped(); done = k32.LockFileEx(ctypes.c_void_p(h), 3, 0, 0xffffffff, 0x7fffffff, ctypes.byref(o)); r = attempt(ok_turn(x)); k32.UnlockFileEx(ctypes.c_void_p(h), 0, 0xffffffff, 0x7fffffff, ctypes.byref(o)); return f"locked {done}: {r}"
        out[f"{state}: another program locks the bytes of the log"] = {"during": attempt(lambda: handle(log, READ | WRITE, SHARE_ALL, locked)), "after": attempt(ok_turn(x))}; winlab.stop(l)
        x = thread(state); log = sessions / f"{x.sid}.jsonl"
        def locked_read(h):
            size = log.stat().st_size; o = Overlapped(); done = k32.LockFileEx(ctypes.c_void_p(h), 3, 0, size, 0, ctypes.byref(o)); r = attempt(ok_turn(x)); k32.UnlockFileEx(ctypes.c_void_p(h), 0, size, 0, ctypes.byref(o)); return f"locked {done}: {r}"
        out[f"{state}: another program locks the bytes the log has so far"] = {"during": attempt(lambda: handle(log, READ | WRITE, SHARE_ALL, locked_read)), "after": attempt(ok_turn(x))}; winlab.stop(l)
        x = thread(state); log = sessions / f"{x.sid}.jsonl"
        def mapped(h):
            m = k32.CreateFileMappingW; m.restype = ctypes.c_void_p; s = m(ctypes.c_void_p(h), None, 2, 0, 0, None); r = attempt(ok_turn(x)); k32.CloseHandle(ctypes.c_void_p(s)); return f"mapped {bool(s)}: {r}"
        out[f"{state}: another program maps the log"] = {"during": attempt(lambda: handle(log, READ, SHARE_ALL, mapped)), "after": attempt(ok_turn(x))}; winlab.stop(l)
        x = thread(state); log = sessions / f"{x.sid}.jsonl"
        def edited():
            data = log.read_bytes(); at = data.rindex(b"alpha"); f = open(log, "r+b"); f.seek(at); f.write(b"ALPHA"); f.close()
        out[f"{state}: another program changes 5 bytes"] = {"during": attempt(edited), "after": attempt(ok_turn(x))}; winlab.stop(l)
        x = thread(state); log = sessions / f"{x.sid}.jsonl"
        def cut(): f = open(log, "r+b"); f.truncate(log.stat().st_size // 2); f.close()
        out[f"{state}: another program cuts the log in half"] = {"during": attempt(cut), "after": attempt(ok_turn(x))}; winlab.stop(l)
        shutil.rmtree(sessions, ignore_errors=True)
    # 2 processes on 1 log.
    a = thread("used"); sid = a.sid; b = l.start(); r = {"b resumes": attempt(lambda: (b.resume(sid), None)[1]), "b prompts while a holds it": attempt(ok_turn(b)), "a goes on": attempt(ok_turn(a))}
    seen = len(l.model.reqs); a.end(); r["b after a ended"] = attempt(ok_turn(b)); r["b's request has"] = f"{l.model.keep[seen][2].count(b'call_id')} calls in {len(l.model.keep[seen][2])} bytes" if len(l.model.keep) > seen else "-"; r["b once more"] = attempt(ok_turn(b)); out["2 processes"] = r; winlab.stop(l)
    a = thread("resumed"); sid = a.sid; b = l.start(); b.resume(sid); r = {"b": attempt(ok_turn(b)), "a while b holds it": attempt(ok_turn(a))}; b.end(); seen = len(l.model.keep); r["a after b"] = attempt(ok_turn(a)); r["a's request has"] = f"{l.model.keep[seen][2].count(b'call_id')} calls in {len(l.model.keep[seen][2])} bytes" if len(l.model.keep) > seen else "-"; r["log can be read"] = attempt(lambda: (a.end(), l.start().resume(sid), None)[2]); out["2 processes, resumed before the other wrote"] = r; winlab.stop(l)
    a = thread("used"); sid = a.sid; f = l.start(); r = {"fork while open": attempt(lambda: (f.call("session/fork", {"sessionId": sid, "cwd": str(l.dir / "work"), "mcpServers": []}), None)[1]), "source goes on": attempt(ok_turn(a))}; out["fork of an open thread"] = r; winlab.stop(l)
    # Many threads of 1 folder at once, 2 processes that delete and resume.
    return out

def files(folder, a):
    names = sorted((f.stem for f in Path(folder).glob("*.exe")), key=lambda n: (n != "main", n)); seen = {}
    for n in names:
        l = Lab(Path(folder) / f"{n}.exe", a.seed, name="files", pin=False); l.model.keep = []
        try: seen[n] = play_files(l)
        finally: winlab.stop(l); l.model.sock.close(); clear(l.dir)
        print(f"\n== {n}", flush=True)
        for case, r in seen[n].items():
            r = json.loads(UUID.sub("<id>", json.dumps(r)))
            seen[n][case] = r; same = n != "main" and seen["main"].get(case) == r
            if not same: print(f"  {case}: {json.dumps(r)}" + (f"\n      main: {json.dumps(seen['main'].get(case))}" if n != "main" else ""), flush=True)
        if n != "main": print(f"  {sum(seen['main'].get(c) == r for c, r in seen[n].items())} of {len(seen[n])} cases are as with main")

if __name__ == "__main__":
    p = argparse.ArgumentParser(); p.add_argument("folder"); p.add_argument("what"); p.add_argument("--seeds", type=int, default=2); p.add_argument("--seed", type=int, default=1); p.add_argument("--keep")
    a = p.parse_args(); lab.certs = winlab.certs; winlab.RATE = winlab.cycles_per_ms(); threading.excepthook = lambda e: None if issubclass(e.exc_type, (OSError, ValueError, IndexError)) else threading.__excepthook__(e); sys.stdout.reconfigure(encoding="utf-8")
    {"tools": tools, "files": files}[a.what](a.folder, a)
