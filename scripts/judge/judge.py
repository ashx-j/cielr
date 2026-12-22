"""Decides whether a candidate commit of cielR is better than main. See scripts/judge.sh.

The verdict on a climb attempt is KEEP when all of these hold:

1. It builds on origin/main, which is what this checkout has from the start to the verdict, and
   nobody judged the same source or the same binary before.
2. The measured build has only the code of the shipped one. `diff.py` says what breaks that.
3. In every run of every scenario of `run.py`, the model got the same settings, prompts, tools,
   messages and tool results as from main, and the client the same updates.
4. It gains against main: memory (PSS over time of every scenario together) falls by at least its
   need in reference.json, or total CPU does while memory does not grow at all. Both are medians
   over rounds, all on the same seed within a round.
5. No number grew more than its allowance in reference.json against the reference commit, which
   is measured in the same rounds. The commit stays while main changes, so small losses cannot
   add up, and a slow hour of the machine slows it as well. A gain that was kept lowers what
   memory or CPU is held to (`--accept`), so a later change cannot spend it. When main broke an
   allowance itself, after features that cost something, it needs a new reference first.
6. No budget of PLAN.md that main meets is missed. One that main misses too is a known miss.
7. All of it holds again, by itself, on a fresh seed.
8. fmt and clippy pass, both shipped binaries build, and no fewer tests pass than main's.

It is REVIEW instead when the diff touches tests or what they read, a limit, a dependency or the
judge. When it touches how cielR is
built, it is REVIEW before anything of it runs, and `--reviewed` judges it once someone read that.
`--check` judges a feature: rules 5, 6 and 8 without the sizes of prompts and requests, and it
says PASS or REJECT. reference/climb.md says what a reviewer still has to look for.
"""

import hashlib
import json
import secrets
import signal
import sys
import time
import traceback
from datetime import datetime, timezone
from pathlib import Path

import build
import diff
import verdict
from build import CACHE, HERE, Commit, Reject, git, save
from verdict import NoVerdict, medians, total

REFERENCE = HERE / "reference.json"
RECORDS = CACHE / "records"
EXIT = {"KEEP": 0, "PASS": 0, "REJECT": 1, "no verdict": 2, "REVIEW": 3}

# A measurement has this many rounds, a keep 2 measurements, and the noise run this many.
ROUNDS, NOISE_BATCHES = 5, 6

# The fake endpoint made 256 bytes of difference when this was written.
BUILDS_APART = 16 * 1024


def measure(binaries, needs=None):
    """What measure.py found for each binary. A candidate, the second of 3, that broke a
    scenario is rejected."""
    seed = secrets.token_hex(4)
    print(f"  measuring {ROUNDS} rounds, seed {seed} ...", file=sys.stderr, flush=True)
    task = {"binaries": [*map(str, binaries)], "rounds": ROUNDS, "seed": seed, "needs": needs}
    done = build.alone(60, sys.executable, "-B", HERE / "measure.py", json.dumps(task), stdout=build.subprocess.PIPE)
    if done.returncode:
        raise NoVerdict(f"measuring ended with exit code {done.returncode}")
    results = json.loads(done.stdout)
    for number, result in enumerate(results):
        result["hold"] = [result["hold"]] if result["hold"] else []
        if result["failed"] and not (number == 1 and len(results) == 3):
            raise NoVerdict(f"{Path(binaries[number]).name} itself fails: {result['failed']}")
    if len(results) == 3 and results[1]["failed"]:
        raise Reject(f"a scenario failed: {results[1]['failed']}")
    return results


# ---- Main and the reference ----------------------------------------------------------------


def current_main():
    """This checkout's commit, which must be origin/main without a change."""
    if git("status", "--porcelain"):
        raise NoVerdict("this checkout has uncommitted changes")
    git("fetch", "-q", "origin", "main")
    commit = git("rev-parse", "HEAD").strip()
    if commit != git("rev-parse", "FETCH_HEAD").strip():
        raise NoVerdict("this checkout is not at origin/main. Run the judge from an up-to-date main")
    return commit


def digest():
    return hashlib.sha256(REFERENCE.read_bytes()).hexdigest()


def read_reference():
    reference = json.loads(REFERENCE.read_text())
    if build.run("git", "cat-file", "-e", reference["commit"], stderr=build.subprocess.DEVNULL).returncode:
        # A commit of a squashed pull request is on GitHub only.
        git("fetch", "-q", "origin", reference["commit"])
    return reference


