"""Keeps `order.txt`, the functions cielR runs and the constants it reads, which `build.rs` has the
linker put next to each other.

Usage, from the root of the repo:
  agent-build python3 -B scripts/layout/layout.py record   writes the list again, about 40 minutes, with valgrind
  agent-build python3 -B scripts/layout/layout.py check    says how well the list fits this code

Linux maps a file in pieces of 64 KiB around each page a program touches. With the functions in the
compiler's order an empty thread held 4.7 of the 7 MiB of code, of which it ran 0.6.

`record` traces the shipped binary in sessions of real use with a fake model, and the test suite,
which covers errors, the commands and what is rare. It needs valgrind, Claude Code and
user namespaces, and every test of the binary has to pass, because the list would miss what does not
run. A name leaves out what changes without the function: the crate hashes, which `*` stands for, and
LLVM's numbers. So a list that is too old still builds, and costs memory only for the names it lacks.
First comes what threads run before their first prompt, then what turns run. In both parts the simplest
session comes first, then what each longer one adds to it. So a thread holds little that only others run,
and one that does more holds pieces next to each other. Within that, functions are in the order of their
first call, because the ones that run together are then close to each other. The others are in the order
of their names.

Of 1.1 MiB of constants a turn reads 60 KiB. Most have no name in the code. The compiler names them
after a hash of their crate and a number, so another version, feature or profile of a dependency and
another compiler rename them. cielR's own unnamed ones get new names with every change and are not
listed. The others are in the order of the functions, the simplest session first.

The list starts with what a thread of the sessions held when it was new. That is what `check` goes by
for the constants. A processor without VAES runs another version of the encryption, so there each session
with a connection holds 0.06 MiB more than a list from a CI runner says, and `check` can fail where CI passes.
"""

import json
import os
import re
import shutil
import subprocess
import sys
from bisect import bisect, bisect_left
from collections import Counter
from fnmatch import filter as matching
from pathlib import Path
from statistics import median

from session import CLAUDE, PLAYS, STARTS, TOOLS
from tracer import Program, trace

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
ORDER = HERE / "order.txt"
TARGET = "x86_64-unknown-linux-musl"
# Apart from target/, because this binary keeps its symbols.
FOLDER = ROOT / "target/layout"
# A function that the tests of so many modules run belongs to no feature.
MANY = 4
# In such pieces Linux maps a file.
PIECE = 1 << 16
# Whether a small function runs often depends on timing, and 1 that runs among code that does not
# costs as much as a large one. So all small ones the tests run are next to each other.
SMALL_BYTES = 256
# Code that exists once for each kind of processor. The recording one runs only its own.
PROCESSORS = re.compile("4ring4aead|6memchr4arch6x86_64")
# Waiting for a lock or another thread. Whether a start does is chance, so it is with the start's code.
WAITING = re.compile(r"5cielr4heap.*_4Heap(4wait|4look|12wait_or_move)$|5futex.*contended$|5tokio7runtime4park|^__(timed)?wait(_cp)?$")
# tokio has a copy of these for each kind of task. Which thread lets go of a task last, and so runs them, is chance.
TASK = re.compile(r"5tokio7runtime4task3raw\d+([a-z_]+)(.*)")
LAST = {"dealloc", "drop_join_handle_slow"}
# What `check` allows, in percent: listed functions that are not in the binary, and functions the
# sessions ran that are not listed.
UNKNOWN_MAX, UNLISTED_MAX = 10, 3
# The sessions whose turns the list is sorted by. What a turn runs with any tool comes first, then the
# rest of a long thread, because many stay open after 1 turn. Then comes what each tool adds, so a thread
# holds little of the tools that it does not call, and then what longer work adds.
SIMPLE = ["answered", "resumed", *TOOLS, "returned", "everyday", "project", "claude"]
# How many MiB more a thread may hold than with a new list. It is 0.36 with all constants outdated.
GROWTH_MAX = 0.15
# How many plays that is measured in. The timing of its threads changes what a thread holds by up to 0.25.
TIMES = 7
# The first line of the list, and the titles of the groups that the sessions fill.
TOTAL = "# {} names."
START, TURNS = "# Every thread, from its start on.", "# Turns."
# `build.rs` puts ring's tables between these 2.
COMMON, READ = "# Constants every turn reads.", "# Constants the sessions read."
# How to see the linker's map, for an error that needs it.
MAP = f"cargo rustc --bin cielr --release --target {TARGET} -- -C link-arg=-Wl,--print-map -W linker-messages"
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


