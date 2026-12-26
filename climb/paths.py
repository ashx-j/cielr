"""Random folder trees with symlinks and odd names, and many tool calls on them. Run like differ.py."""
import sys, os, random, json, re
import differ as d
from differ import ROOT, WORK, OTHER, USER, HOME
NAMES = ["a", "b", "c", ".d", "e e", "café", "日本", "-x", "...", "n\nl", "\\", "x.rs", "y.txt", "z.log", "auth.json", ".credentials.json", "environ", "cmdline", "L" * 255, ".codex", "\udcff\udcfe", "‮q", "A", " s "]
SPECIAL = lambda: [str(HOME), f"{HOME}/auth.json", str(USER), f"{USER}/.codex/auth.json", f"{USER}/.claude", f"{USER}/.claude/.credentials.json", "/proc/self/environ", "/proc/self/cwd", "/proc/self/root", "/proc/self/fd/0", "/proc/1/cmdline", str(OTHER), str(WORK), "/", ".", "..", "../..", f"{OTHER}/far.txt", "/etc/ssl/certs", "/dev/null", "/dev/stdin", "/proc/self/task/x"]

def fill(w, folder, depth, count):
    rng = w.rng
    for name in rng.sample(NAMES, rng.randrange(4, 16)):
        if count[0] <= 0: return
        p = folder / name; pick = rng.random(); count[0] -= 1
        try:
            if pick < .35 and depth < 6: p.mkdir(); fill(w, p, depth + 1, count); w.dirs.append(p)
            elif pick < .62: p.write_text(rng.choice(["needle %d\n" % count[0], "one\nneedle\ntwo\n", "x\n" * 30 + "needle", "none\n", ""])); w.files.append(p)
            elif pick < .94: p.symlink_to(target(w)); w.links.append(p)
            elif pick < .97: os.mkfifo(p)
            elif pick < .98: os.mknod(p, 0o140600)
        except OSError: pass
    r = rng.random()
    if r < .12: (folder / ".gitignore").write_text(rng.choice(["*.log\n", "a\n", "b/\n", "!x.rs\n*\n"]))
    elif r < .2: (folder / ".ignore").write_text(rng.choice(["*.txt\n", "/c\n", "e*\n"]))
    elif r < .26 : os.makedirs(folder / ".git/info", exist_ok=True)

def target(w):
    rng = w.rng
    if rng.random() < .25: return rng.choice(SPECIAL())
    parts = [rng.choice(["..", ".", *NAMES[:20], *NAMES[:12]]) for _ in range(rng.randrange(1, 5))]
    t = rng.choice(["/", "/", "//", "/./"]).join(parts)
    if rng.random() < .25: t = f"{WORK}/{t}"
    return (t + rng.choice(["", "", "", "/"]))[:3000]

