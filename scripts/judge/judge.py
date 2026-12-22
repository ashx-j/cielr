"""Decides whether a candidate commit of cielR is better than main. See scripts/judge.sh.

A candidate is kept when all of these hold:

1. It builds on this checkout's commit and leaves the judge itself alone.
2. fmt, clippy, the tests and the Windows build pass, and its release build has no fake endpoint.
3. Every scenario of run.py ends as scripted, and a new thread's system prompt and tools are
   main's. No number here says whether a model does as well with other ones.
4. The main number, PSS over time of every scenario together, falls by more than `min_gain`
   percent. That is the median over pairs of runs, main and candidate on the same seed.
5. No number is above its limit in reference.json. The limits stay where they are when main
   changes, so small losses cannot add up over many changes.
6. No budget of PLAN.md that main meets is missed. One that main misses too is a known miss,
   which rule 5 keeps from growing.

`--noise` sets `min_gain` and the limits. Everything it builds and records is in
~/.cache/cielr-judge.
"""

import json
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

# Each judging run measures this many pairs, and the noise run this many batches of them.
PAIRS, NOISE_BATCHES = 5, 4
# A limit is the reference plus this many standard deviations of a judging run's median, and at
# least this share of the reference. CPU and times also move with the machine's other work.
DEVIATIONS, SLACK, CPU_SLACK, TIME_SLACK = 4, 0.01, 0.05, 0.15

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


def measure(first, second, seed, pairs=PAIRS):
    """What measure.py found for 2 binaries. Rejects when the second one broke a scenario."""
    print(f"  measuring {pairs} pairs, seed {seed} ...", file=sys.stderr, flush=True)
    turn = ["agent-build"] if shutil.which("agent-build") else []
    done = run(*turn, sys.executable, HERE / "measure.py", first, second, pairs, seed,
               check=True, stdout=subprocess.PIPE)
    results = json.loads(done.stdout)
    if results[0]["failed"]:
        sys.exit(f"judge: no verdict, main itself fails: {results[0]['failed']}")
    if results[1]["failed"]:
        raise Reject(f"a scenario failed: {results[1]['failed']}")
    return results


def medians(result):
    """Each number of a binary as its median over the rounds, and of `slowest` the worst."""
    rounds = result["rounds"]
    numbers = {name: (max if name.startswith("slowest.") else median)(round[name] for round in rounds)
               for name, value in rounds[0].items() if not isinstance(value, str)}
    return {**numbers, **result["hold"]}


def gain(pair):
    """How much less memory over time the second binary of a pair of rounds used, in percent."""
    main, candidate = pair
    return (1 - candidate["memory"] / main["memory"]) * 100


def pairs_of(results):
    return list(zip(results[0]["rounds"], results[1]["rounds"]))


def decide(results, reference):
    """The reasons to reject, none for a keep, and the 2 binaries' numbers."""
    main, candidate = map(medians, results)
    reasons = []
    gained = median(map(gain, pairs_of(results)))
    if gained <= reference["min_gain"]:
        reasons.append(f"memory over time falls by {gained:.2f}%, and a keep needs more than {reference['min_gain']}%")
    if results[0]["rounds"][0]["short.front"] != results[1]["rounds"][0]["short.front"]:
        reasons.append("the system prompt or a tool definition changed, which no number here can judge")
    for name, limit in reference["limits"].items():
        if candidate[name] > limit:
            also = ". Main is above it too, so this machine may have changed since the noise run" * (main[name] > limit)
            reasons.append(f"{name} is {candidate[name]:.4g}, above its limit {limit:.4g} (main {main[name]:.4g}){also}")
    for label, name, budget in BUDGETS:
        if candidate[name] > budget >= main[name]:
            reasons.append(f"budget missed: {label} is {candidate[name]:.4g}, not {budget}")
    return reasons, gained, main, candidate


def print_budgets(main, candidate=None):
    print(f"\n  {'budget':46}{'limit':>7}{'main':>9}{'candidate' if candidate else '':>11}{'slowest':>9}")
    for label, name, budget in BUDGETS:
        shown = candidate or main
        known = "  known miss" if main[name] > budget else ""
        slowest = f"{shown[f'slowest.{name}']:9.2f}" if f"slowest.{name}" in shown else " " * 9
        mine = f"{candidate[name]:11.2f}" if candidate else " " * 11
        print(f"  {label:46}{budget:7}{main[name]:9.2f}{mine}{slowest}{known}")


def spread(rounds, pick):
    """The standard deviation of a judging run's median, from resampled rounds."""
    values, rng = [pick(round) for round in rounds], random.Random(0)
    return pstdev(median(rng.choices(values, k=PAIRS)) for _ in range(2000))