def traceable():
    """The shipped binary with its symbols, and where its constants are. The profile stays as it is,
    because cargo hashes it into the names of all crates, and the compiler then makes slightly
    different code."""
    path, linker = cargo("rustc", "--", "-C", "strip=none", "-C", "link-arg=-Wl,--print-map", "-W", "linker-messages")
    sections = re.findall(r":\((\.\S+)\)$", linker, re.M)
    for name in re.findall(r"\*\((\.(?:data|bss)\.[^ )]+)\)", (ROOT / "build.rs").read_text()):
        if sections and not matching(sections, name):
            raise SystemExit(f"build.rs moves the statics `{name}` out of a thread's way, and none has such a name now. Find the new name with `{MAP}`.")
    # `shipped` builds to the same path.
    program = Program(shutil.copy(path, FOLDER / "traceable"))
    return program, constants(program, linker)


def shipped(program):
    """The path of the binary as it ships. zig names its C library's functions differently when it
    strips, so this one can lack some of `program`'s listed code."""
    path, sizes = cargo("build")[0], []
    for binary in program.path, path:
        sections = subprocess.run(["readelf", "-SW", binary], check=True, capture_output=True, text=True).stdout
        sizes.append(int(re.search(r" \.text\.hot +\S+ +\S+ +\S+ +(\S+)", sections)[1], 16))
        if " .rodata.cold " not in sections:
            raise SystemExit(f"All of cielR's constants are among those of the C library, which every thread holds, because build.rs expects another name of cielR's object file. See it with `{MAP}`.")
    if sizes[0] != sizes[1]:
        raise SystemExit(f"The listed code has {sizes[0]} bytes, but {sizes[1]} in the shipped binary, where zig names its sections in another way than build.rs expects. See the names with `{MAP}`.")
    return path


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


def generic(name):
    """The name without the crate that has this copy of a generic function."""
    name = name.removesuffix(".*")
    crate = re.search(r"(?:B\*_|Cs\*_(\d+)(\w+))$", name)
    return name[:crate.start()] if crate and int(crate[1] or 0) == len(crate[2] or "") else name


def constants(program, linker):
    """The address, the size and the name of each constant in the linker's map, by address."""
    found = re.findall(r"^ *([0-9a-f]+) +[0-9a-f]+ +([0-9a-f]+) +\d+ .*:\((\.\S+)\)$", linker, re.M)
    # The unnamed constants of a crate share a hash. cielR's own is that of a text in its source.
    text = re.search(r'description: "(.+)"', (ROOT / "src/tools/registry.rs").read_text())[1]
    base = next(int(line.split()[2], 16) for line in program.readelf("-l") if line.split()[:1] == ["LOAD"])
    place = base + program.image.index(text.encode())
    own = next((re.search(r"\.Lanon\.[0-9a-f]+\.", section) for address, size, section in found if 0 <= place - int(address, 16) < int(size, 16)), None)
    if not own:
        raise SystemExit(f"The linker's map looks different now. See it with `{MAP}` and correct `constants` in {Path(__file__).relative_to(ROOT)}.")
    places = []
    for address, size, section in found:
        if (named := CONSTANT.fullmatch(section)) and own[0] not in section:
            kind, name = named.groups()
            if name.startswith("_R"):
                name = plain(name)
            elif name.startswith(".Lswitch"):
                name = ".Lswitch.table." + plain(re.sub(r"(\.\d+)*(\.rel)?$", "", name.removeprefix(".Lswitch.table."))) + "*"
            places.append((int(address, 16), int(size, 16), kind + name))
    return sorted(places)


def playable():
    """The sessions this machine can play. CI's has no Claude Code."""
    plays = [play for play in PLAYS if not play.startswith("claude") or CLAUDE.exists()]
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


def watched(program, what, awk):
    """The lines that awk makes of all that a session executes and reads, as Valgrind notes it."""
    slow, log = FOLDER / "reading", FOLDER / f"{what}.reads"
    log.unlink(missing_ok=True)
    slow.write_text(f"""#!/bin/bash
[ "$1" = acp ] || exec {program.path} "$@"
{{ {shutil.which("valgrind")} --tool=lackey --trace-mem=yes --log-fd=9 {program.path} "$@" 9>&1 >&8 |
  awk '{awk}' >> {log}; }} 8>&1
""")
    slow.chmod(0o755)
    subprocess.run([sys.executable, "-B", HERE / "session.py", slow, what], check=True, stdout=subprocess.DEVNULL)
    if not (lines := log.read_text().splitlines()):
        raise SystemExit(f"Valgrind saw nothing it looks for in the session `{what}`. See whether {slow.relative_to(ROOT)} still understands its lines.")
    return lines


