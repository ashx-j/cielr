"""Builds and tests a commit in its own folder under ~/.cache/cielr-judge, inside the sandbox."""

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


class Commit:
    """A commit of the repo, checked out under a role: main, candidate or reference. Code of the
    commit can write only this role's folder. Git's own files and the binaries to measure lie outside it."""

    def __init__(self, role, commit):
        self.role, self.commit, self.folder = role, commit, CACHE / role
        self.tree, self.target = self.folder / "tree", self.folder / "target"
        for folder in self.tree, self.folder / "cargo", CACHE / "bin", CACHE / "git":
            folder.mkdir(parents=True, exist_ok=True)
        env = {**os.environ, "GIT_DIR": str(CACHE / f"git/{role}"), "GIT_WORK_TREE": str(self.tree)}
        if not Path(env["GIT_DIR"]).exists():
            git("init", "-q", cwd=self.tree, env=env)
        git("fetch", "-q", ROOT, commit, cwd=self.tree, env=env)
        git("checkout", "-qf", "--detach", commit, cwd=self.tree, env=env)
        git("clean", "-ffdxq", cwd=self.tree, env=env)

    def cargo(self, step, minutes, *arguments, network=False):
        """Runs cargo in the sandbox and returns what it printed."""
        print(f"  {self.role}: {step} ...", file=sys.stderr, flush=True)
        log = CACHE / f"logs/{self.role}-{step.replace(' ', '-')}.log"
        log.parent.mkdir(exist_ok=True)
        zig, claude = (HOME / ".local/bin/zig").resolve(), (HOME / ".local/bin/claude").resolve()
        # The Claude route's tests start the real program against a fake server of their own.
        claude_env = {"CIELR_CLAUDE_PATH": claude} if claude.exists() else {"CIELR_SKIP_CLAUDE_TESTS": 1}
        inside = sandbox(
            readable=[HOME / ".cargo/bin", HOME / ".rustup", zig.parent, *([claude] if claude.exists() else [])],
            writable={self.folder: INSIDE}, network=network,
            env={"PATH": f"{HOME}/.cargo/bin:/usr/bin:/bin", "RUSTUP_HOME": HOME / ".rustup", "ZIG": zig,
                 "CARGO_HOME": INSIDE / "cargo", "CARGO_TARGET_DIR": INSIDE / "target",
                 "ZIG_GLOBAL_CACHE_DIR": INSIDE / "zig", "CIELR_HOME": INSIDE / "no-home",
                 "CARGO_TERM_COLOR": "never", **claude_env, **({} if network else {"CARGO_NET_OFFLINE": "true"})})
        # The lock stays outside the sandbox.
        command = ["bash", "-c", f'exec {LOCK_FD}>&-; exec "$@"', "judge", *inside, "--chdir", INSIDE / "tree",
                   "cargo", *arguments]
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
        built = self.target / target / "release" / file
        # Or a commit that renames its binary would be judged by the last one's.
        built.unlink(missing_ok=True)
        self.cargo("fetch", 15, "fetch", "--locked", network=True)
        self.cargo(step, 30, "build", "--release", "--locked", "--target", target, *features)
        if not built.is_file():
            raise Reject(f"{self.role}: {step} left no {target}/release/{file}")
        kept = CACHE / "bin" / f"{self.role}-{step.replace(' ', '-')}"
        shutil.copy(built, kept)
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
        printed = self.cargo("tests", 20, "test", "--locked")
        return sum(map(int, re.findall(r"^test result: ok\. (\d+) passed", printed, re.M)))

    def lint(self):
        self.cargo("fmt", 5, "fmt", "--check")
        self.cargo("clippy", 20, "clippy", "--locked", "--all-targets", "--", "-D", "warnings")


def kept_binary(role, commit, key):
    """The measured binary of main or the reference commit, built once for its source."""
    kept = CACHE / f"bin/{role}-{key}"
    if not kept.exists():
        for old in kept.parent.glob(f"{role}-*"):
            old.unlink()
        shutil.move(Commit(role, commit).measured_binary(), kept)
    return kept
