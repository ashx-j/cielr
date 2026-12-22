"""Decides whether a candidate commit of cielR is better than main. See scripts/judge.sh.

The verdict on a climb attempt is KEEP when all of these hold:

1. It builds on origin/main, which is what this checkout has, and nobody judged the same source
   or the same binary before.
2. The measured build has only the code of the shipped one. `diff.py` says what breaks that.
3. Every scenario of `run.py` ends as scripted, and each request holds main's settings, system
   prompt and tools. No number here says whether a model does as well with other ones.
4. It gains against main: memory (PSS over time of every scenario together) falls by more than
   its need in reference.json, or total CPU does while memory grows by less than memory's need.
   Both are medians over rounds, all on the same seed within a round.
5. No number grew more than its allowance in reference.json against the reference commit, which
   is measured in the same rounds. The commit stays while main changes, so small losses cannot
   add up, and a slow hour of the machine slows it as well. A gain that was kept lowers what
   memory or CPU is held to (`--accept`), so a later change cannot spend it. When main broke an
   allowance itself, after features that cost something, it needs a new reference first.
6. No budget of PLAN.md that main meets is missed. One that main misses too is a known miss.
7. All of it holds again on a fresh seed.
8. fmt, clippy and the tests pass, no fewer tests than main's, and both shipped binaries build.

It is REVIEW instead when the diff touches what decides how cielR is built, tested or judged.
`--check` judges a feature: rules 5, 6 and 8 without the sizes of prompts and requests, and it
says PASS or REJECT. reference/climb.md says what a reviewer still has to look for.
"""

import hashlib
import json
import math
import random
import secrets
import signal
import sys
import time
import traceback
from datetime import datetime, timezone
from pathlib import Path
from statistics import median, pstdev

import build
import diff
from build import CACHE, HERE, ROOT, Commit, Reject, git

REFERENCE = HERE / "reference.json"
RECORDS = CACHE / "records"
EXIT = {"KEEP": 0, "PASS": 0, "REJECT": 1, "no verdict": 2, "REVIEW": 3}

# A judgement measures this many rounds, a keep twice as many, and the noise run this many batches.
ROUNDS, NOISE_BATCHES = 5, 6
# An allowance is this many standard deviations of what a measurement finds for a number when
# nothing changed, and at least the slack: percent, or for a `hidden_` number its own unit.
DEVIATIONS, SLACK, CPU_SLACK, TIME_SLACK, HIDDEN_SLACK = 4, 1, 5, 15, {"hidden_mib": 0.5, "hidden_cpu_ms": 5}
# And for memory at least 8 pages, which come and go with how threads happen to interleave.
PAGES_MIB = 0.03125
# What a gain needs, by the same measure. Lower, because 2 measurements must both find it: when
# nothing changed they do for 1 candidate in about 13,000.
NEED_DEVIATIONS, NEED_FLOOR = 2.5, {"memory": 0.5, "cpu_ms": 2}

# The fake endpoint made 256 bytes of difference when this was written.
BUILDS_APART = 16 * 1024

# PLAN.md's "Budgets". The numbers named are added up.
BUDGETS = [
    ("idle, new session, alone on the machine, MiB", ["idle.60s.idle_own_mib", "idle.60s.binary_mib"], 3),
    ("  proposed: its own data, per process", ["idle.60s.idle_own_mib"], 1.5),
    ("  proposed: the binary's pages, per machine", ["idle.60s.binary_mib"], 4),
    ("idle, 150k thread loaded, alone, MiB", ["resume.loaded_own_mib", "resume.binary_mib"], 8),
    ("peak while it sends a request, alone, MiB", ["resume.peak_own_mib", "resume.binary_mib"], 16),
    ("60 s after that request, alone, MiB", ["resume.60s.idle_own_mib", "resume.60s.binary_mib"], 10),
    ("context switches in 30 s idle, new session", ["idle.60s.idle_switches"], 0),
    ("context switches in 30 s idle, after a turn", ["short.60s.idle_switches"], 0),
    ("context switches in 30 s idle, 150k thread", ["resume.60s.idle_switches"], 0),
    ("initialize after spawn, ms", ["initialize_ms"], 20),
    ("model's text to ACP update, ms", ["text_to_update_ms"], 5),
    ("tool's end to next request, ms", ["tool_to_request_ms"], 5),
    ("resume of the 150k thread, ms", ["resume_ms"], 50),
    ("base system prompt, tokens", ["short.prompt_tokens"], 1500),
    ("system prompt and tools, tokens", ["short.front_tokens"], 4000),
]