def at_each_piece(program):
    """The names of the functions that run at each piece of a streamed answer, of 1 of its 3 kinds at
    least. cielR sleeps between 2 pieces, so they run in many of the times between 2 waits."""
    wait = next(address for address, symbols in program.functions.items() if "epoll_wait" in symbols)
    (FOLDER / "starts").write_text("".join(f"{address:08x}\n" for address in program.functions))
    lines = watched(program, "streamed", f"""
    BEGIN {{ while ((getline line < "{FOLDER / "starts"}") > 0) start[line] }}
    $1 == "I" && (at = substr($2, 1, index($2, ",") - 1)) in start {{
      if (at == "{wait:08x}") waits++
      if (seen[at] != waits) {{ seen[at] = waits; times[at]++ }}
    }}
    END {{ for (at in times) if (times[at] > waits / 5) print at }}""")
    return names(program, [int(line, 16) for line in lines])


def reads(program, places, what):
    """The names of the constants a session reads, in the order of their first read. Valgrind notes
    every access to memory for this, which takes some minutes."""
    start, end = (f"{address:08x}" for address in (places[0][0], places[-1][0] + places[-1][1]))
    lines = watched(program, what, f'/^ [LM] / && index($2, ",") == {len(start) + 1} && $2 >= "{start}" && $2 < "{end}" && !seen[$2]++ {{ print $2 }}')
    ran, starts = {}, [address for address, _, _ in places]
    for line in lines:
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


def let_go(ran, known):
    """What may let go of the tasks whose code ran."""
    tasks = {found[2] for name in ran if (found := TASK.search(name))}
    return sorted(name for name in known if (found := TASK.search(name)) and found[1] in LAST and found[2] in tasks)


def with_copies(ran, small):
    """The names, and behind each small one its copies in other crates. A change elsewhere can make the
    compiler use another copy, and a thread then holds 64 KiB for it if it is not here."""
    copies = {}
    for name in sorted(small):
        copies.setdefault(generic(name), []).append(name)
    return [copy for name in ran for copy in [name, *(copies[generic(name)] if name in small else [])]]


def tests(program):
    """The names of the tests by module. Those of the Claude route are a module of their own."""
    printed = subprocess.run([program.path, "--list", "--format", "terse"], cwd=ROOT, check=True, capture_output=True, text=True)
    modules = {}
    for line in printed.stdout.splitlines():
        name = line.removesuffix(": test")
        module = "claude" if "::claude::" in name else name.split("::")[0]
        modules.setdefault(module, []).append(name)
    return modules


def listed(*titles):
    """The names of the list, or those of these groups."""
    title, found = None, []
    for line in ORDER.read_text().splitlines():
        if line.startswith("#"):
            title = line
        elif not titles or title in titles:
            found.append(line)
    return found


def constant_groups(used, places, before):
    """The titles and the names of the constants that each session uses, those of the simplest first."""
    # Neighbours of a constant that fills whole pieces of 64 KiB gain nothing from it, and it pushes them apart.
    small = {name for _, size, name in places if size < PIECE}
    order = sorted(steady(dict.fromkeys(name for names in used.values() for name in names if name in small), before),
                   key=lambda name: [name not in used[play] for play in [*STARTS, "answered", "resumed", "returned", "everyday", "project", "claude"]])
    common = {name for play in [*STARTS, "answered"] for name in used[play]}
    return [COMMON, *(name for name in order if name in common), READ, *(name for name in order if name not in common)]