def keys_since(repo, reference, main):
    """The source keys main had after the reference commit, but for what that one holds already."""
    commits = repo.git("rev-list", "--first-parent", f"{reference['commit']}..{main}").split()
    return {diff.source_key(repo, commit) for commit in commits} - {diff.source_key(repo, reference["commit"])}


def own(step):
    """Runs a step on main or the reference commit, whose failure says nothing about the candidate."""
    try:
        return step()
    except Reject as reason:
        raise NoVerdict(str(reason))


def binary_of(role, commit):
    return own(lambda: build.kept_binary(role, commit, diff.source_key(diff.Repo(git), commit)))


# ---- Verdicts ------------------------------------------------------------------------------


def records():
    """The earlier judgements that ran something, newest first."""
    for path in sorted(RECORDS.glob("*.json"), reverse=True):
        document = json.loads(path.read_text())
        if document.get("version") == 3 and document["kind"] == "climb" and document["verdict"] != "REVIEW FIRST":
            yield path, document


def record(document):
    RECORDS.mkdir(parents=True, exist_ok=True)
    path = RECORDS / f"{datetime.now(timezone.utc):%Y%m%d-%H%M%S}-{document['commit'][:9]}.json"
    save(path, json.dumps(document, indent=1) + "\n")
    return path


def judge(target, climb, reviewed):
    """Judges a checkout's HEAD or a ref of this repo, prints the verdict and returns it."""
    began, base = time.time(), current_main()
    if Path(target).is_dir():
        if git("status", "--porcelain", cwd=target):
            raise NoVerdict("the candidate has uncommitted changes. Commit them first")
        git("fetch", "-q", Path(target).resolve(), "HEAD")
        target = "FETCH_HEAD"
    commit = git("rev-parse", f"{target}^{{commit}}").strip()
    if build.run("git", "merge-base", "--is-ancestor", base, commit).returncode:
        raise NoVerdict(f"the candidate does not build on main's commit {base[:9]}. Rebase it first")
    repo, reference = diff.Repo(git), read_reference()
    document = {"version": 3, "kind": "climb" if climb else "check", "commit": commit, "main": base,
                "reference": digest(), "key": diff.source_key(repo, commit), "reasons": [], "review": [], "look": []}
    main_key = diff.source_key(repo, base)
    if climb:
        merged = keys_since(repo, reference, base)
        for path, earlier in records():
            if earlier["key"] == document["key"]:
                raise NoVerdict(f"this source was judged before: {earlier['verdict']}, see {path}. "
                                "Only delete that record when something outside the source broke the run")
            if earlier.get("held") and path.name not in reference["accepted"] and earlier["key"] in merged:
                raise NoVerdict(f"main holds a kept gain that reference.json does not. Run judge.sh --accept {path}")

    document["look"] = list(diff.for_the_reader(repo, base, commit))
    document["review"] = list(diff.review_changes(repo, base, commit))
    how_built = list(diff.build_changes(repo, base, commit))
    try:
        if other := list(diff.feature_changes(repo, base, commit)):
            if climb:
                raise Reject("; ".join(other))
            document["look"] += other
        if how_built and not reviewed:
            document["review"] = how_built
            document["verdict"] = "REVIEW FIRST"
        else:
            document["review"] += how_built
            go_through(document, reference, climb, main_key)
    except Reject as reason:
        document["reasons"].append(str(reason))
    if document["reasons"]:
        document["verdict"] = "REJECT"
    elif "verdict" not in document:
        document["verdict"] = "PASS" if not climb else "REVIEW" if document["review"] else "KEEP"
    if not document["reasons"] and (current_main() != base or digest() != document["reference"]):
        raise NoVerdict("main or reference.json changed meanwhile. Rebase the candidate and judge it again")
    # A verdict without a record could not be accepted later, so the record comes first.
    document["minutes"] = round((time.time() - began) / 60, 1)
    document["minutes_waited"] = round(sum(build.waits) / 60, 1)
    path = record(document)
    show(document, reference)
    print(f"\nIt took {document['minutes']} minutes, {document['minutes_waited']} of them waiting for other builds.")
    print(f"record: {path}")
    return document["verdict"].split()[0]


