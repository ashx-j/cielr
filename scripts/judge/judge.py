"""Decides whether a candidate commit of cielR is better than main. See scripts/judge.sh.

A candidate is kept when all of these hold:

1. It builds on this checkout's commit and leaves the judge itself alone.
2. fmt, clippy, the tests and the Windows build pass, and its release build has no fake endpoint.
3. Every scenario of run.py ends as scripted, and a new thread's system prompt and tools are
   main's. No number here says whether a model does as well with other ones.
4. The main number, PSS over time of every scenario together, falls by more than `min_gain`
   percent against main. That is the median over rounds, all on the same seed within a round.
5. No other number grew more than its allowance in reference.json against the reference commit,
   which is measured in the same rounds. That commit stays the same while main changes, so small
   losses cannot add up over many changes, and a slow hour of the machine slows it as well.
6. No budget of PLAN.md that main meets is missed. One that main misses too is a known miss,
   which rule 5 keeps from growing.

`--noise` makes this commit the reference and sets `min_gain` and the allowances. Everything
the judge builds and records is in ~/.cache/cielr-judge.
"""

import fcntl
import json
import math
import os
import random
import re
import secrets
import shutil
import subprocess
import sys
import traceback
from datetime import datetime, timezone
from pathlib import Path
from statistics import median, pstdev

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
CACHE = Path.home() / ".cache/cielr-judge"
REFERENCE = HERE / "reference.json"
JUDGE_FILES = ["scripts/judge", "scripts/judge.sh", "scripts/check-endpoint.sh"]
LINUX, WINDOWS = "x86_64-unknown-linux-musl", "x86_64-pc-windows-gnu"

# Each judging run measures this many rounds, and the noise run this many batches of them.
ROUNDS, NOISE_BATCHES = 5, 4
# An allowance is this many standard deviations of what a judging run finds for a number when
# nothing changed, and at least this many percent.
DEVIATIONS, SLACK, CPU_SLACK, TIME_SLACK = 4, 1, 5, 15

# PLAN.md's "Budgets", by the number that reads each.
BUDGETS = [
    ("idle, new session, private MiB", "idle.60s.idle_private_mib", 3),
    ("idle, 150k thread loaded, private MiB", "resume.loaded_private_mib", 8),
    ("peak while it sends 1 request, private MiB", "resume.peak_private_mib", 16),
    ("60 s after that request, private MiB", "resume.60s.idle_private_mib", 10),
    ("context switches in 30 s idle, new session", "idle.60s.idle_switches", 0),
    ("context switches in 30 s idle, after a turn", "short.60s.idle_switches", 0),
    ("context switches in 30 s idle, 150k thread", "resume.60s.idle_switches", 0),
    ("initialize after spawn, ms", "initialize_ms", 20),
    ("model's text to ACP update, ms", "text_to_update_ms", 5),
    ("tool's end to next request, ms", "tool_to_request_ms", 5),
    ("resume of the 150k thread, ms", "resume_ms", 50),
    ("base system prompt, tokens", "short.prompt_tokens", 1500),
    ("system prompt and tools, tokens", "short.front_tokens", 4000),
]


class Reject(Exception):
    pass


def run(*command, cwd=ROOT, **options):
    return subprocess.run([*map(str, command)], cwd=cwd, text=True, **options)


def git(*arguments, cwd=ROOT):
    return run("git", *arguments, cwd=cwd, check=True, capture_output=True).stdout.strip()


def heavy(name, *command, cwd=ROOT, **options):
    """Runs a build or a test alone on the machine. Its output goes to a log file."""
    print(f"  {name} ...", file=sys.stderr, flush=True)
    log = CACHE / f"logs/{name.replace(' ', '-')}.log"
    log.parent.mkdir(parents=True, exist_ok=True)
    turn = ["agent-build"] if shutil.which("agent-build") else []
    with open(log, "w") as out:
        done = run(*turn, *command, cwd=cwd, stdout=out, stderr=subprocess.STDOUT, **options)
    if done.returncode:
        tail = "\n".join(log.read_text().splitlines()[-15:])
        raise Reject(f"{name} failed, see {log}:\n{tail}")
    return log.read_text()