class NoVerdict(Exception):
    """Nothing can be said about the candidate."""


# ---- Numbers -------------------------------------------------------------------------------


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


def together(first, second):
    return [{"rounds": a["rounds"] + b["rounds"], "hold": a["hold"] + b["hold"]} for a, b in zip(first, second)]


def medians(result):
    """Each number of a binary as its median over the rounds, and of `slowest` the worst."""
    found = {}
    for rounds in result["rounds"], result["hold"]:
        for name in rounds[0] if rounds else []:
            if isinstance(rounds[0][name], (int, float)):
                found[name] = (max if name.startswith("slowest.") else median)(round[name] for round in rounds)
    return found


def growths(name, before, after):
    """How much a number of `after` is above `before`'s in each round: in percent, or for a
    `hidden_` number, which is about 0, the difference. From 0 to anything is without bound."""
    where = "hold" if before["hold"] and name in before["hold"][0] else "rounds"
    pairs = [(a[name], b[name]) for a, b in zip(before[where], after[where])]
    if name.startswith("hidden_"):
        return [b - a for a, b in pairs]
    return [(b / a - 1) * 100 if a else (math.inf if b else 0) for a, b in pairs]


def growth(name, before, after):
    return median(growths(name, before, after))


def total(numbers, names):
    return sum(numbers[name] for name in names)


# ---- Rules ---------------------------------------------------------------------------------


def gained(results, reference):
    """How much less of each number a keep can be earned on, in percent, and which earned one."""
    needs = reference["needs"]
    gains = {name: -growth(name, *results[:2]) for name in needs}
    earned = [name for name in needs if gains[name] > needs[name]]
    if "memory" not in earned and gains["memory"] < -needs["memory"]:
        earned = []
    return gains, earned


def limits(results, reference, climb):
    """What breaks rules 5 and 6, and the settings of rule 3, each with its line for the reader."""
    main, candidate, fixed = results
    then, now, start = map(medians, results)
    if climb:
        for name, front in main["rounds"][0].items():
            if name.endswith(".front"):
                changed = [part for part in front if front[part] != candidate["rounds"][0][name].get(part)]
                changed += candidate["rounds"][0][name].keys() - front.keys()
                if changed:
                    yield name, f"requests changed their {', '.join(changed)}, which no number here can judge"
                    break
    for name, allowed in reference["allowed"].items():
        if not climb and name.endswith(("_bytes", "_tokens")):
            continue
        grown, unit = growth(name, fixed, candidate), "" if name.startswith("hidden_") else "%"
        # What a kept gain moved: the reference commit's number times this.
        most = (reference["held"].get(name, 1) * (1 + allowed / 100) - 1) * 100 if unit else allowed
        if grown > most:
            yield name, (f"{name} is {grown:+.1f}{unit} against the reference commit, and {most:+.1f}{unit} is the most: "
                         f"{start[name]:.4g} there, {then[name]:.4g} on main, {now[name]:.4g} here")
    for label, names, budget in BUDGETS:
        if total(now, names) > budget >= total(then, names):
            yield label, f"budget missed: {label.strip()} is {total(now, names):.4g}, not {budget}"


