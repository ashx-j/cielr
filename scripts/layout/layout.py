"""Keeps `order.txt`, the functions cielR runs, which `build.rs` has the linker put next to each other.

Usage, from the root of the repo:
  agent-build python3 -B scripts/layout/layout.py record   writes the list again, about 10 minutes
  agent-build python3 -B scripts/layout/layout.py check    says how well the list fits this code

Linux maps a file in pieces of 64 KiB around each page a program touches. With the functions in the
compiler's order an empty thread held 4.7 of the 7 MiB of code, of which it ran 0.6.

`record` traces the shipped binary in sessions with a fake model, and the test suite, which covers
the other routes, MCP servers, Auto mode, compaction, errors and the commands. A name leaves out
what changes without the function: the crate hashes, which `*` stands for, and LLVM's numbers. So a
list that is too old still builds, and costs memory only for the functions it does not know.
The functions of the sessions are in the order of their first call, because the ones that run
together are then close to each other. The others are in the order of their names.
"""

import json
import os
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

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
# Crates with 340 KiB of Unicode tables, of which a thread reads little.
UNICODE = ["regex_syntax", "idna"]
# What `check` allows, in percent. 30 pull requests later it was 21 and 7, and a thread held 0.5 MiB
# more than with a new list.
UNKNOWN_MAX, UNLISTED_MAX = 10, 3


def cargo(command, *arguments, folder=FOLDER, **profile):
    """Builds the release profile with these changes to it, and returns the path of the program."""
    profile = {f"CARGO_PROFILE_RELEASE_{name.upper()}": value for name, value in profile.items()}
    done = subprocess.run(
        [Path.home() / ".cargo/bin/cargo", command, "--bin", "cielr", "--release", "--locked", "--target", TARGET,
         "--target-dir", folder, "--message-format", "json-render-diagnostics", *arguments],
        cwd=ROOT, env={**os.environ, **profile}, stdout=subprocess.PIPE, text=True)
    if done.returncode:
        raise SystemExit(done.returncode)
    built = [json.loads(line) for line in done.stdout.splitlines()]
    return next(made["executable"] for made in built if made.get("executable") and made["profile"]["test"] == (command == "test"))


def shipped():
    """The shipped binary with its symbols. The profile stays as it is, because cargo hashes it into
    the names of all crates, and the compiler then makes slightly different code."""
    return Program(cargo("rustc", "--", "-C", "strip=none"))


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


def tables():
    """The sections of the Unicode tables. LLVM names a crate's constants after a hash of the crate's
    symbols, so only another version of the crate or the compiler changes them."""
    built = [max((FOLDER / TARGET / "release/deps").glob(f"lib{crate}-*.rlib"), key=os.path.getmtime) for crate in UNICODE]
    return [f".rodata..L{re.search(rb'anon[.][0-9a-f]{32}[.]', crate.read_bytes())[0].decode()}*" for crate in built]


def session(program, what):
    ran, code = trace(program, [sys.executable, "-B", HERE / "session.py", program.path, what], log=FOLDER / f"{what}.log")
    if code:
        raise SystemExit(f"The session `{what}` failed: {FOLDER / what}.log")
    return ran


def steady(program, ran, before):
    """The names in the order of their first call. Threads take turns in another order each time, so a
    name of the list before keeps its place, and a new one goes behind the one that ran before it."""
    ran = dict.fromkeys(name for address in ran for name in sorted(names(program, [address])))
    order, last = [name for name in before if name in ran], None
    listed = {*order}
    for name in ran:
        if name not in listed:
            order.insert(order.index(last) + 1 if last else 0, name)
        last = name
    return order


def tests(program):
    """The names of the tests by module. Those of the Claude route are a module of their own."""
    listed = subprocess.run([program.path, "--list", "--format", "terse"], cwd=ROOT, check=True, capture_output=True, text=True)
    modules = {}
    for line in listed.stdout.splitlines():
        name = line.removesuffix(": test")
        module = "claude" if "::claude::" in name else name.split("::")[0]
        modules.setdefault(module, []).append(name)
    return modules


def record():
    before = [line for line in ORDER.read_text().splitlines() if not line.startswith("#")]
    program = shipped()
    # Quicker to build, and its functions have the names of the shipped ones. At a lower opt-level
    # rustc shares generic code between crates and names it after another crate.
    suite = Program(cargo("test", "--no-run", folder=FOLDER / "suite", strip="none", lto="off", codegen_units="16", opt_level="2"))
    known = names(program, program.functions)
    groups = {
        "Every thread, from its start on.": steady(program, session(program, "open"), before),
        "Turns with tools and long threads.": steady(program, session(program, "turns"), before),
    }
    small = {name for address, size in program.sizes.items() if size <= SMALL_BYTES for name in names(program, [address])}
    groups["What another processor runs in their place."] = sorted(name for name in known if PROCESSORS.search(name))
    features = {}
    for module, chosen in sorted(tests(suite).items()):
        ran, code = trace(suite, [suite.path, "--exact", *chosen], cwd=ROOT, log=FOLDER / f"{module}.log")
        print(f"tests of {module}: {len(ran)} functions" + (f", and some failed: {FOLDER / module}.log" if code else ""), flush=True)
        features[module] = names(suite, ran)
    often = Counter(name for ran in features.values() for name in ran)
    groups["Small functions of the tests."] = sorted(small & often.keys())
    groups["Tests of many modules."] = sorted(name for name, count in often.items() if count >= MANY)
    groups |= {f"Tests of {module}." : sorted(ran) for module, ran in features.items()}
    placed, lines = set(), []
    for title, ran in groups.items():
        lines += [f"# {title}", *(name for name in ran if name in known and name not in placed)]
        placed.update(ran)
    lines += ["# Unicode tables, which go behind all other constants.", *tables()]
    ORDER.write_text("\n".join(lines) + "\n")
    report(program)


def report(program):
    """Prints how well the list fits the binary, and returns whether that is good enough."""
    listed = {line for line in ORDER.read_text().splitlines() if not line.startswith("#")}
    unknown = listed - names(program, program.functions) - {*tables()}
    ran = [address for what in ("open", "turns") for address in session(program, what)]
    unlisted = [address for address in ran if not names(program, [address]) & listed]
    shares = 100 * len(unknown) / len(listed), 100 * len(unlisted) / len(ran)
    print(f"{len(listed)} names are listed, {len(unknown)} of them ({shares[0]:.1f}%) are not in this binary.")
    print(f"{len(ran)} functions ran in the sessions, {len(unlisted)} of them ({shares[1]:.1f}%) are not listed.")
    # Not traced, because the breakpoints make the pages the process's own.
    for what in "open", "turns":
        subprocess.run([sys.executable, "-B", HERE / "session.py", program.path, what], check=True)
    return {*tables()} <= listed and shares[0] <= UNKNOWN_MAX and shares[1] <= UNLISTED_MAX


def check():
    if not report(shipped()):
        raise SystemExit("The list is too old. Write it again: agent-build python3 -B scripts/layout/layout.py record")


if __name__ == "__main__":
    commands = {"record": record, "check": check}
    if sys.argv[1:] not in [[name] for name in commands]:
        raise SystemExit(__doc__)
    commands[sys.argv[1]]()
