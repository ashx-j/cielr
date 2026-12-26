"""The scene `search` of lab.py: `ls`, `find` and `grep` in a folder like a real project.

It has a `.git`, GitHub's `.gitignore` for Node, a few nested ones, a `~/.gitconfig` and the user's own excludes, things to skip, and
some text beyond ASCII. Next to it is a larger folder, `../large`, whose ignore file has 20 rules that say nothing about a name, for
`find_rules` and `grep_lines`. Each kind of call goes out alone in its answer, in turns, and `read` is a call that searches nothing. `ms` is the
time from the end of the answer to the next request, `cpu` that of the whole round, `first` the time of a process's first search, and the
memory is that after 1 `ls` and after the first round of every kind. `gone` counts, over all rounds, results that differ from the first round's."""
import shutil, statistics as st, time

CONFIG = "[user]\n\tname = A Person\n\temail = a@example.com\n[init]\n\tdefaultBranch = main\n[credential]\n\thelper = store\n"
EXCLUDES = "**/.claude/settings.local.json\n.DS_Store\n*.swp\n"
INNER = "dist\n*.tsbuildinfo\n.env*\n.turbo\n!keep.log\n"
KINDS = {
    "read": ("read", {"path": "package.json"}),
    "ls": ("ls", {}),
    "find_ts": ("find", {"pattern": "*.ts"}),
    "find_none": ("find", {"pattern": "src/**/*.zz"}),
    "grep_plain": ("grep", {"pattern": "needle_zz"}),
    "grep_hits": ("grep", {"pattern": "queue_1", "context": 2}),
    "grep_word": ("grep", {"pattern": r"class \w+Service"}),
    "grep_words": ("grep", {"pattern": r"\w+Error\("}),
    "grep_digits": ("grep", {"pattern": r"\d+\.\d+\.\d+"}),
    "grep_start": ("grep", {"pattern": r"^\s*(async )?function\s+\w+", "ignoreCase": True}),
    "find_rules": ("find", {"pattern": "*.zz", "path": "../large"}),
    "grep_lines": ("grep", {"pattern": r"^\s*\w+\(\w*\)zz$", "path": "../large"}),
    "grep_glob": ("grep", {"pattern": r"let \w+_1\d* = zz", "glob": "*.{ts,tsx}"}),
}

def project(l, rules, files=300, folders=40):
    """Puts the project in place of the lab's plain folder."""
    work, user, r = l.dir / "work", l.dir / "user", l.rng
    shutil.rmtree(work)
    def put(path, text): path.parent.mkdir(parents=True, exist_ok=True); path.write_text(text)
    put(user / ".gitconfig", CONFIG); put(user / ".config/git/ignore", EXCLUDES)
    put(work / ".git/HEAD", "ref: refs/heads/main\n"); put(work / ".git/info/exclude", "# git ls-files --others --exclude-from=.git/info/exclude\n")
    put(work / ".gitignore", rules); put(work / "package.json", '{"name": "a", "version": "1.20.3"}\n'); put(work / "README.md", "# A project\n" + l.text(3000) + "\n")
    for i in range(files):
        f = i % folders; lines = l.code(r.choice([1500, 3000, 6000, 9000, 15000, 30000])).splitlines(True)
        if i % 9 == 0: lines[len(lines) // 2] = f"export class Store{i}Service {{ // café — {l.text(30)}\n"
        if i % 7 == 0: lines[len(lines) // 3] = f'  throw new ParseError("no {l.text(20)}…")\n'
        put(work / f"packages/part_{f % 5}/src/{'abcdefgh'[f % 8]}_{f}/{r.choice(['store', 'fetch', 'parse', 'token'])}_{i}.ts", "".join(lines))
    for part in range(5):
        here = work / f"packages/part_{part}"; put(here / ".gitignore", INNER); put(here / "package.json", "{}\n"); put(here / "keep.log", "kept\n"); put(here / "npm-debug.log.1", "skipped\n"); put(here / ".env.local", "A=1\n")
        for i in range(10): put(here / f"dist/{i}.js", l.code(2000)); put(work / f"node_modules/dep_{part}/{i}.js", l.code(2000))

    large = l.dir / "large"; put(large / ".git/HEAD", "ref: refs/heads/main\n"); put(large / ".gitignore", "".join(f"apps/app-{i}/build/*\n" for i in range(20)))
    texts = [l.code(6000) for _ in range(20)]
    for i in range(2000): put(large / f"apps/app-{i % 20}/part_{i % 100}/{i}.ts", texts[i % 20])

def search(l, rules, rounds=12, starts=8):
    project(l, rules); firsts, ones, call = [], [], lambda k: {"call": KINDS[k][0], "args": KINDS[k][1]}
    def waits(x, script):
        n = len(l.model.reqs); c = x.cpu(); x.turn([*script, [{"text": "ok"}]]); c = x.cpu() - c; came = [q[0] for q in l.model.reqs[n:]]
        return [(b - a) * 1e3 for a, b in zip(l.model.ends[-len(came):], came[1:])], c
    for _ in range(starts):
        x = l.start(); x.new(); waits(x, [[call("read")]]); firsts.append(waits(x, [[call("ls")]])[0][0]); time.sleep(.2); ones.append(x.mem()); x.end()
    x = l.start(); ms, cpu, said, gone = {k: [] for k in KINDS}, {k: [] for k in KINDS}, {}, 0
    for n in range(rounds):
        x.new()  # The history of a long thread would be in every number.
        for k in KINDS:
            ups = len(x.ups); w, c = waits(x, [[call(k)]] * 3)
            told = [j["params"]["update"].get("content") for _, j in x.ups[ups:] if j["params"]["update"].get("status") in ("completed", "failed")]; assert len(told) == 3, (k, told); gone += any(t != said.setdefault(k, told[0]) for t in told)
            if n: ms[k] += w; cpu[k].append(c / 3)
        if n == 0: time.sleep(.3); many = x.mem()
    x.end(); one = {k: st.median(m[k] for m in ones) for k in ones[0]}
    return {"first": st.median(firsts), "one": one, "all": many, "ms": {k: st.median(v) for k, v in ms.items()}, "cpu": {k: st.median(v) for k, v in cpu.items()}, "gone": gone}
