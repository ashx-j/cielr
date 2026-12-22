"""What a candidate's diff alone says: whether it may be judged, and what a reviewer must read."""

import hashlib
import re
import subprocess
import tomllib

# The only file that may know a cargo feature. The judge measures a build with it.
FEATURE_FILE = "src/endpoints.rs"
LIMITS_FILE = "src/limits.rs"
# The judge's own files. Main's judge main's and the candidate, so a candidate's never run.
JUDGE = "scripts/judge"
# What cargo and the build run or read besides the source.
BUILD = re.compile(r"^(\.cargo/|scripts/|build\.rs$|rust-toolchain|Cargo\.toml$)")
# What only tests hold and read, besides the modules `tests_of` finds.
TEST_PATHS = re.compile(r"^tests/|/testdata/")
TEST_CFG = re.compile(r"\bcfg(_attr)?!?\(.*\btest\b")
# Ways to look smaller or faster without being it. Each new one is shown to the reviewer.
SUSPECT = re.compile(r"\bunsafe\b|prctl|madvise|memfd|mallopt|malloc_trim|/proc/|/dev/shm|127\.0\.0\.1|\"http:|"
                     r"process::exit|env::var|env!|target_env|cgroup|provider_url|of_build|api_url|cfg\(not\(test\)\)|debug_assertions|sleep\(")


class Repo:
    def __init__(self, git):
        self.git = git

    def files(self, commit):
        """Each file's path, and its mode and blob."""
        rows = (line.split("\t", 1) for line in self.git("ls-tree", "-r", commit).splitlines())
        return {path: entry for entry, path in rows}

    def text(self, commit, path):
        return self.git("show", f"{commit}:{path}") if path in self.files(commit) else ""


def source_key(repo, commit):
    """Names everything of a commit but the judge's reference, which changes after each kept gain."""
    rows = [f"{entry} {path}" for path, entry in repo.files(commit).items() if path != f"{JUDGE}/reference.json"]
    return hashlib.sha256("\n".join(rows).encode()).hexdigest()[:16]


def changed(repo, base, commit):
    before, after = repo.files(base), repo.files(commit)
    return sorted(path for path in before.keys() | after.keys() if before.get(path) != after.get(path))


def feature_changes(repo, base, commit):
    """Why the measured build may differ from the shipped one, which has no feature."""
    before, after = (tomllib.loads(repo.text(at, "Cargo.toml")).get("features") for at in (base, commit))
    if before != after:
        yield "it changes [features] in Cargo.toml"
    for path in changed(repo, base, commit):
        if path == FEATURE_FILE:
            yield f"it changes {FEATURE_FILE}, the code of the fake-endpoint build"
        elif path.endswith(".rs") and (found := re.search(r'\bfeature\s*=\s*"|CARGO_FEATURE|CIELR_TEST_RESPONSES',
                                                          repo.text(commit, path))):
            yield f"{path} depends on a cargo feature or the fake endpoint ({found[0]})"


def build_changes(repo, base, commit):
    """Changes that a reviewer must read before anything of the candidate runs."""
    for path in changed(repo, base, commit):
        if path == "Cargo.toml":
            before, after = (tomllib.loads(repo.text(at, path)) for at in (base, commit))
            for name in sorted(before.keys() | after.keys()):
                if name not in ("dependencies", "features") and before.get(name) != after.get(name):
                    yield f"[{name}] in Cargo.toml changed"
        elif BUILD.search(path) and not path.startswith(f"{JUDGE}/"):
            yield f"{path} changed, which decides how cielR is built"


def review_changes(repo, base, commit):
    """Changes that can make a gate say something else than it did, or that no number shows."""
    only_tests = tests_of(repo, base)
    for path in changed(repo, base, commit):
        if only_tests(path):
            yield f"{path} holds tests or what they read"
        elif path == LIMITS_FILE:
            yield f"{path} changed, and no scenario reaches most limits"
        elif path == "Cargo.toml":
            before, after = (tomllib.loads(repo.text(at, path)).get("dependencies") for at in (base, commit))
            if before != after:
                yield "[dependencies] in Cargo.toml changed"
        elif path == "Cargo.lock":
            yield f"{path} changed, so a dependency's code is new here"
        elif path.endswith(".rs"):
            before, after = (test_code(repo.text(at, path)) for at in (base, commit))
            if before != after:
                yield f"{path} changed code that depends on cfg(test)"
        elif path.startswith(f"{JUDGE}/"):
            yield f"{path} changed, which judges later candidates"
        elif not path.startswith("src/") and not BUILD.search(path):
            yield f"{path} is outside src, where checks and tests read files too"


def tests_of(repo, base):
    """Returns what tells by a file's path whether it holds only tests, or what tests read. A
    module is one when it is declared under `cfg(test)`."""
    declared = repo.git("grep", "-hA1", "cfg(.*test", base, "--", "src")
    names = {*re.findall(r"cfg\(.*\btest\b.*\n\s*(?:pub(?:\(\w+\))? )?mod (\w+);", declared)}
    return lambda path: bool(TEST_PATHS.search(path) or names & {part.removesuffix(".rs") for part in path.split("/")})


def test_code(text):
    """Every line with a `cfg` on `test` and the item it stands before, which rustfmt ends with a
    line of the same indent. From a module on, everything counts."""
    lines, found = text.splitlines(), []
    for start, line in enumerate(lines):
        if not TEST_CFG.search(line) or "cfg_attr" in line:
            found += [line] if TEST_CFG.search(line) else []
            continue
        indent = re.match(r"\s*", line)[0]
        for end, last in enumerate(lines[start:], start):
            if re.match(rf"{indent}(pub(\(\w+\))? )?mod \w+ {{", last):
                return found + lines[start:]
            if re.match(rf"{indent}(?!//|#)\S.*[;,}}]$|{indent}}}", last):
                break
        found += lines[start:end + 1]
    return found


def for_the_reader(repo, base, commit):
    """Added lines outside tests that a reviewer should look at."""
    diff = repo.git("diff", "-U0", base, commit, "--", "src")
    path, only_tests = None, tests_of(repo, base)
    for line in diff.splitlines():
        if line.startswith("+++ "):
            path = line[6:]
        elif line.startswith("+") and not only_tests(path) and (found := SUSPECT.search(line)):
            yield f"{path} adds {found[0]!r}: {line[1:].strip()[:100]}"