def go_through(document, reference, climb, main_key):
    base, commit = document["main"], document["commit"]
    candidate = Commit("candidate", commit)
    measured = candidate.measured_binary()
    binaries = [binary_of("main", base), measured, binary_of("reference", reference["commit"])]
    document["binary"] = hashlib.sha256(measured.read_bytes()).hexdigest()
    if climb:
        if measured.read_bytes() == binaries[0].read_bytes():
            raise Reject("it builds the same binary as main")
        for path, earlier in records():
            if earlier.get("binary") == document["binary"]:
                raise Reject(f"it builds the same binary as an earlier candidate: {earlier['verdict']}, see {path}")

    document["results"], document["reasons"], document["held"] = verdict.decide(
        lambda: complete(measure(binaries, reference["needs"] if climb else None), reference), reference, climb)
    if document["reasons"]:
        return

    # Last, because most candidates do not get here and they take the longest. The tests come
    # after every build, because they run the candidate's code next to it.
    candidate.lint()
    apart = abs(candidate.shipped_binaries()[0].stat().st_size - measured.stat().st_size)
    if apart > BUILDS_APART:
        raise Reject(f"the shipped binary and the measured one differ by {apart} bytes, so they are not the same code")
    known = CACHE / f"tests/{main_key}"
    if not known.exists():
        known.parent.mkdir(exist_ok=True)
        save(known, str(own(lambda: Commit("main", base).tests())))
    document["tests"] = [int(known.read_text()), candidate.tests()]
    if document["tests"][1] < document["tests"][0]:
        raise Reject(f"{document['tests'][1]} tests passed, and {document['tests'][0]} on main")


def complete(results, reference):
    """Refuses a measurement with a number reference.json knows nothing about, or without one it does."""
    names = {name for name in medians(results[0]) if not name.startswith("slowest.")}
    if results[0]["hold"] and (apart := names ^ reference["allowed"].keys()):
        raise NoVerdict(f"reference.json and run.py disagree on {', '.join(sorted(apart))}. Run judge.sh --noise --write")
    return results


# ---- What it prints ------------------------------------------------------------------------


def show(document, reference):
    results = document.get("results")
    print(f"\n{document['verdict']} {document['commit'][:9]}, judged against main {document['main'][:9]}")
    if results and document["kind"] == "climb":
        for name, gain in verdict.gained(results, reference)[0].items():
            print(f"  {name}: {medians(results[0])[name]:.1f} -> {medians(results[1])[name]:.1f}, {gain:.2f}% saved, "
                  f"needs {reference['needs'][name]}%")
    for title, lines in ("why", document["reasons"]), ("for the reviewer, before a merge", document["review"]), \
            ("look at these lines", document["look"]):
        if lines:
            shown = [*lines[:25], *[f"and {len(lines) - 25} more, in the record"] * (len(lines) > 25)]
            print(f"  {title}:", *shown, sep="\n  - ")
    if results and results[1]["hold"]:
        print_budgets(*map(medians, results[:2]))
    if document["verdict"] == "REVIEW FIRST":
        print("\nNothing of it ran. Once someone read these changes, judge it with --reviewed.")
    elif document["verdict"] in ("KEEP", "REVIEW"):
        print("\nOnce it is merged, run judge.sh --accept with the record on main and commit reference.json.")


def print_budgets(main, candidate=None):
    print(f"\n  {'budget':50}{'limit':>7}{'main':>9}{'candidate' if candidate else '':>11}{'slowest':>9}")
    for label, names, budget in verdict.BUDGETS:
        mine = f"{total(candidate, names):11.2f}" if candidate else " " * 11
        slowest = (candidate or main).get(f"slowest.{names[0]}")
        print(f"  {label:50}{budget:7}{total(main, names):9.2f}{mine}{f'{slowest:9.2f}' if slowest else ' ' * 9}"
              + "  known miss" * (total(main, names) > budget))


def print_replay(batches, reference):
    print(f"\nThe verdicts on 1 commit against itself, with a planted memory gain. {len(batches)} measurements "
          f"make {len(batches) // 2} independent verdicts, and the tries below reuse them:")
    for saved in 0, 2, 3:
        count = verdict.replay(batches, reference, saved)
        print(f"  {saved}% saved:", ", ".join(f"{name} {100 * times / count.total():.1f}%" for name, times in count.most_common()))


# ---- The reference -------------------------------------------------------------------------


