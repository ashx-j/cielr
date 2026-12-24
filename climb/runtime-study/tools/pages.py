"""pages.py <cielr with symbols> <folder of real.py>: whose code the touched pages hold, and what each streamed piece executes."""
import collections, os, re, subprocess, sys
binary, d = sys.argv[1:]
phases = []
for i in range(4):
    rows = open(f"{d}/steps.{i}").read().splitlines(); print("phase", i, rows[0]); phases.append({int(a, 16): int(c) for a, c in (r.split() for r in rows[1:])})
every = sorted(set().union(*phases))
cache = f"{d}/lines"
if not os.path.exists(cache):
    with open(cache, "w") as f: subprocess.run(["addr2line", "-a", "-i", "-f", "-C", "-e", binary], input="\n".join(map(hex, every)), text=True, stdout=f, check=True)
owner, where = {}, {}
def crate(path):
    if m := re.search(r"/registry/src/[^/]+/([^/]+)-\d[^/]*/(.*?)(:|$)", path):
        c = m[1]
        if c == "tokio": return "tokio sync" if m[2].startswith("src/sync") else "tokio"
        return "tokio" if c in ("mio", "signal-hook-registry", "tokio-macros", "socket2") else c
    if "/rustc/" in path or "/library/" in path: return "std"
    if "/src/" in path or path.startswith("src/"): return "cielr"
    return "libc" if "musl" in path or "zig" in path else "?"
def by_name(function):
    m = re.match(r"[<&(]*(?:dyn )?(\w+)(?:\[[0-9a-f]+\])?::", function); c = m[1] if m else "?"
    return "std" if c in ("std", "core", "alloc", "hashbrown") else "tokio sync" if "tokio::sync" in function[:20] else "tokio" if c in ("tokio", "mio", "signal_hook_registry") else c
at, frames = None, []
def close():
    if at is None: return
    # The innermost frame outside std owns an instruction: `Vec::push` called by tokio is tokio's.
    named = [c if (c := crate(p)) != "?" else by_name(f) for f, p in frames]; owner[at] = next((c for c in named if c not in ("std", "?")), named[0] if named else "?"); where[at] = frames[0][0] if frames else "?"
it = iter(open(cache))
for line in it:
    line = line.rstrip()
    if re.fullmatch(r"0x[0-9a-f]+", line): close(); at, frames = int(line, 16), []
    else: frames.append((line, next(it).rstrip()))
close()
KB = 1024
resident = {int(l.split()[0], 16) for l in open(f"{d}/resident") if l.split()[2] == "r-xp"}
print("resident code pages of an empty thread:", len(resident) * 4, "KiB")
def report(name, touched):
    pages = collections.defaultdict(collections.Counter); windows = collections.defaultdict(collections.Counter); bytes_ = collections.Counter()
    for a in touched: pages[a // 4096][owner[a]] += 1; windows[a // 65536][owner[a]] += 1; bytes_[owner[a]] += 1
    print(f"\n{name}: {len(pages) * 4} KiB in touched 4 KiB pages, {len(windows) * 64} KiB in touched 64 KiB groups")
    print("%-14s %10s %12s %12s %12s %12s" % ("code of", "instrs", "pages KiB", "only it KiB", "groups KiB", "only it KiB"))
    for c, n in bytes_.most_common(14):
        print("%-14s %10d %12d %12d %12d %12d" % (c, n, 4 * sum(c in p for p in pages.values()), 4 * sum(set(p) == {c} for p in pages.values()), 64 * sum(c in w for w in windows.values()), 64 * sum(set(w) == {c} for w in windows.values())))
report("start and session/new", phases[0])
report("start and 4 streamed turns", every)
delta = collections.Counter()
for a in set(phases[2]) | set(phases[3]): delta[owner[a]] += (phases[3].get(a, 0) - phases[2].get(a, 0)) / 40
print("\ninstructions per streamed piece:", round(sum(delta.values())))
for c, n in delta.most_common(16): print("%-14s %8.0f" % (c, n))
fns = collections.Counter()
for a in set(phases[2]) | set(phases[3]):
    if owner[a] == "tokio": fns[where[a]] += (phases[3].get(a, 0) - phases[2].get(a, 0)) / 40
print("\ntokio's, by function"); [print("%8.0f %s" % (n, f[:130])) for f, n in fns.most_common(25)]
