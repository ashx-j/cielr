"""Keeps `order.txt`, the functions cielR runs and the constants it reads, which `build.rs` has the
linker put next to each other.

Usage, from the root of the repo:
  agent-build python3 -B scripts/layout/layout.py record   writes the list again, about 30 minutes, with valgrind
  agent-build python3 -B scripts/layout/layout.py check    says how well the list fits this code

Linux maps a file in pieces of 64 KiB around each page a program touches. With the functions in the
compiler's order an empty thread held 4.7 of the 7 MiB of code, of which it ran 0.6.

`record` traces the shipped binary in sessions of real use with a fake model, and the test suite,
which covers errors, the commands and what is rare. It needs valgrind, Claude Code and
user namespaces, and every test of the binary has to pass, because the list would miss what does not
run. A name leaves out what changes without the function: the crate hashes, which `*` stands for, and
LLVM's numbers. So a list that is too old still builds, and costs memory only for the names it lacks.
What most sessions run comes first, and what only the Claude route runs last, so a thread holds less
of what others run. The functions of as many sessions are in the order of their first call, because the ones that run together
are then close to each other. The others are in the order of their names.

Of 1.1 MiB of constants a turn reads 60 KiB. Most have no name in the code. The compiler names them
after a hash of their crate and a number, so another version, feature or profile of a dependency and
another compiler rename them. cielR's own unnamed ones get new names with every change and are not
listed.

The list starts with what a thread of the sessions held when it was new. That is what `check` goes by
for the constants.
"""

import json
import os
import re
import shutil
import subprocess
import sys
from bisect import bisect, bisect_left
from collections import Counter
from pathlib import Path

from session import CLAUDE, PLAYS
from tracer import Program, trace

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
ORDER = HERE / "order.txt"
TARGET = "x86_64-unknown-linux-musl"
# Apart from target/, because this binary keeps its symbols.
FOLDER = ROOT / "target/layout"
# A function that the tests of so many modules run belongs to no feature.
MANY = 4
# Whether a small function runs often depends on timing, and 1 that runs among code that does not
# costs as much as a large one. So all small ones the tests run are next to each other.
SMALL_BYTES = 256
# Code that exists once for each kind of processor. The recording one runs only its own.
PROCESSORS = re.compile("4ring4aead|6memchr4arch6x86_64")
# Waiting for a lock. Whether 2 threads of a start meet at one is chance, so it is with the start's code.
WAITING = re.compile(r"5cielr4heap.*_4Heap(4wait|4look|12wait_or_move)$|5futex.*contended$|^__(timed)?wait$")
# What `check` allows, in percent: listed functions that are not in the binary, and functions the
# sessions ran that are not listed.
UNKNOWN_MAX, UNLISTED_MAX = 10, 3
# How many MiB more a thread may hold than with a new list. It is 0.36 with all constants outdated.
GROWTH_MAX = 0.15
# The first line of the list, and the title of a module's group.
TOTAL, TESTS = "# {} names.", "# Tests of {}."
# The constants that `build.rs` orders, by the name of their section.
CONSTANT = re.compile(r"(\.(?:rodata|data\.rel\.ro)\.(?:unlikely\.)?)(_R.*|\.Lanon\..*|\.Lswitch\.table\..*)")


def cargo(command, *arguments, **profile):
    """Builds the release profile with these changes to it. Returns the path of the program and what
    the linker said."""
    profile = {f"CARGO_PROFILE_RELEASE_{name.upper()}": value for name, value in profile.items()}
    done = subprocess.run(
        [Path.home() / ".cargo/bin/cargo", command, "--bin", "cielr", "--release", "--locked", "--target", TARGET,
         "--target-dir", FOLDER, "--message-format", "json", *arguments],
        cwd=ROOT, env={**os.environ, **profile}, stdout=subprocess.PIPE, text=True)
    built = [json.loads(line) for line in done.stdout.splitlines()]
    said = [made["message"] for made in built if made["reason"] == "compiler-message"]
    linker = "".join(text["message"] for text in said if text["message"].startswith("linker stdout:"))
    print(*(text["rendered"] for text in said if not text["message"].startswith("linker std")), file=sys.stderr)
    if done.returncode:
        raise SystemExit(done.returncode)
    return next(made["executable"] for made in built if made.get("executable") and made["profile"]["test"] == (command == "test")), linker


def shipped():
    """The shipped binary with its symbols, and where its constants are. The profile stays as it is,
    because cargo hashes it into the names of all crates, and the compiler then makes slightly
    different code."""
    path, linker = cargo("rustc", "--", "-C", "strip=none", "-C", "link-arg=-Wl,--print-map", "-W", "linker-messages")
    return Program(path), constants(linker)


# What a symbol says besides the path and the types of a function: a crate's hash, which impl block
# of its module it is in, places earlier in the same symbol, and the number LLVM gives a copy.
PASSING = [(r"Cs[0-9A-Za-z]+_(?=\d)", "Cs*_"), (r"(?<=[MX])(s[0-9A-Za-z]*_)?(?=[NCI])", "*"),
           (r"B[0-9A-Za-z]*_", "B*_"), (r"\.(llvm\.)?\d+$", ".*")]