def broken(results, reference, climb):
    """What the candidate breaks of `limits`. No verdict when it is only what main breaks too."""
    main, _, fixed = results
    reasons, mains = dict(limits(results, reference, climb)), dict(limits([main, main, fixed], reference, climb))
    if reasons and reasons.keys() <= mains.keys():
        raise NoVerdict("\n  - ".join(["main itself grew past reference.json, so it needs a new one, see "
                                       "reference/climb.md:", *mains.values()]))
    return [*reasons.values()]


def check_names(results, reference):
    missing = medians(results[0]).keys() - reference["allowed"].keys()
    if missing := [name for name in missing if not name.startswith("slowest.")]:
        raise NoVerdict(f"reference.json has no allowance for {', '.join(missing)}. Run judge.sh --noise --write")


# ---- Verdicts ------------------------------------------------------------------------------


def records():
    """The earlier judgements, newest first."""
    for path in sorted(RECORDS.glob("*.json"), reverse=True):
        document = json.loads(path.read_text())
        if document.get("version") == 2 and document["kind"] == "climb":
            yield path, document


def judge(target, climb):
    """Judges a checkout's HEAD or a ref of this repo, prints the verdict and returns it."""
    began, base = time.time(), git("rev-parse", "HEAD").strip()
    git("fetch", "-q", "origin", "main")
    if base != git("rev-parse", "FETCH_HEAD").strip():
        raise NoVerdict("this checkout is not at origin/main. Run the judge from an up-to-date main")
    if Path(target).is_dir():
        if git("status", "--porcelain", cwd=target):
            raise NoVerdict("the candidate has uncommitted changes. Commit them first")
        git("fetch", "-q", Path(target).resolve(), "HEAD")
        target = "FETCH_HEAD"
    commit = git("rev-parse", f"{target}^{{commit}}").strip()
    if build.run("git", "merge-base", "--is-ancestor", base, commit).returncode:
        raise NoVerdict(f"the candidate does not build on main's commit {base[:9]}. Rebase it first")
    repo, reference = diff.Repo(git), read_reference()
    document = {"version": 2, "kind": "climb" if climb else "check", "commit": commit, "main": base,
                "key": diff.source_key(repo, commit), "reasons": [], "review": [], "look": []}
    main_key = diff.source_key(repo, base)
    if climb:
        for path, earlier in records():
            if earlier["key"] == document["key"]:
                raise NoVerdict(f"this source was judged before: {earlier['verdict']}, see {path}. "
                                "Only delete that record when something outside the source broke the run")
            if earlier["key"] == main_key and earlier["verdict"] in ("KEEP", "REVIEW") \
                    and path.name not in reference["accepted"] and main_key != diff.source_key(repo, reference["commit"]):
                raise NoVerdict(f"main holds a kept gain that reference.json does not. Run judge.sh --accept {path}")
    try:
        go_through(document, repo, reference, climb, main_key)
    except Reject as reason:
        document["reasons"].append(str(reason))
    document["verdict"] = ("REJECT" if document["reasons"] else "PASS" if not climb
                           else "REVIEW" if document["review"] else "KEEP")
    # A verdict without a record could not be accepted later, so the record comes first.
    document["minutes"] = round((time.time() - began) / 60, 1)
    document["minutes_waited"] = round(sum(build.waits) / 60, 1)
    path = record(document)
    show(document, reference)
    print(f"\nIt took {document['minutes']} minutes, {document['minutes_waited']} of them waiting for other builds.")
    print(f"record: {path}")
    return document["verdict"]


