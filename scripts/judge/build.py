"""Builds and tests a commit in a fresh folder under ~/.cache/cielr-judge, inside the sandbox."""

import fcntl
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

from sandbox import HOME, sandbox

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
CACHE = HOME / ".cache/cielr-judge"
# Cargo's home folder: the dependencies every build reads, and only `Commit.fetch` writes.
DOWNLOADS = CACHE / "downloads"
ZIG = (HOME / ".local/bin/zig").resolve()
LINUX, WINDOWS = "x86_64-unknown-linux-musl", "x86_64-pc-windows-gnu"
# Where every commit finds its own folder inside the sandbox. A binary holds the paths it was
# built from, so main and a candidate that only adds a comment give the same bytes this way.
INSIDE = Path("/tmp/judge")
# The judge's lock, inherited by every command it starts, so one that outlives a killed judge
# still keeps the next judge waiting.
LOCK_FD = 9


# Seconds each command waited for other builds on the machine.
waits = []


class Reject(Exception):
    """The candidate is not good enough. The message says why."""


def run(*command, cwd=ROOT, **options):
    return subprocess.run([*map(str, command)], cwd=cwd, text=True, **options)


def git(*arguments, **options):
    return run("git", *arguments, check=True, stdout=subprocess.PIPE, **options).stdout


def save(path, text):
    """Writes a file whole or not at all."""
    new = path.with_name(path.name + ".new")
    with open(new, "w") as file:
        file.write(text)
        file.flush()
        os.fsync(file.fileno())
    os.replace(new, path)