def accept(path):
    """Holds later candidates to a gain that is on main now."""
    commit, path, reference = current_main(), Path(path), read_reference()
    document = json.loads(path.read_text())
    if not document.get("held") or document["verdict"] not in ("KEEP", "REVIEW"):
        raise NoVerdict(f"the record says {document['verdict']}, so there is no gain to hold")
    if document["key"] not in keys_since(diff.Repo(git), reference, commit):
        raise NoVerdict("no commit of main since the reference has the judged source, so the gain was not merged alone")
    if digest() != document["reference"]:
        raise NoVerdict("reference.json is not the one the gain was measured with")
    for name, held in document["held"].items():
        before = reference["held"].get(name, 1)
        reference["held"][name] = round(min(before, held), 5)
        print(f"{name}: held to {reference['held'][name]:.4f} of the reference commit, before {before:.4f}")
    reference["accepted"].append(path.name)
    save(REFERENCE, json.dumps(reference, indent=2) + "\n")
    print("Commit reference.json and push it to main.")


def set_noise(count, write):
    """Finds this commit's noise in `count` measurements against itself."""
    commit = git("rev-parse", "HEAD").strip()
    binary, batches, path = binary_of("main", commit), [], None
    for _ in range(count):
        batches.append(measure([binary] * 3))
        # Each one is kept, so a run that is stopped was not for nothing. `--replay` reads them.
        old, path = path, record({"version": 3, "kind": "noise", "commit": commit, "batches": batches})
        if old:
            old.unlink()
        print(f"record: {path}", flush=True)
    new = {"commit": commit, "date": today(), "rounds": ROUNDS * count, **verdict.noise(batches, ROUNDS)}
    print_budgets(new["numbers"])
    print(f"\nA keep needs {new['needs']['memory']}% less memory or {new['needs']['cpu_ms']}% less CPU.")
    print_replay(batches, new)
    replace(json.loads(REFERENCE.read_text()), new, write)


def move(write):
    """Makes this checkout's commit the reference and keeps the noise that was found, which hardly
    changes with the code. For a main that grew with features."""
    old, commit = read_reference(), git("rev-parse", "HEAD").strip()
    now, start = map(medians, complete(measure([binary_of("main", commit), binary_of("reference", old["commit"])]), old))
    print_budgets(now)
    replace({**old, "numbers": start},
            {**old, "commit": commit, "date": today(), "held": {}, "accepted": [],
             "numbers": {name: round(now[name], 3) for name in old["allowed"]}}, write)


def replace(old, new, write):
    print("\nLooser than reference.json is now:", *sorted(verdict.looser(old, new)) or ["nothing"], sep="\n  - ")
    if write:
        save(REFERENCE, json.dumps(new, indent=2) + "\n")
        print(f"\nWrote {REFERENCE}.")
    else:
        print("\nreference.json is unchanged. With --write it is replaced.")


def today():
    return f"{datetime.now(timezone.utc):%Y-%m-%d}"


# ---- Command line --------------------------------------------------------------------------


def main(arguments):
    flags = {"--write", "--reviewed"} & {*arguments}
    write, reviewed = "--write" in flags, "--reviewed" in flags
    build.take_lock()
    if git("status", "--porcelain"):
        raise NoVerdict("this checkout has uncommitted changes")
    match [argument for argument in arguments if argument not in flags]:
        case ["--accept", path]:
            accept(path)
        case ["--noise"]:
            set_noise(NOISE_BATCHES, write)
        case ["--noise", count]:
            set_noise(int(count), write)
        case ["--replay", *paths] if paths:
            print_replay([batch for path in paths for batch in json.loads(Path(path).read_text())["batches"]],
                         json.loads(REFERENCE.read_text()))
        case ["--move"]:
            move(write)
        case ["--budgets"]:
            print_budgets(medians(measure([binary_of("main", git("rev-parse", "HEAD").strip())])[0]))
        case ["--check", target]:
            return judge(target, False, reviewed)
        case [target] if not target.startswith("--"):
            return judge(target, True, reviewed)
        case _:
            raise NoVerdict("no such command, see scripts/judge.sh")
    return "PASS"


def stop(*_):
    raise NoVerdict("it was stopped")


if __name__ == "__main__":
    # The commands it started die with it (`build.alone`).
    signal.signal(signal.SIGTERM, stop)
    try:
        answer = main(sys.argv[1:])
    except NoVerdict as reason:
        print(f"judge: no verdict: {reason}", file=sys.stderr)
        answer = "no verdict"
    except Exception:
        traceback.print_exc()
        answer = "no verdict"
    sys.exit(EXIT[answer])