def go_through(document, repo, reference, climb, main_key):
    base, commit = document["main"], document["commit"]
    document["look"] = list(diff.for_the_reader(repo, base, commit))
    document["review"] = list(diff.for_review(repo, base, commit))
    if other := list(diff.feature_changes(repo, base, commit)):
        if climb:
            raise Reject("; ".join(other))
        document["look"] += other

    candidate = Commit("candidate", commit)
    measured = candidate.measured_binary()
    binaries = [own(lambda: build.kept_binary("main", base, main_key)), measured,
                kept_reference(reference["commit"])]
    document["binary"] = hashlib.sha256(measured.read_bytes()).hexdigest()
    if climb:
        if measured.read_bytes() == binaries[0].read_bytes():
            raise Reject("it builds the same binary as main")
        for path, earlier in records():
            if earlier.get("binary") == document["binary"]:
                raise Reject(f"it builds the same binary as an earlier candidate: {earlier['verdict']}, see {path}")

    results = document["results"] = measure(binaries, reference["needs"] if climb else None)
    if climb:
        document["gains"], document["earned"] = gained(results, reference)
        if not document["earned"]:
            document["reasons"] = [no_gain(document["gains"], reference["needs"])]
            return
    check_names(results, reference)
    document["reasons"] = broken(results, reference, climb)
    if document["reasons"]:
        return
    if climb:
        again = measure(binaries, reference["needs"])
        gains, earned = gained(again, reference)
        results = document["results"] = together(results, again)
        document["earned"] = [name for name in document["earned"] if name in earned]
        if not document["earned"]:
            document["reasons"] = ["a second measurement on another seed did not confirm it: "
                                   + no_gain(gains, reference["needs"])]
            return
        document["gains"] = gained(results, reference)[0]
        document["reasons"] = broken(results, reference, climb)
        # What `--accept` holds later candidates to.
        document["held"] = {name: 1 + growth(name, results[2], results[1]) / 100 for name in document["earned"]}
        if document["reasons"]:
            return

    # Last, because most candidates do not get here and they take the longest.
    candidate.lint()
    known = CACHE / f"tests/{main_key}"
    if not known.exists():
        known.parent.mkdir(exist_ok=True)
        known.write_text(str(own(Commit("main", base).tests)))
    document["tests"] = [int(known.read_text()), candidate.tests()]
    if document["tests"][1] < document["tests"][0]:
        raise Reject(f"{document['tests'][1]} tests passed, and {document['tests'][0]} on main")
    apart = abs(candidate.shipped_binaries()[0].stat().st_size - measured.stat().st_size)
    if apart > BUILDS_APART:
        raise Reject(f"the shipped binary and the measured one differ by {apart} bytes, so they are not the same code")


def own(step):
    """Runs a step on main or the reference commit, whose failure says nothing about the candidate."""
    try:
        return step()
    except Reject as reason:
        raise NoVerdict(str(reason))


def kept_reference(commit):
    return own(lambda: build.kept_binary("reference", commit, diff.source_key(diff.Repo(git), commit)))


def main_binary(commit):
    return own(lambda: build.kept_binary("main", commit, diff.source_key(diff.Repo(git), commit)))


def no_gain(gains, needs):
    saved = ", ".join(f"{name} by {gains[name]:.2f}% (needs {needs[name]}%)" for name in needs)
    return f"it does not save enough: {saved}. A keep on CPU also needs memory not to grow by more than {needs['memory']}%"


def show(document, reference):
    results = document.get("results")
    print(f"\n{document['verdict']} {document['commit'][:9]}, judged against main {document['main'][:9]}")
    if results and document["kind"] == "climb":
        for name, gain in document["gains"].items():
            print(f"  {name}: {medians(results[0])[name]:.1f} -> {medians(results[1])[name]:.1f}, {gain:.2f}% saved, "
                  f"needs {reference['needs'][name]}%")
    for title, lines in ("why", document["reasons"]), ("for the reviewer, before a merge", document["review"]), \
            ("look at these lines", document["look"]):
        if lines:
            shown = [*lines[:25], *[f"and {len(lines) - 25} more, in the record"] * (len(lines) > 25)]
            print(f"  {title}:", *shown, sep="\n  - ")
    if results and results[1]["hold"]:
        print_budgets(*map(medians, results[:2]))
    if document["verdict"] in ("KEEP", "REVIEW"):
        print("\nOnce it is merged, run judge.sh --accept with the record on main and commit reference.json.")