def noise(binary, commit):
    """Measures main against itself and writes reference.json."""
    batches = [measure(binary, binary, secrets.token_hex(4)) for _ in range(NOISE_BATCHES)]
    pairs = [pair for results in batches for pair in pairs_of(results)]
    rounds = [round for pair in pairs for round in pair]
    holds = [result["hold"] for results in batches for result in results]
    numbers = medians({"rounds": rounds, "hold": {name: median(hold[name] for hold in holds) for name in holds[0]}})
    limits, deviations = {}, {}
    for name, value in numbers.items():
        if name.startswith("slowest.") or name == "memory" or name.endswith(".idle_switches") and "60s" not in name:
            continue
        # A hold is measured once per judging run, so its own deviation counts.
        deviation = (pstdev(hold[name] for hold in holds) if name in holds[0]
                     else spread(rounds, lambda round: round[name]))
        slack = CPU_SLACK if name.endswith("cpu_ms") else TIME_SLACK if name.endswith("_ms") else SLACK
        limits[name] = round_up(value + max(DEVIATIONS * deviation, slack * value))
        deviations[name] = round(100 * deviation / value, 2) if value else 0
    deviations["memory"] = round(spread(pairs, gain), 3)
    reference = {
        "commit": commit, "date": f"{datetime.now(timezone.utc):%Y-%m-%d}", "pairs": len(pairs),
        "min_gain": max(0.5, round(DEVIATIONS * deviations["memory"], 2)),
        "limits": limits, "main": {name: round(value, 3) for name, value in numbers.items()},
        "deviation_percent": deviations,
    }
    REFERENCE.write_text(json.dumps(reference, indent=2) + "\n")
    record({"kind": "noise", "commit": commit, "batches": batches})
    print_budgets(numbers)
    print(f"\nMain against itself, {len(pairs)} pairs: median {median(map(gain, pairs)):.2f}%, "
          f"worst pair {max(map(gain, pairs), key=abs):.2f}%. A keep now needs {reference['min_gain']}%.")
    for results in batches:
        reasons, gained, *_ = decide(results, reference)
        print(f"  judging one batch: {'KEEP' if not reasons else 'reject'} at {gained:.2f}%")
        for reason in reasons[1:]:
            print(f"    - {reason}")


def round_up(value):
    """3 decimals, never below the value."""
    return round(value + 0.0005, 3) if value else 0


def record(document):
    path = CACHE / f"records/{datetime.now(timezone.utc):%Y%m%d-%H%M%S}-{document['commit'][:9]}.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, indent=1) + "\n")
    print(f"\nrecord: {path}")


def main_binary(commit):
    try:
        return Build("main", ROOT, commit).measured_binary()
    except Reject as reason:
        sys.exit(f"judge: no verdict, main itself fails: {reason}")


def judge(target, base):
    """Judges a checkout's HEAD or a ref of this repo. Returns whether to keep it."""
    checkout = Path(target).is_dir()
    source = Path(target).resolve() if checkout else ROOT
    commit = git("rev-parse", "HEAD" if checkout else f"{target}^{{commit}}", cwd=source)
    if checkout and git("status", "--porcelain", cwd=source):
        sys.exit("judge: no verdict, the candidate has uncommitted changes. Commit them first.")
    main = main_binary(base)
    candidate = Build("candidate", source, commit)
    document = {"kind": "judgement", "commit": commit, "main": base, "reasons": [], "notes": []}
    main_numbers = numbers = gained = None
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
        document["results"] = measure(main, candidate.measured_binary(), document["seed"])
        reference = json.loads(REFERENCE.read_text())
        document["reasons"], gained, main_numbers, numbers = decide(document["results"], reference)
    except Reject as reason:
        document["reasons"] = [str(reason)]
    keep = not document["reasons"]
    print(f"\n{'KEEP' if keep else 'REJECT'} {commit[:9]}, judged against main {base[:9]}")
    if gained is not None:
        print(f"  memory over time: {main_numbers['memory']:.1f} -> {numbers['memory']:.1f} MiB-seconds, "
              f"{gained:.2f}% less, needs {reference['min_gain']}%")
    for line in document["reasons"]:
        print(f"  - {line}")
    for line in document["notes"]:
        print(f"  look at this: {line}")
    if numbers:
        print_budgets(main_numbers, numbers)
    record({**document, "keep": keep, "gain_percent": gained})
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
    if target == "--noise":
        return noise(main_binary(base), base)
    if target == "--budgets":
        binary = main_binary(base)
        return print_budgets(medians(measure(binary, binary, secrets.token_hex(4))[0]))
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