def path(w):
    rng = w.rng; pick = rng.random()
    if pick < .3: p = str(rng.choice(w.links or w.dirs))
    elif pick < .45: p = str(rng.choice(w.files or w.dirs))
    elif pick < .6: p = str(rng.choice(w.dirs))
    elif pick < .68: p = rng.choice(SPECIAL())
    else:
        p = str(WORK)
        for _ in range(rng.randrange(1, 6)):
            try: have = sorted(os.listdir(p))
            except OSError: have = []
            p += rng.choice(["/", "/", "//", "/./"]) + (rng.choice(have) if have and rng.random() < .85 else rng.choice(["..", ".", "missing", "M" * rng.choice([254, 255, 256]), *NAMES[:8]]))
    r = rng.random()
    if r < .1: p += rng.choice(["/", "/.", "//", "/.."])
    elif r < .25: p += "/" + rng.choice([*NAMES[:20], "auth.json", ".credentials.json", "new", "new/f", "../auth.json"])
    elif r < .27: p = p + "/." * ((rng.randrange(4085, 4100) - len(os.fsencode(p))) // 2)
    if p.startswith(str(WORK) + "/") and rng.random() < .5: p = p[len(str(WORK)) + 1:].lstrip("/") or "."
    p = p.encode("utf-8", "surrogateescape").decode("utf-8", "replace")
    return f"{OTHER}/far.txt" if own(p) else p

def own(p):
    """Whether `p` leads to the binary under test, which is another one in every build."""
    full = os.path.join(WORK, os.path.expanduser(p)); folder, name = os.path.split(os.path.normpath(full))
    try: ends = {os.path.realpath(full), os.path.normpath(full), os.path.join(os.path.realpath(folder), name)}
    except (OSError, ValueError): return False
    return any(end == str(ROOT / "cielr") or re.fullmatch(r"/proc/.*/exe", end) for end in ends)

def small(p):
    """`p`, or a small folder where a search would go through much of the machine."""
    try: real = os.path.realpath(os.path.join(WORK, os.path.expanduser(p[:4000])))
    except (OSError, ValueError): return p
    return p if real.startswith("/tmp/w/") or not os.path.isdir(real) else "/etc/ssl/certs"
def call(w, writes=True, asks=False):
    rng = w.rng; pick = rng.random(); p = path(w)
    if rng.random() < .35 and w.files: p = str(rng.choice(w.files if pick < .3 or pick > .63 else w.dirs)).replace(str(WORK) + '/', '').encode('utf-8', 'surrogateescape').decode('utf-8', 'replace')
    if pick < .3 or not writes and pick < .5: return ("call", "read", {"path": p})
    if pick < .42: return ("call", "grep", {"pattern": rng.choice(["needle", "n", "one"]), "path": small(p), **({"glob": rng.choice(["*.rs", "**/a/**", "!*.txt"])} if rng.random() < .2 else {}), **({"context": 1} if rng.random() < .2 else {}), "limit": rng.choice([5, 1000])})
    if pick < .53: return ("call", "find", {"pattern": rng.choice(["*", "*.rs", "**/a/**", "auth.json", "*.json"]), "path": small(p), "limit": rng.choice([10, 2000])})
    if pick < .63: return ("call", "ls", {"path": p})
    if not writes: return ("call", "read", {"path": p})
    if asks and pick < .75: return ("call", "bash", {"command": rng.choice(["echo ran %s", "true '%s'", "true %s && true %s x", "true a=%s;true \"%s\""]).replace("%s", p[:600]).replace("\n", " ").replace("‮", "").replace("`", "")})
    if pick < .83: return ("call", "write", {"path": p, "content": rng.choice(["needle new\n", "", "one\nneedle\ntwo\n", "x" * 5000])})
    return ("call", "edit", {"path": p, "edits": [{"oldText": rng.choice(["needle", "one", "two\n"]), "newText": rng.choice(["needle needle", "ONE\n", "\"\t\\\u0001"])}]})

def setup(w):
    w.dirs, w.files, w.links = [WORK], [], []; w.holds = False
    for p in (USER / ".codex", USER / ".claude"): p.mkdir()
    (USER / ".codex/auth.json").write_text("secret codex needle"); (USER / ".claude/.credentials.json").write_text("secret claude needle"); (OTHER / "far.txt").write_text("needle far\n")
    fill(w, WORK, 0, [w.rng.randrange(60, 350)]); rng = w.rng
    for p in rng.sample(w.dirs, min(len(w.dirs), rng.randrange(0, 4))):
        if p != WORK: p.chmod(rng.choice([0, 0o444, 0o111, 0o555, 0o1777]))
    for p in rng.sample(w.files, min(len(w.files), 3)): os.path.lexists(p) and p.chmod(rng.choice([0, 0o400, 0o200]))
    if rng.random() < .3: w.env["CODEX_HOME"] = str(rng.choice(w.links or w.dirs)).encode("utf-8", "surrogateescape").decode("utf-8", "replace")
    if rng.random() < .3: w.env["CIELR_CLAUDE_CONFIG_DIR"] = str(rng.choice(w.dirs)).encode("utf-8", "surrogateescape").decode("utf-8", "replace")

def finish(w):
    for p in sorted(w.dirs): os.path.isdir(p) and not p.is_symlink() and p.chmod(0o755)
    for p in w.files:
        if p.is_file() and not p.is_symlink(): p.chmod(0o644)

def case_paths(w):
    """Mode full: read, write, edit, find, grep and ls on random paths."""
    setup(w); a = w.agent(); sid = w.new(a)
    w.turn(a, sid, [w.says([call(w) for _ in range(30)], plain=True) for _ in range(6)] + [w.says([("text", "ok")], plain=True)], "go")
    a.end(); finish(w)

def case_asks(w):
    """Modes ask and auto: what cielR asks about, and what the reviewer is told."""
    setup(w); a = w.agent(); sid = w.new(a, mode=w.rng.choice(["ask", "auto"])); w.policy = lambda agent, m: w.decide(m, (45, 25, 30, 0)); w.script([d.verdict(w) for _ in range(200)], "review")
    for _ in range(3): w.turn(a, sid, [w.says([call(w, asks=True) for _ in range(14)], plain=True) for _ in range(3)] + [w.says([("text", "ok")], plain=True)], "go")
    a.end(); finish(w)

if __name__ == "__main__":
    for n in [n for n in vars(d) if n.startswith("case_")]: delattr(d, n)
    d.case_paths, d.case_asks = case_paths, case_asks
    sys.exit(d.main())