class Build:
    """A commit in a clone of its own under ~/.cache, so no build touches a checkout in use."""

    def __init__(self, role, source, commit):
        self.role, self.folder, self.binary = role, CACHE / role, CACHE / f"bin/{role}"
        if not self.folder.exists():
            git("clone", "-q", "--no-checkout", source, self.folder)
        git("fetch", "-q", source, commit, cwd=self.folder)
        git("checkout", "-qf", "--detach", commit, cwd=self.folder)
        git("clean", "-fdxq", cwd=self.folder)
        self.env = {**os.environ, "CARGO_TARGET_DIR": str(CACHE / f"target-{role}"),
                    "CIELR_HOME": str(CACHE / "no-home"),
                    "PATH": f"{Path.home()}/.cargo/bin:{os.environ['PATH']}"}
        # It would replace scripts/rustc-wrapper and break the Windows build.
        self.env.pop("RUSTC_WRAPPER", None)

    def cargo(self, name, *arguments):
        return heavy(f"{self.role} {name}", "cargo", *arguments, cwd=self.folder, env=self.env)

    def measured_binary(self):
        """The Linux build Ciel ships, which reads the fake endpoint."""
        self.cargo("build", "build", "--release", "--locked", "--target", LINUX, "--features", "fake-endpoint")
        self.binary.parent.mkdir(exist_ok=True)
        shutil.copy(CACHE / f"target-{self.role}/{LINUX}/release/cielr", self.binary)
        return self.binary

    def gates(self):
        """Returns how many tests passed."""
        self.cargo("fmt", "fmt", "--check")
        self.cargo("clippy", "clippy", "--locked", "--all-targets", "--", "-D", "warnings")
        tests = self.cargo("tests", "test", "--locked")
        self.cargo("Windows build", "build", "--release", "--locked", "--target", WINDOWS)
        heavy(f"{self.role} endpoint check", ROOT / "scripts/check-endpoint.sh",
              CACHE / f"target-{self.role}/{WINDOWS}/release/cielr.exe")
        return sum(map(int, re.findall(r"(\d+) passed", tests)))


def measure(seed, main, *others):
    """What measure.py found for each binary. Rejects when the second one broke a scenario."""
    print(f"  measuring {ROUNDS} rounds, seed {seed} ...", file=sys.stderr, flush=True)
    turn = ["agent-build"] if shutil.which("agent-build") else []
    done = run(*turn, sys.executable, HERE / "measure.py", ROUNDS, seed, main, *others,
               check=True, stdout=subprocess.PIPE)
    results = json.loads(done.stdout)
    for name, result in zip(["main", "candidate", "the reference commit"], results):
        if result["failed"] and name != "candidate":
            sys.exit(f"judge: no verdict, {name} itself fails: {result['failed']}")
    if len(results) > 1 and results[1]["failed"]:
        raise Reject(f"a scenario failed: {results[1]['failed']}")
    return results


def medians(results):
    """Each number of a binary as its median over the rounds, and of `slowest` the worst."""
    rounds = [round for result in results for round in result["rounds"]]
    numbers = {name: (max if name.startswith("slowest.") else median)(round[name] for round in rounds)
               for name, value in rounds[0].items() if not isinstance(value, str)}
    return numbers | {name: median(result["hold"][name] for result in results) for name in results[0]["hold"]}


def growth(name, before, after):
    """By how many percent a number of `after` is above `before`'s: the median over the rounds.
    A number that was 0 has grown without bound once it is not."""
    pairs = ([(before["hold"][name], after["hold"][name])] if name in before["hold"]
             else [(a[name], b[name]) for a, b in zip(before["rounds"], after["rounds"])])
    return median((b / a - 1) * 100 if a else (math.inf if b else 0) for a, b in pairs)


