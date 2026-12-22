"""What a candidate's diff alone says: whether it may be judged, and what a reviewer must read."""

import hashlib
import re
import subprocess
import tomllib
from collections import Counter

# The only file that may know a cargo feature. The judge measures a build with it.
FEATURE_FILE = "src/endpoints.rs"
# What decides how cielR is built, tested or judged.
BUILD_PATHS = [".cargo/", ".github/", "scripts/", "build.rs", "rust-toolchain"]
# What only tests hold and read, besides the modules `tests_of` finds.
TEST_PATHS = re.compile(r"^tests/|^reference/wire/|/testdata/")
# Ways to look smaller or faster without being it. Each new one is shown to the reviewer.
SUSPECT = re.compile(r"\bunsafe\b|prctl|madvise|memfd|mallopt|malloc_trim|/proc/|/dev/shm|127\.0\.0\.1|\"http:|"
                     r"process::exit|env::var|cfg\(not\(test\)\)|debug_assertions|sleep\(")


class Repo:
    def __init__(self, git):
        self.git = git

    def files(self, commit):
        """Each file's path and blob."""
        rows = (line.split(maxsplit=3) for line in self.git("ls-tree", "-r", commit).splitlines())
        return {path: blob for _, _, blob, path in rows}

    def text(self, commit, path):
        return self.git("show", f"{commit}:{path}") if path in self.files(commit) else ""


def source_key(repo, commit):
    """Names everything that reaches the binary or the tests, so not the judge and the documents."""
    rows = [f"{blob} {path}" for path, blob in repo.files(commit).items()
            if not path.startswith("scripts/judge") and not path.endswith(".md")]
    return hashlib.sha256("\n".join(rows).encode()).hexdigest()[:16]


def feature_changes(repo, base, commit):
    """Why the measured build may differ from the shipped one, which has no feature."""
    before, after = (tomllib.loads(repo.text(at, "Cargo.toml")).get("features") for at in (base, commit))
    if before != after:
        yield "it changes [features] in Cargo.toml"
    if repo.text(base, FEATURE_FILE) != repo.text(commit, FEATURE_FILE):
        yield f"it changes {FEATURE_FILE}, the code of the fake-endpoint build"
    for path in changed(repo, base, commit):
        found = re.search(r'\bfeature\s*=\s*"|CARGO_FEATURE|CIELR_TEST_RESPONSES', repo.text(commit, path)
                          if path.endswith(".rs") and path != FEATURE_FILE else "")
        if found:
            yield f"{path} depends on a cargo feature or the fake endpoint ({found[0]})"


def changed(repo, base, commit):
    before, after = repo.files(base), repo.files(commit)
    return sorted(path for path in before.keys() | after.keys() if before.get(path) != after.get(path))


def tests_of(repo, base):
    """Returns what tells by a file's path whether it holds only tests, or what tests read. A
    module is one when it is declared under `cfg(test)`."""
    declared = repo.git("grep", "-hA1", "cfg(.*test", base, "--", "src")
    names = {*re.findall(r"cfg\(.*\btest\b.*\n\s*(?:pub(?:\(\w+\))? )?mod (\w+);", declared)}
    return lambda path: bool(TEST_PATHS.search(path) or names & {part.removesuffix(".rs") for part in path.split("/")})


def for_review(repo, base, commit):
    """Changes that can make a gate or a number say something else than it did."""
    before, only_tests = repo.files(base), tests_of(repo, base)
    for path in changed(repo, base, commit):
        if path.startswith(tuple(BUILD_PATHS)):
            yield f"{path} changed, which decides how cielR is built, tested or judged"
        elif not path.endswith(".rs"):
            if only_tests(path) and path in before:
                yield f"{path} changed, which existing tests read"
        elif path in before:
            old, new = (test_code(repo.text(at, path), only_tests(path)) for at in (base, commit))
            for name, body in old[0].items():
                if new[0].get(name) != body:
                    yield f"{path}: the test code {name} changed" if name in new[0] else f"{path}: the test code {name} is gone"
            if gone := old[1] - new[1]:
                yield f"{path}: test code lost {next(iter(gone)).strip()!r}"
    sections = [{name: part for name, part in tomllib.loads(repo.text(at, "Cargo.toml")).items()
                 if name not in ("dependencies", "dev-dependencies", "target", "features")} for at in (base, commit)]
    for name in sorted(sections[0].keys() | sections[1].keys()):
        if sections[0].get(name) != sections[1].get(name):
            yield f"[{name}] in Cargo.toml changed"


def test_code(text, everything):
    """The functions of a file's test code by name, and a count of its other lines."""
    functions, others = {}, Counter()
    lines, start, end, inside = text.splitlines(), [], None, None
    for number, line in enumerate(lines):
        if inside is None and everything:
            inside = "never"
        if inside is None and "mod " in line and line.rstrip().endswith("{") and "cfg(" in lines[number - 1] \
                and "test" in lines[number - 1]:
            inside = re.match(r"\s*", line)[0] + "}"
        if inside is None:
            continue
        # rustfmt puts a function's closing brace under the start of its first line.
        if end is None and (found := re.match(r"(\s*)(?:pub(?:\(\w+\))? )?(?:const )?(?:async )?(?:unsafe )?fn (\w+)", line)):
            end = found[1] + "}"
            name, count = found[2], 2
            while name in functions:
                name, count = f"{found[2]}#{count}", count + 1
            functions[name], start = [*start, line], []
            if line.endswith("}") or line.endswith(";"):
                end = None
        elif end is not None:
            functions[name].append(line)
            if line == end:
                end = None
        elif re.match(r"\s*(#\[|///)", line):
            # Its attributes belong to the function: an #[ignore] switches a test off.
            start.append(line)
        else:
            others.update([*start, line] if line.strip() else start)
            start = []
        if line == inside:
            inside = None
    return functions, others


def for_the_reader(repo, base, commit):
    """Added lines outside tests that a reviewer should look at."""
    diff = repo.git("diff", "-U0", base, commit, "--", "src", "Cargo.toml", "Cargo.lock")
    path, only_tests = None, tests_of(repo, base)
    for line in diff.splitlines():
        if line.startswith("+++ "):
            path = line[6:]
            if path == "Cargo.lock":
                yield "Cargo.lock changed: a dependency's code is new here"
        elif line.startswith("+") and not only_tests(path) and (found := SUSPECT.search(line)):
            yield f"{path} adds {found[0]!r}: {line[1:].strip()[:100]}"
