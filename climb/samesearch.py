"""samesearch.py <old> <new> <folder>... [--calls 400] [--seed 1]: whether 2 binaries give the model the same bytes for random `grep`,
`find` and `ls` calls in real folders. It only reads there. A folder that something else writes to can differ, so a call that differs is
asked again, and only one that differs 3 times is printed. The patterns are made of words, numbers and names that the folder holds."""
import argparse, json, random, re, shutil, subprocess, sys, types
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent))
import lab as L, search

def names(folder, rng):
    """Files that git knows, and words of some of them."""
    out = [f for f in subprocess.run(["git", "-C", folder, "ls-files", "-z"], capture_output=True, text=True, errors="surrogateescape").stdout.split("\0") if f and (Path(folder) / f).is_file()]
    files = rng.sample(out, min(len(out), 400)); text = "\n".join((Path(folder) / f).read_bytes()[:20000].decode(errors="replace") for f in files)
    return [f for f in files if f.isprintable()], text.splitlines(), sorted(set(re.findall(r"\w{3,20}", text)))

def pattern(rng, lines, words):
    """A regex that often matches: pieces of a real line, some of them made wider."""
    kind, word = rng.randrange(10), lambda: rng.choice(words)
    if kind == 0: return re.sub(r"\W", ".", rng.choice(lines).strip()[:40]) or "x"
    if kind == 1: return rng.choice([r"\bA\w*\b", r"\w+A\(", r"^\s*A\s+\w+", r"A\w+", r"\w+A", r"\w*A\w*B", r"A.*\w$", r"\d+", r"\d+\.\d+", r"\d\d\w", r"[\w-]+A", r"\w\W\w+A", r"\W\d\W", r"\w{3}A", r"A\d*", r"\D\d\D", r"(\w+)\s*=\s*\d", r"\w+[^\w]A", r"(?i)A\w", r"\S+\d\w*\s*$", r"[^\]]\w+A", r"\\\w+", r"\w", r"(?-u)\wA", r"(?x) \w + A # b", r"^\w+$", r"\B\w\B"]).replace("A", word()).replace("B", word())
    if kind == 2: return f"{word()}|{word()}|\\w+{word()}"
    line = rng.choice(lines).strip()[:rng.choice([12, 30, 60])]; out = []
    for piece in re.findall(r"\w+|\W", line):
        if rng.random() < .4 and piece.isdigit(): piece = rng.choice([r"\d+", r"\d", r"\d*", r"\w+"])
        elif rng.random() < .3 and re.match(r"\w", piece): piece = rng.choice([r"\w+", r"\w*", r"\w", piece[:2] + r"\w*"])
        elif rng.random() < .2 and piece.isspace(): piece = r"\s+"
        else: piece = re.sub(r"([^\w\s])", r"\\\1", piece) if piece.isascii() else piece
        out.append(piece)
    return "".join(out) or "x"

def call(rng, files, lines, words):
    f = rng.choice(files); up = f.rsplit("/", rng.randint(1, 3))[0] if "/" in f and rng.random() < .5 else None; where = {"path": up} if up else {}; ext = Path(f).suffix or ".x"
    glob = lambda: rng.choice([f"*{ext}", f"**/*{ext}", Path(f).name, f"*{Path(f).stem[1:]}*", "*.{ts,rs,md}", f"{f.split('/')[0]}/**", f"!*{ext}", f"{Path(f).name[:2]}*", "[a-m]*", f])
    kind = rng.random()
    if kind < .15: return "ls", where
    if kind < .4: return "find", {"pattern": glob().lstrip("!"), **where, **({"limit": rng.choice([3, 50, 5000])} if rng.random() < .4 else {})}
    args = {"pattern": pattern(rng, lines, words), **where}
    if rng.random() < .3: args["ignoreCase"] = True
    if rng.random() < .15: args["literal"] = True
    if rng.random() < .3: args["glob"] = glob()
    if rng.random() < .3: args["context"] = rng.choice([1, 2, 5])
    if rng.random() < .3: args["limit"] = rng.choice([1, 7, 1000])
    return "grep", args

def answers(l, x, calls):
    """The result of each call as the client sees it, whose text is the one for the model."""
    n = len(x.ups); first = len(l.model.reqs); x.turn([[{"call": t, "args": a} for t, a in calls], [{"text": "ok"}]]); got = {}
    for _, j in x.ups[n:]:
        u = j["params"]["update"]
        if u.get("status") in ("completed", "failed"): got[u["toolCallId"]] = (u["status"], json.dumps(u.get("content")))
    assert len(got) == len(calls), (calls, got); return [got[k] for k in sorted(got, key=lambda k: int(k.rsplit("_", 1)[-1]))]

def main():
    p = argparse.ArgumentParser(description=__doc__); p.add_argument("old"); p.add_argument("new"); p.add_argument("folders", nargs="+"); p.add_argument("--calls", type=int, default=400); p.add_argument("--seed", default="1"); a = p.parse_args(); bad = 0
    for folder in a.folders:
        folder = str(Path(folder).resolve()); rng = random.Random(a.seed + folder); has = names(folder, rng); labs = []
        for b in a.old, a.new:
            l = L.Lab(types.SimpleNamespace(binary=b, seed="1", pace=False, real=False, far=0, nopin=True, disk=False, prof=None, strace=None, socket=False)); (l.dir / "user/.gitconfig").write_text(search.CONFIG); (l.dir / "user/.config/git").mkdir(parents=True); (l.dir / "user/.config/git/ignore").write_text(search.EXCLUDES); labs.append((l, l.start()))
        def ask(calls):
            both = []
            for l, x in labs:
                x.sid = x.call("session/new", {"cwd": folder, "mcpServers": []})[2]["sessionId"]; x.call("session/set_config_option", {"sessionId": x.sid, "configId": "mode", "value": "full"}); both.append(answers(l, x, calls))
            return both
        hits = size = failed = 0
        for at in range(0, a.calls, 5):
            calls = [call(rng, *has) for _ in range(5)]
            for c, old, new in zip(calls, *ask(calls)):
                hits += "No matches found" not in old[1] and "No files found" not in old[1]; size += len(old[1]); failed += old[0] == "failed"; tries = 0
                while old != new and tries < 3: tries += 1; (old,), (new,) = ask([c])
                if old != new: bad += 1; print("DIFFERS", folder, json.dumps(c), "\n  old:", old[1][:600], "\n  new:", new[1][:600])
        print(f"{folder}: {a.calls} calls, {hits} found something, {failed} failed, {size / 1e6:.1f} MB of results"); [(x.end(), shutil.rmtree(l.dir, ignore_errors=True)) for l, x in labs]
    print("the same" if not bad else f"{bad} differ"); sys.exit(bool(bad))
if __name__ == "__main__": main()