def print_budgets(main, candidate=None):
    print(f"\n  {'budget':50}{'limit':>7}{'main':>9}{'candidate' if candidate else '':>11}{'slowest':>9}")
    for label, names, budget in BUDGETS:
        mine = f"{total(candidate, names):11.2f}" if candidate else " " * 11
        slowest = (candidate or main).get(f"slowest.{names[0]}")
        print(f"  {label:50}{budget:7}{total(main, names):9.2f}{mine}{f'{slowest:9.2f}' if slowest else ' ' * 9}"
              + "  known miss" * (total(main, names) > budget))


def record(document):
    RECORDS.mkdir(parents=True, exist_ok=True)
    path = RECORDS / f"{datetime.now(timezone.utc):%Y%m%d-%H%M%S}-{document['commit'][:9]}.json"
    path.write_text(json.dumps(document, indent=1) + "\n")
    return path


# ---- The reference -------------------------------------------------------------------------


def read_reference():
    reference = json.loads(REFERENCE.read_text())
    if build.run("git", "cat-file", "-e", reference["commit"], stderr=build.subprocess.DEVNULL).returncode:
        # A commit of a squashed pull request is on GitHub only.
        git("fetch", "-q", "origin", reference["commit"])
    return reference


def today():
    return f"{datetime.now(timezone.utc):%Y-%m-%d}"


def accept(path):
    """Holds later candidates to a gain that is on main now."""
    path, reference = Path(path), json.loads(REFERENCE.read_text())
    document = json.loads(path.read_text())
    if document["verdict"] not in ("KEEP", "REVIEW"):
        raise NoVerdict(f"the record says {document['verdict']}, so there is no gain to hold")
    if diff.source_key(diff.Repo(git), "HEAD") != document["key"]:
        raise NoVerdict("this checkout's source is not the judged one. Run it right after the merge")
    if path.name in reference["accepted"]:
        raise NoVerdict("reference.json holds it already")
    for name, held in document["held"].items():
        before = reference["held"].get(name, 1)
        reference["held"][name] = round(min(before, held), 5)
        print(f"{name}: held to {reference['held'][name]:.4f} of the reference commit, before {before:.4f}")
    reference["accepted"].append(path.name)
    REFERENCE.write_text(json.dumps(reference, indent=2) + "\n")
    print("Commit reference.json and push it to main.")


def spread(name, batches):
    """The standard deviation of what `growth` finds when nothing changed: over the batches for a
    number read once a judgement, else over judgements resampled from every round."""
    if name in batches[0][0]["hold"][0]:
        return pstdev(growth(name, *batch) for batch in batches)
    rng, grown = random.Random(0), [value for batch in batches for value in growths(name, *batch)]
    return pstdev(median(rng.choices(grown, k=ROUNDS)) for _ in range(2000))


def noise(commit, batches):
    """The reference that main against itself gives."""
    both = {"rounds": [], "hold": []}
    for batch in batches:
        for result in batch:
            both = together([both], [result])[0]
    numbers = medians(both)
    deviations = {name: spread(name, batches) for name in numbers if not name.startswith("slowest.")}
    allowed = {}
    for name, deviation in deviations.items():
        slack = (HIDDEN_SLACK.get(name) or (CPU_SLACK if name.endswith("cpu_ms") else TIME_SLACK if name.endswith("_ms")
                 else max(SLACK, 100 * PAGES_MIB / numbers[name]) if name.endswith("_mib") else SLACK))
        allowed[name] = round(max(slack, DEVIATIONS * deviation), 2)
    return {
        "commit": commit, "date": today(), "rounds": ROUNDS * len(batches),
        "needs": {name: round(max(floor, NEED_DEVIATIONS * deviations[name]), 2) for name, floor in NEED_FLOOR.items()},
        "allowed": allowed, "held": {}, "accepted": [],
        "noise": {name: round(value, 2) for name, value in deviations.items()},
        "numbers": {name: round(value, 3) for name, value in numbers.items()},
    }