def plain(symbol):
    for part, wildcard in PASSING if symbol.startswith("_R") else PASSING[-1:]:
        symbol = re.sub(part, wildcard, symbol)
    return symbol


def names(program, addresses):
    return {plain(symbol) for address in addresses for symbol in program.functions[address]}


def constants(linker):
    """The address, the size and the name of each constant in the linker's map, by address."""
    found = re.findall(r"^ *([0-9a-f]+) +[0-9a-f]+ +([0-9a-f]+) +\d+ .*:\((\.\S+)\)$", linker, re.M)
    hashes = Counter(re.findall(r":\(\S+\.Lanon\.([0-9a-f]+)", linker))
    own = f".Lanon.{hashes.most_common(1)[0][0]}."
    places = []
    for address, size, section in found:
        if (named := CONSTANT.fullmatch(section)) and own not in section:
            kind, name = named.groups()
            if name.startswith("_R"):
                name = plain(name)
            elif name.startswith(".Lswitch"):
                name = ".Lswitch.table." + plain(re.sub(r"(\.\d+)*(\.rel)?$", "", name.removeprefix(".Lswitch.table."))) + "*"
            places.append((int(address, 16), int(size, 16), kind + name))
    return sorted(places)


def playable():
    """The sessions this machine can play. CI's has no Claude Code."""
    plays = [play for play in PLAYS if play != "claude" or CLAUDE.exists()]
    if len(plays) < len(PLAYS):
        print(f"There is no Claude Code at {CLAUDE}, so nothing here is about its route.")
    return plays


def session(program, what):
    ran, code = trace(program, [sys.executable, "-B", HERE / "session.py", program.path, what], log=FOLDER / f"{what}.log")
    if code:
        raise SystemExit(f"The session `{what}` failed: {FOLDER / what}.log")
    return ran


def called(program, what):
    """The names of the functions a session runs, in the order of their first call."""
    return dict.fromkeys(name for address in session(program, what) for name in sorted(names(program, [address])))


def reads(program, places, what):
    """The names of the constants a session reads, in the order of their first read. Valgrind notes
    every access to memory for this, which takes some minutes."""
    slow, log = FOLDER / "reading", FOLDER / f"{what}.reads"
    log.unlink(missing_ok=True)
    slow.write_text(f"""#!/bin/bash
[ "$1" = acp ] || exec {program.path} "$@"
{{ valgrind --tool=lackey --trace-mem=yes --log-fd=9 {program.path} "$@" 9>&1 >&8 |
  awk '/^ [LM] 01/ && !seen[$2]++ {{ print $2 }}' >> {log}; }} 8>&1
""")
    slow.chmod(0o755)
    subprocess.run([sys.executable, "-B", HERE / "session.py", slow, what], check=True, stdout=subprocess.DEVNULL)
    ran, starts = {}, [address for address, _, _ in places]
    for line in log.read_text().splitlines():
        address, size = line.split(",")
        first, end = int(address, 16), int(address, 16) + int(size)
        for start, size, name in places[max(0, bisect(starts, first) - 1):bisect_left(starts, end)]:
            if first < start + size:
                ran.setdefault(name)
    return ran


def steady(ran, before):
    """The names in the order of their first use. Threads take turns in another order each time, so a
    name of the list before keeps its place, and a new one goes behind the one that ran before it."""
    order, last = [name for name in before if name in ran], None
    known = {*order}
    for name in ran:
        if name not in known:
            order.insert(order.index(last) + 1 if last else 0, name)
        last = name
    return order


def tests(program):
    """The names of the tests by module. Those of the Claude route are a module of their own."""
    printed = subprocess.run([program.path, "--list", "--format", "terse"], cwd=ROOT, check=True, capture_output=True, text=True)
    modules = {}
    for line in printed.stdout.splitlines():
        name = line.removesuffix(": test")
        module = "claude" if "::claude::" in name else name.split("::")[0]
        modules.setdefault(module, []).append(name)
    return modules


def listed():
    return [line for line in ORDER.read_text().splitlines() if not line.startswith("#")]


def gaps():
    """What the list has lost since `record` wrote it, and the modules whose tests it never saw."""
    lines, found = ORDER.read_text().splitlines(), []
    if lines[0] != TOTAL.format(len(listed())):
        found.append(f"it has {len(listed())} names, and its first line is `{lines[0]}`")
    for path in sorted((ROOT / "src").iterdir()):
        files = path.rglob("*.rs") if path.is_dir() else [path]
        if TESTS.format(path.stem) not in lines and any(re.search(r"#\[(tokio::)?test\b", file.read_text()) for file in files):
            found.append(f"it has no group for the tests of {path.stem}")
    if TESTS.format("claude") not in lines:
        found.append("it has no group for the tests of the Claude route")
    return found