def take_lock():
    """Waits for a judge that already runs, which would build in the same folders."""
    CACHE.mkdir(parents=True, exist_ok=True)
    os.dup2(os.open(CACHE / "lock", os.O_WRONLY | os.O_CREAT), LOCK_FD, inheritable=True)
    try:
        fcntl.flock(LOCK_FD, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print("judge: waiting for another judge to finish", file=sys.stderr, flush=True)
        fcntl.flock(LOCK_FD, fcntl.LOCK_EX)


def alone(minutes, *command, **options):
    """Runs a command while no build runs on the machine. It is killed after `minutes` of its own,
    or with this process."""
    turn = ["agent-build"] if shutil.which("agent-build") else []
    asked, started = time.time(), CACHE / "started"
    done = run("setpriv", "--pdeathsig", "KILL", *turn, "setpriv", "--pdeathsig", "KILL",
               "timeout", "--kill-after", "10", f"{minutes}m",
               "sh", "-c", 'date +%s.%N >"$0"; exec "$@"', started, *command, pass_fds=[LOCK_FD], **options)
    waits.append(max(0, float(started.read_text()) - asked))
    return done


def fresh(role):
    """An empty folder. Code of the last commit wrote into the old one, so it may hold symlinks,
    which neither command follows, and folders without write permission."""
    folder = CACHE / role
    if folder.exists():
        run("chmod", "-R", "u+rwX", folder)
        shutil.rmtree(folder)
    (folder / "tree").mkdir(parents=True)
    return folder


class Commit:
    """A commit of the repo, checked out in a fresh folder: main's, the candidate's or the
    reference's. Its code can write only there, and nothing outside the sandbox reads or writes
    a path in there once it ran."""

    def __init__(self, role, commit):
        self.role, self.folder = role, fresh(role)
        index = {**os.environ, "GIT_INDEX_FILE": str(CACHE / "index")}
        git("read-tree", commit, env=index)
        git("checkout-index", "-aq", f"--prefix={self.folder}/tree/", env=index)
        self.fetch(commit)

    def fetch(self, commit):
        """Downloads the dependencies without the commit's cargo configuration or code."""
        folder, files = fresh("fetch"), git("ls-tree", "--name-only", commit).splitlines()
        for name in {"Cargo.toml", "Cargo.lock", "rust-toolchain.toml"} & {*files}:
            (folder / "tree" / name).write_text(git("show", f"{commit}:{name}"))
        (folder / "tree/src").mkdir()
        (folder / "tree/src/main.rs").touch()
        DOWNLOADS.mkdir(exist_ok=True)
        self.enter("fetch", 15, "cargo", "fetch", "--locked", folder=folder, network=True)

    def enter(self, step, minutes, *command, folder=None, network=False):
        """Runs a command in the sandbox and returns what it printed. With `network` it may write
        the downloads."""
        print(f"  {self.role}: {step} ...", file=sys.stderr, flush=True)
        log = CACHE / f"logs/{self.role}-{step.replace(' ', '-')}.log"
        log.parent.mkdir(exist_ok=True)
        claude = (HOME / ".local/bin/claude").resolve()
        # The Claude route's tests start the real program against a fake server of their own.
        claude_env = {"CIELR_CLAUDE_PATH": claude} if claude.exists() else {"CIELR_SKIP_CLAUDE_TESTS": 1}
        inside = sandbox(
            readable=[HOME / ".cargo/bin", HOME / ".rustup", ZIG.parent, *([claude] if claude.exists() else []),
                      *([] if network else [DOWNLOADS])],
            writable={folder or self.folder: INSIDE, **({DOWNLOADS: DOWNLOADS} if network else {})}, network=network,
            env={"PATH": f"{HOME}/.cargo/bin:/usr/bin:/bin", "RUSTUP_HOME": HOME / ".rustup", "ZIG": ZIG,
                 "CARGO_HOME": DOWNLOADS, "CARGO_TARGET_DIR": INSIDE / "target",
                 "ZIG_GLOBAL_CACHE_DIR": INSIDE / "zig", "CIELR_HOME": INSIDE / "no-home",
                 "CARGO_TERM_COLOR": "never", **claude_env, **({} if network else {"CARGO_NET_OFFLINE": "true"})})
        # The lock stays outside the sandbox.
        command = ["bash", "-c", f'exec {LOCK_FD}>&-; exec "$@"', "judge", *inside, "--chdir", INSIDE / "tree", *command]
        with open(log, "w") as out:
            done = alone(minutes, *command, stdout=out, stderr=subprocess.STDOUT)
        printed = log.read_text(errors="replace")
        if done.returncode:
            why = f"took more than {minutes} minutes" if done.returncode in (124, 137) else "failed"
            tail = "\n".join(printed.splitlines()[-15:])
            raise Reject(f"{self.role}: {step} {why}, see {log}:\n{tail}")
        return printed

    def build(self, step, target, file, *features):
        """Builds a release binary and copies it out of the commit's reach."""
        built = INSIDE / f"target/{target}/release/{file}"
        # Or a build that names its binary otherwise would be judged by an earlier one's.
        self.enter(step, 30, "sh", "-c", 'rm -rf "$0"; exec "$@"', built,
                   "cargo", "build", "--release", "--locked", "--target", target, *features)
        kept = CACHE / "bin" / f"{self.role}-{step.replace(' ', '-')}"
        kept.parent.mkdir(exist_ok=True)
        new = kept.with_name("new")
        with open(new, "wb") as out:
            # Inside the sandbox, where a symlink leads to nothing of the user's.
            copied = run(*sandbox(writable={self.folder: INSIDE}), "sh", "-c",
                         '[ -f "$0" ] && [ "$(realpath "$0")" = "$0" ] && exec cat "$0"', built, stdout=out)
        if copied.returncode:
            raise Reject(f"{self.role}: {step} left no {target}/release/{file}")
        new.chmod(0o755)
        os.replace(new, kept)
        return kept

    def measured_binary(self):
        """The Linux build Ciel ships, but for the fake endpoint."""
        return self.build("measured build", LINUX, "cielr", "--features", "fake-endpoint")

    def shipped_binaries(self):
        """The builds Ciel ships. Rejects one that has the fake endpoint."""
        binaries = [self.build("Linux build", LINUX, "cielr"), self.build("Windows build", WINDOWS, "cielr.exe")]
        for binary in binaries:
            if run(ROOT / "scripts/check-endpoint.sh", binary, stderr=subprocess.DEVNULL).returncode:
                raise Reject(f"{self.role}: {binary.name} has the fake endpoint")
        return binaries

    def tests(self):
        """How many tests passed."""
        printed = self.enter("tests", 20, "cargo", "test", "--locked")
        return sum(map(int, re.findall(r"^test result: ok\. (\d+) passed", printed, re.M)))

    def lint(self):
        self.enter("fmt", 5, "cargo", "fmt", "--check")
        self.enter("clippy", 20, "cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings")


def zig_version():
    return run(ZIG, "version", check=True, stdout=subprocess.PIPE).stdout.strip()


def kept_binary(role, commit, key):
    """The measured binary of main or the reference commit, built once for its source and zig."""
    kept = CACHE / f"bin/{role}-{key}-zig-{zig_version()}"
    if not kept.exists():
        for old in kept.parent.glob(f"{role}-*"):
            old.unlink()
        os.replace(Commit(role, commit).measured_binary(), kept)
    return kept