def decide(results, reference):
    """The reasons to reject, none for a keep, and how much less memory the candidate used."""
    main, candidate, fixed = results
    now, then, start = medians([candidate]), medians([main]), medians([fixed])
    reasons = []
    gained = -growth("memory", main, candidate)
    if gained <= reference["min_gain"]:
        reasons.append(f"memory over time falls by {gained:.2f}%, and a keep needs more than {reference['min_gain']}%")
    if main["rounds"][0]["short.front"] != candidate["rounds"][0]["short.front"]:
        reasons.append("the system prompt or a tool definition changed, which no number here can judge")
    for name, allowed in reference["allowed_growth_percent"].items():
        grown = growth(name, fixed, candidate)
        if grown > allowed:
            reasons.append(f"{name} grew by {grown:.1f}%, and {allowed}% is allowed: {start[name]:.4g} at the "
                           f"reference commit, {then[name]:.4g} on main, {now[name]:.4g} here")
    for label, name, budget in BUDGETS:
        if now[name] > budget >= then[name]:
            reasons.append(f"budget missed: {label} is {now[name]:.4g}, not {budget}")
    return reasons, gained


def print_budgets(main, candidate=None):
    print(f"\n  {'budget':46}{'limit':>7}{'main':>9}{'candidate' if candidate else '':>11}{'slowest':>9}")
    for label, name, budget in BUDGETS:
        shown = candidate or main
        known = "  known miss" if main[name] > budget else ""
        slowest = f"{shown[f'slowest.{name}']:9.2f}" if f"slowest.{name}" in shown else " " * 9
        mine = f"{candidate[name]:11.2f}" if candidate else " " * 11
        print(f"  {label:46}{budget:7}{main[name]:9.2f}{mine}{slowest}{known}")


def spread(name, batches):
    """The standard deviation of what `growth` finds when nothing changed: over the batches for a
    number read once a batch, else over judging runs resampled from every round."""
    if name in batches[0][0]["hold"]:
        return pstdev(growth(name, *batch) for batch in batches)
    rng = random.Random(0)
    grown = [(b[name] / a[name] - 1) * 100 for before, after in batches
             for a, b in zip(before["rounds"], after["rounds"]) if a[name]] or [0]
    return pstdev(median(rng.choices(grown, k=ROUNDS)) for _ in range(2000))


def noise(binary, commit):
    """Measures main against itself and writes reference.json."""
    batches = [measure(secrets.token_hex(4), binary, binary) for _ in range(NOISE_BATCHES)]
    record({"kind": "noise", "commit": commit, "batches": batches})
    set_reference(commit, batches)


def set_reference(commit, batches):
    numbers = medians([result for batch in batches for result in batch])
    deviations = {name: spread(name, batches) for name in numbers if not name.startswith("slowest.")}
    allowed = {}
    for name, deviation in deviations.items():
        slack = CPU_SLACK if name.endswith("cpu_ms") else TIME_SLACK if name.endswith("_ms") else SLACK
        allowed[name] = round(max(slack, DEVIATIONS * deviation), 1)
    del allowed["memory"]
    reference = {
        "commit": commit, "date": f"{datetime.now(timezone.utc):%Y-%m-%d}", "rounds": ROUNDS * NOISE_BATCHES,
        "min_gain": round(max(0.5, DEVIATIONS * deviations["memory"]), 1), "allowed_growth_percent": allowed,
        "noise_percent": {name: round(value, 2) for name, value in deviations.items()},
        "numbers": {name: round(value, 3) for name, value in numbers.items()},
    }
    REFERENCE.write_text(json.dumps(reference, indent=2) + "\n")
    print_budgets(numbers)
    print(f"\nMain against itself, {ROUNDS} rounds at a time. A keep needs {reference['min_gain']}%.")
    for main, same in batches:
        reasons, gained = decide([main, same, main], reference)
        print(f"  {'reject' if reasons else 'KEEP'} at {gained:.2f}%", *reasons[1:], sep="\n    - ")


def record(document):
    path = CACHE / f"records/{datetime.now(timezone.utc):%Y%m%d-%H%M%S}-{document['commit'][:9]}.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, indent=1) + "\n")
    print(f"\nrecord: {path}")


def binary_of(role, commit):
    try:
        return Build(role, ROOT, commit).measured_binary()
    except Reject as reason:
        sys.exit(f"judge: no verdict, {role} itself fails: {reason}")