def record():
    if not shutil.which("valgrind"):
        raise SystemExit("Install valgrind first.")
    if not CLAUDE.exists() or os.environ.get("CIELR_SKIP_CLAUDE_TESTS") == "1":
        raise SystemExit(f"The Claude route has to run, with Claude Code at {CLAUDE}.")
    old, before = ORDER.read_text(), listed(START, TURNS, COMMON, READ)
    program, places = traceable()
    # Quicker to build, and its functions have the names of the shipped ones. At a lower opt-level
    # rustc shares generic code between crates and names it after another crate.
    suite = Program(cargo("test", "--no-run", strip="none", lto="off", codegen_units="16", opt_level="2")[0])
    known = names(program, program.functions)
    ran = {play: called(program, play) for play in [*PLAYS, *TOOLS]}
    # A random id of a new thread needs a zero in front or not, and that alone runs other code.
    for play in [*STARTS] * 2:
        ran[play] |= called(program, play)
    # The table that a `match` jumps with has the function's name. A session of another user may take the branch that reads it.
    tables = {play: {name: None for _, _, name in places if CONSTANT.fullmatch(name)[2] in ran[play]} for play in PLAYS}
    starts = [ran.pop(play) for play in STARTS]
    turns = [ran.pop(play) for play in SIMPLE]
    first, plays = dict.fromkeys(name for names in starts for name in names), Counter(name for names in [*turns, *ran.values()] for name in names)
    small = {name for address, size in program.sizes.items() if size <= SMALL_BYTES for name in names(program, [address])}
    # Next to each other these fill half the pages, and the processor finds fewer of them after its sleep.
    piece = at_each_piece(program)
    groups = {
        # Of what a new thread does not run, the part that its first answer runs is next to the turns.
        START: [*sorted(steady(first, before), key=lambda name: [*(name not in names for names in starts[:2]), name in turns[0], *(name not in names for names in starts[2:]), name in piece]), *sorted(filter(WAITING.search, known)), *let_go(first, known)],
        TURNS: [*sorted(steady(dict.fromkeys(plays), before), key=lambda name: (*(name not in names for names in turns), name not in piece, -plays[name])), *let_go(plays, known)],
    }
    groups |= {title: with_copies(ran, small) for title, ran in groups.items()}
    groups["# What another processor runs in their place."] = sorted(name for name in known if PROCESSORS.search(name))
    features = {}
    for module, chosen in sorted(tests(suite).items()):
        ran, code = trace(suite, [suite.path, "--exact", *chosen], cwd=ROOT, log=FOLDER / f"{module}.log")
        if code:
            raise SystemExit(f"Tests of {module} failed: {FOLDER / module}.log")
        print(f"tests of {module}: {len(ran)} functions", flush=True)
        features[module] = names(suite, ran)
    often = Counter(name for ran in features.values() for name in ran)
    groups["# Small functions of the tests."] = sorted(small & often.keys())
    groups["# Tests of many modules."] = sorted(name for name, count in often.items() if count >= MANY)
    groups |= {f"# Tests of {module}.": sorted(ran) for module, ran in features.items()}
    placed, lines = set(), []
    for title, ran in groups.items():
        lines += [title, *(name for name in dict.fromkeys(ran) if name in known and name not in placed)]
        placed.update(ran)
    lines += constant_groups({play: reads(program, places, play) | tables[play] for play in PLAYS}, places, before)
    lines.insert(0, TOTAL.format(sum(not line.startswith("#") for line in lines)))
    try:
        # The builds need the names, and the sizes need the builds.
        ORDER.write_text("\n".join(lines) + "\n")
        program, places = traceable()
        path = shipped(program)
        now = held(path)
        lines[1:1] = [f"# {state}: {size} MiB of the binary in memory" for state, size in now.items()]
        ORDER.write_text("\n".join(lines) + "\n")
        if not report(program, places, now):
            raise SystemExit("The new list does not fit its own binary.")
    except BaseException:
        ORDER.write_text(old)
        raise


def held(path):
    """The MiB of the binary in memory in each state the sessions show, the median of some plays. Not
    traced, because the breakpoints make the pages the process's own."""
    found = {}
    for play in playable():
        for _ in range(TIMES):
            played = subprocess.run([sys.executable, "-B", HERE / "session.py", path, play], check=True, stdout=subprocess.PIPE, text=True)
            if not (shown := sizes(played.stdout)):
                break
            for state, size in shown.items():
                found.setdefault(state, []).append(size)
    return {state: median(all_sizes) for state, all_sizes in found.items()}


def sizes(text):
    return {state: float(size) for state, size in re.findall(r"^(?:# )?(.+): ([\d.]+) MiB of the binary in memory$", text, re.M)}


def report(program, places, now):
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
    new = sizes(ORDER.read_text())
    if not new:
        print("The list has no sizes to compare with.")
        good = False
    for state in {**new, **now}:
        if state not in now and "Claude" in state and not CLAUDE.exists():
            continue
        if not (size := now.get(state)):
            print(f"{state}: no play measured it.")
            good = False
            continue
        good &= size <= new.get(state, 0) + GROWTH_MAX
        print(f"{state}: {size:.2f} MiB of the binary in memory, {new.get(state, 0):.2f} with a new list (at most {GROWTH_MAX} more).")
    return good


def check():
    first, whole = ORDER.read_text().partition("\n")[0], TOTAL.format(len(listed()))
    if first != whole:
        print(f"The list lost or got names since `record` wrote it: its first line is `{first}` in place of `{whole}`.")
    program, places = traceable()
    if not report(program, places, held(shipped(program))) or first != whole:
        raise SystemExit("The list does not fit. Write it again: agent-build python3 -B scripts/layout/layout.py record")


if __name__ == "__main__":
    commands = {"record": record, "check": check}
    if sys.argv[1:] not in [[name] for name in commands]:
        raise SystemExit(__doc__)
    commands[sys.argv[1]]()