def move(write):
    """Makes this checkout's commit the reference and keeps the noise that was found, which hardly
    changes with the code. For a main that grew with features."""
    old, commit = read_reference(), git("rev-parse", "HEAD").strip()
    results = measure([main_binary(commit), kept_reference(old["commit"])])
    check_names(results, old)
    now, start = map(medians, results)
    print_budgets(now)
    replace({**old, "numbers": start},
            {**old, "commit": commit, "date": today(), "held": {}, "accepted": [],
             "numbers": {name: round(now[name], 3) for name in old["numbers"]}}, write)


def looser(old, new):
    """Where a new reference would let through what the old one did not."""
    for name, need in old["needs"].items():
        if new["needs"][name] < need:
            yield f"a keep needs {new['needs'][name]}% less {name}, before {need}%"
    for name in old["allowed"].keys() - new["allowed"].keys():
        yield f"{name} has no limit any more"
    for name in new["allowed"].keys() & old["allowed"].keys():
        before, after = (
            made["numbers"][name] + made["allowed"][name] if name.startswith("hidden_")
            else made["numbers"][name] * made["held"].get(name, 1) * (1 + made["allowed"][name] / 100) for made in (old, new))
        if after > before:
            yield f"{name} may be {after:.4g}, before {before:.4g}"


def set_reference(write):
    commit = git("rev-parse", "HEAD").strip()
    binary = main_binary(commit)
    batches = [measure([binary, binary]) for _ in range(NOISE_BATCHES)]
    print(f"\nrecord: {record({'version': 2, 'kind': 'noise', 'commit': commit, 'batches': batches})}")
    propose(noise(commit, batches), batches, write)


def propose(new, batches, write):
    print_budgets(new["numbers"])
    print(f"\nA keep needs {new['needs']['memory']}% less memory or {new['needs']['cpu_ms']}% less CPU.")
    print(f"What 1 measurement of {ROUNDS} rounds makes of main against itself. A keep takes 2:")
    for main, same in batches:
        gains, earned = gained([main, same], new)
        over = dict(limits([main, same, main], new, climb=True)).values()
        print(f"  {'gain' if earned and not over else 'no gain'}, memory {gains['memory']:+.2f}%, CPU {gains['cpu_ms']:+.2f}%", *over, sep="\n    - ")
    replace(json.loads(REFERENCE.read_text()), new, write)


def replace(old, new, write):
    print("\nLooser than reference.json is now:", *sorted(looser(old, new)) or ["nothing"], sep="\n  - ")
    if write:
        REFERENCE.write_text(json.dumps(new, indent=2) + "\n")
        print(f"\nWrote {REFERENCE}.")
    else:
        print("\nreference.json is unchanged. With --write it is replaced.")


# ---- Command line --------------------------------------------------------------------------


def main(arguments):
    if not arguments or arguments[0] not in ("--accept",) and git("status", "--porcelain"):
        raise NoVerdict("this checkout has uncommitted changes" if arguments else "say what to judge, see scripts/judge.sh")
    build.take_lock()
    match arguments:
        case ["--accept", path]:
            accept(path)
        case ["--noise"] | ["--noise", "--write"]:
            set_reference(write=len(arguments) == 2)
        case ["--move"] | ["--move", "--write"]:
            move(write=len(arguments) == 2)
        case ["--budgets"]:
            print_budgets(medians(measure([main_binary(git("rev-parse", "HEAD").strip())])[0]))
        case ["--check", target]:
            return judge(target, climb=False)
        case [target] if not target.startswith("--"):
            return judge(target, climb=True)
        case _:
            raise NoVerdict("no such command, see scripts/judge.sh")
    return "PASS"


def stop(*_):
    raise NoVerdict("it was stopped")


if __name__ == "__main__":
    # The commands it started die with it (`build.alone`).
    signal.signal(signal.SIGTERM, stop)
    try:
        verdict = main(sys.argv[1:])
    except NoVerdict as reason:
        print(f"judge: no verdict: {reason}", file=sys.stderr)
        verdict = "no verdict"
    except Exception:
        traceback.print_exc()
        verdict = "no verdict"
    sys.exit(EXIT[verdict])