def record():
    if not shutil.which("valgrind"):
        raise SystemExit("Install valgrind first.")
    if not CLAUDE.exists() or os.environ.get("CIELR_SKIP_CLAUDE_TESTS") == "1":
        raise SystemExit(f"The Claude route has to run, with Claude Code at {CLAUDE}.")
    before = listed()
    program, places = shipped()
    # Quicker to build, and its functions have the names of the shipped ones. At a lower opt-level
    # rustc shares generic code between crates and names it after another crate.
    suite = Program(cargo("test", "--no-run", strip="none", lto="off", codegen_units="16", opt_level="2")[0])
    known = names(program, program.functions)
    ran = {play: called(program, play) for play in PLAYS}
    start = ran.pop("empty")
    plays = Counter(name for names in ran.values() for name in names)
    direct = {name for play, names in ran.items() if play != "claude" for name in names}
    groups = {
        "Every thread, from its start on.": [*dict.fromkeys(steady(start, before) + sorted(filter(WAITING.search, known)))],
        "Turns.": sorted(steady(dict.fromkeys(plays), before), key=lambda name: (name not in direct, -plays[name])),
    }
    small = {name for address, size in program.sizes.items() if size <= SMALL_BYTES for name in names(program, [address])}
    groups["What another processor runs in their place."] = sorted(name for name in known if PROCESSORS.search(name))
    features = {}
    for module, chosen in sorted(tests(suite).items()):
        ran, code = trace(suite, [suite.path, "--exact", *chosen], cwd=ROOT, log=FOLDER / f"{module}.log")
        if code:
            raise SystemExit(f"Tests of {module} failed: {FOLDER / module}.log")
        print(f"tests of {module}: {len(ran)} functions", flush=True)
        features[module] = names(suite, ran)
    often = Counter(name for ran in features.values() for name in ran)
    groups["Small functions of the tests."] = sorted(small & often.keys())
    groups["Tests of many modules."] = sorted(name for name, count in often.items() if count >= MANY)
    groups |= {TESTS.format(module).removeprefix("# "): sorted(ran) for module, ran in features.items()}
    placed, lines = set(), []
    for title, ran in groups.items():
        lines += [f"# {title}", *(name for name in ran if name in known and name not in placed)]
        placed.update(ran)
    used = dict.fromkeys(name for play in PLAYS for name in reads(program, places, play))
    lines += ["# Constants the sessions read.", *steady(used, before)]
    lines.insert(0, TOTAL.format(sum(not line.startswith("#") for line in lines)))
    ORDER.write_text("\n".join(lines) + "\n")
    program, places = shipped()
    lines[1:1] = [f"# {state}: {size} MiB of the binary in memory" for state, size in held(program).items()]
    ORDER.write_text("\n".join(lines) + "\n")
    report(program, places)


def held(program):
    """The MiB of the binary in memory in each state the sessions show. Not traced, because the
    breakpoints make the pages the process's own."""
    printed = [subprocess.run([sys.executable, "-B", HERE / "session.py", program.path, play], check=True, stdout=subprocess.PIPE, text=True).stdout
               for play in playable()]
    return sizes("".join(printed))


def sizes(text):
    return {state: float(size) for state, size in re.findall(r"^(?:# )?(.+): ([\d.]+) MiB of the binary in memory$", text, re.M)}


def report(program, places):
    """Prints how well the list fits the binary, and returns whether that is good enough."""
    names_of_all = {*listed()}
    constant = {name for name in names_of_all if name.startswith(".")}
    function = names_of_all - constant
    ran = [address for play in playable() for address in session(program, play)]
    good = True
    for all_of_them, bad, what, limit in [
        (function, function - names(program, program.functions), "listed functions are not in this binary", UNKNOWN_MAX),
        (ran, [address for address in ran if not names(program, [address]) & function], "functions the sessions ran are not listed", UNLISTED_MAX),
    ]:
        share = 100 * len(bad) / len(all_of_them)
        good &= share <= limit
        print(f"{len(bad)} of {len(all_of_them)} ({share:.1f}%, at most {limit}%) {what}.")
    print(f"{len(constant - {name for _, _, name in places})} of {len(constant)} listed constants are not in this binary.")
    new, now = sizes(ORDER.read_text()), held(program)
    limits = {state: new.get(state, 0) + GROWTH_MAX for state in now}
    # Chance adds memory to some plays, an old list to all.
    if any(now[state] > limits[state] for state in now):
        now = {state: min(size, now[state]) for state, size in held(program).items()}
    for state, size in now.items():
        print(f"{state}: {size:.2f} MiB of the binary in memory, {new.get(state, 0):.2f} with a new list (at most {GROWTH_MAX} more).")
    return good and all(now[state] <= limits[state] for state in now)


def check():
    lost = gaps()
    print(*(f"The list is not whole: {gap}." for gap in lost), sep="\n")
    if not report(*shipped()) or lost:
        raise SystemExit("The list does not fit. Write it again: agent-build python3 -B scripts/layout/layout.py record")


if __name__ == "__main__":
    commands = {"record": record, "check": check}
    if sys.argv[1:] not in [[name] for name in commands]:
        raise SystemExit(__doc__)
    commands[sys.argv[1]]()