def judge(target, base):
    """Judges a checkout's HEAD or a ref of this repo. Returns whether to keep it."""
    checkout = Path(target).is_dir()
    source = Path(target).resolve() if checkout else ROOT
    commit = git("rev-parse", "HEAD" if checkout else f"{target}^{{commit}}", cwd=source)
    if checkout and git("status", "--porcelain", cwd=source):
        sys.exit("judge: no verdict, the candidate has uncommitted changes. Commit them first.")
    reference = json.loads(REFERENCE.read_text())
    if run("git", "cat-file", "-e", reference["commit"], stderr=subprocess.DEVNULL).returncode:
        git("fetch", "-q", "origin", reference["commit"])
    main, fixed = binary_of("main", base), binary_of("reference", reference["commit"])
    candidate = Build("candidate", source, commit)
    document = {"kind": "judgement", "commit": commit, "main": base, "reasons": [], "notes": []}
    results = gained = None
    try:
        if run("git", "merge-base", "--is-ancestor", base, commit, cwd=candidate.folder, stderr=subprocess.DEVNULL).returncode:
            raise Reject(f"it does not build on main's commit {base[:9]}. Rebase it first")
        if changed := git("diff", "--name-only", base, commit, "--", *JUDGE_FILES, cwd=candidate.folder):
            raise Reject(f"it changes the judge itself: {changed.replace(chr(10), ', ')}")
        document["tests"] = candidate.gates()
        for pattern, note in (r"#\[test\]", "tests"), ("fake-endpoint", "mentions of the fake-endpoint feature"):
            before, after = (count(pattern, at, candidate.folder) for at in (base, commit))
            if after < before or after > before and "fake" in pattern:
                document["notes"].append(f"{note}: {before} on main, {after} here")
        document["seed"] = secrets.token_hex(4)
        results = measure(document["seed"], main, candidate.measured_binary(), fixed)
        document["reasons"], gained = decide(results, reference)
    except Reject as reason:
        document["reasons"] = [str(reason)]
    keep = not document["reasons"]
    print(f"\n{'KEEP' if keep else 'REJECT'} {commit[:9]}, judged against main {base[:9]}")
    if results:
        before, after = medians(results[:1]), medians(results[1:2])
        print(f"  memory over time: {before['memory']:.1f} -> {after['memory']:.1f} MiB-seconds, "
              f"{gained:.2f}% saved, needs {reference['min_gain']}%")
    for line in document["reasons"]:
        print(f"  - {line}")
    for line in document["notes"]:
        print(f"  look at this: {line}")
    if results:
        print_budgets(before, after)
    record({**document, "keep": keep, "gain_percent": gained, "results": results})
    return keep


def count(pattern, commit, folder):
    found = run("git", "grep", "-cE", pattern, commit, "--", "src", cwd=folder, capture_output=True).stdout
    return sum(int(line.rsplit(":", 1)[1]) for line in found.splitlines())


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: scripts/judge.sh <candidate checkout or ref> | --budgets | --noise")
    target = sys.argv[1]
    if git("status", "--porcelain"):
        sys.exit("judge: no verdict, this checkout has uncommitted changes")
    base = git("rev-parse", "HEAD")
    # A second judge would build in the same clones, so it waits here. Freed when this one exits.
    CACHE.mkdir(parents=True, exist_ok=True)
    lock = open(CACHE / "lock", "w")
    fcntl.flock(lock, fcntl.LOCK_EX)
    if target == "--noise":
        return noise(binary_of("main", base), base)
    if target == "--budgets":
        return print_budgets(medians(measure(secrets.token_hex(4), binary_of("main", base))))
    if not any(run("git", "merge-base", "--is-ancestor", base, main, stderr=subprocess.DEVNULL).returncode == 0
               for main in ("origin/main", "main")):
        sys.exit(f"judge: no verdict, {base[:9]} is not on main. Run main's copy of this script")
    sys.exit(0 if judge(target, base) else 1)


if __name__ == "__main__":
    try:
        main()
    except SystemExit as stop:
        if not isinstance(stop.code, str):
            raise
        print(stop.code, file=sys.stderr)
        sys.exit(2)
    except Exception:
        # Exit code 1 means reject, and a judge that broke has no verdict.
        traceback.print_exc()
        sys.exit(2)
