"""The arithmetic of a verdict: measurements in, reasons out. It runs nothing and reads nothing.

A measurement is what `measure.py` found for main, the candidate and the reference commit, in this
order: for each its `rounds`, and its `hold`, the numbers after 60 s idle. `reference` is what
reference.json holds. The rules are in judge.py's docstring.
"""

import copy
import math
import random
from collections import Counter
from itertools import permutations
from statistics import median, pstdev

# An allowance is this many standard deviations of what a measurement finds for a number when
# nothing changed, and at least the slack: percent, or for a `hidden_` number its own unit.
DEVIATIONS, SLACK, CPU_SLACK, HIDDEN_SLACK = 4, 1, 5, {"hidden_mib": 0.05, "hidden_cpu_ms": 5}
# And for memory at least 8 pages, which come and go with how threads happen to interleave.
PAGES_MIB = 0.03125
# How much worse a time may get, in percent, whatever its noise.
TIME_LIMIT = 25
# What a gain needs, by the same measure. Lower, because 2 measurements must both find it.
NEED_DEVIATIONS, NEED_FLOOR = 2.5, {"memory": 0.5, "cpu_ms": 2}

# PLAN.md's "Budgets". The numbers named are added up.
BUDGETS = [
    ("idle, new session, alone on the machine, MiB", ["idle.60s.idle_own_mib", "idle.60s.binary_mib"], 3),
    ("  proposed: its own data, per process", ["idle.60s.idle_own_mib"], 1.5),
    ("  proposed: the binary's pages, per machine", ["idle.60s.binary_mib"], 4),
    ("idle, 150k thread loaded, alone, MiB", ["resume.loaded_own_mib", "resume.binary_mib"], 8),
    ("peak while it sends a request, alone, MiB", ["resume.request_peak_own_mib", "resume.binary_mib"], 16),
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


def is_time(name):
    return name.endswith("_ms") and not name.endswith("cpu_ms") and not name.startswith("slowest.")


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


def deviation(values, rounds):
    """The standard deviation of the median of `rounds` values drawn from these."""
    rng = random.Random(0)
    return pstdev(median(rng.choices(values, k=rounds)) for _ in range(1000))


def total(numbers, names):
    return sum(numbers[name] for name in names)


# ---- Rules ---------------------------------------------------------------------------------


def gained(results, reference):
    """How much less of each number a keep can be earned on, in percent, and which earned one."""
    gains = {name: -growth(name, *results[:2]) for name in reference["needs"]}
    return gains, [name for name, need in reference["needs"].items() if gains[name] >= need]


def no_gain(gains, reference):
    saved = ", ".join(f"{name} by {gains[name]:.2f}% (needs {need}%)" for name, need in reference["needs"].items())
    return f"it does not save enough: {saved}"


def differences(main, candidate):
    """What the model or the client got in any run that is not what main's same run gave them."""
    parts = set()
    for ours, theirs in zip(main["rounds"], candidate["rounds"]):
        for name in ours:
            if name.endswith(".front"):
                for one, other in zip(ours[name], theirs[name], strict=True):
                    parts |= {part for part in one.keys() | other.keys() if one.get(part) != other.get(part)}
    return sorted(parts)


def most_growth(reference, name):
    """How much a number may be above the reference commit's. A kept gain moved the level, and
    then only the noise of finding a gain comes on top."""
    if name in reference["held"]:
        return (reference["held"][name] * (1 + reference["needs"][name] / 100) - 1) * 100
    return reference["allowed"][name]


def limits(results, reference, climb):
    """What breaks rules 3, 5 and 6 for the numbers, each with its line for the reader."""
    main, candidate, fixed = results
    then, now, start = map(medians, results)
    if climb and (parts := differences(main, candidate)):
        yield "front", f"the model or the client got something else than from main: {', '.join(parts)}"
    for name in reference["allowed"]:
        if not climb and name.endswith(("_bytes", "_tokens")):
            continue
        grown, unit = growth(name, fixed, candidate), "" if name.startswith("hidden_") else "%"
        most = most_growth(reference, name)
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


def unsure(results, reference):
    """The times whose noise in this measurement is larger than what they may grow."""
    for name in filter(is_time, reference["allowed"]):
        grown = growths(name, results[2], results[1])
        error = NEED_DEVIATIONS * deviation(grown, len(grown))
        if error > TIME_LIMIT:
            yield f"{name} (±{error:.0f}%)"


def one(measure, reference, climb):
    """A measurement and why it rejects the candidate. It has twice the rounds when a time needs them."""
    results = measure()
    for last in False, True:
        if climb:
            gains, earned = gained(results, reference)
            if not earned:
                return results, [no_gain(gains, reference)]
        if not (names := [*unsure(results, reference)]):
            return results, broken(results, reference, climb)
        if last:
            raise NoVerdict(f"the machine is too busy to say whether these times grew by {TIME_LIMIT}%: {', '.join(names)}")
        extra = measure()
        if climb and not extra[0]["hold"]:
            # It stopped early, because no gain could come of it. Its few rounds would count too little.
            return together(results, extra), [no_gain(gained(extra, reference)[0], reference)]
        results = together(results, extra)


def decide(measure, reference, climb):
    """The results, the reasons to reject, and what a kept gain holds later candidates to."""
    first, reasons = one(measure, reference, climb)
    if reasons or not climb:
        return first, reasons, {}
    again, reasons = one(measure, reference, climb)
    results = together(first, again)
    if reasons:
        return results, [f"on a second seed: {reason}" for reason in reasons], {}
    earned = [name for name in gained(first, reference)[1] if name in gained(again, reference)[1]]
    if not earned:
        return results, ["the 2 measurements found different gains"], {}
    if "memory" not in earned and (grown := growth("memory", *results[:2])) > 0:
        return results, [f"it saves CPU, but memory grew by {grown:.2f}%"], {}
    return results, [], {name: 1 + growth(name, results[2], results[1]) / 100 for name in earned}


# ---- The reference -------------------------------------------------------------------------


def spread(name, batches, rounds):
    """The standard deviation of what `growth` finds when nothing changed: over the batches for a
    number read once a judgement, else over judgements resampled from every round."""
    pairs = [(batch[a], batch[b]) for batch in batches for a, b in [(0, 1), (0, 2)][:len(batch) - 1]]
    if name in batches[0][0]["hold"][0]:
        return pstdev(growth(name, *pair) for pair in pairs)
    return deviation([value for pair in pairs for value in growths(name, *pair)], rounds)


def noise(batches, rounds):
    """What the numbers of 1 commit say about needs, allowances and noise."""
    both = {"rounds": [], "hold": []}
    for batch in batches:
        for result in batch:
            both = together([both], [result])[0]
    numbers = medians(both)
    deviations = {name: spread(name, batches, rounds) for name in numbers if not name.startswith("slowest.")}
    allowed = {}
    for name, deviation in deviations.items():
        slack = (HIDDEN_SLACK.get(name) or (CPU_SLACK if name.endswith("cpu_ms") else
                 max(SLACK, 100 * PAGES_MIB / numbers[name]) if name.endswith("_mib") else SLACK))
        allowed[name] = TIME_LIMIT if is_time(name) else round(max(slack, DEVIATIONS * deviation), 2)
    return {
        "needs": {name: round(max(floor, NEED_DEVIATIONS * deviations[name]), 2) for name, floor in NEED_FLOOR.items()},
        "allowed": allowed, "held": {}, "accepted": [],
        "noise": {name: round(value, 2) for name, value in deviations.items()},
        "numbers": {name: round(value, 3) for name, value in numbers.items()},
    }


def looser(old, new):
    """Where a new reference would let through what the old one did not."""
    for name, need in old["needs"].items():
        if new["needs"][name] < need:
            yield f"a keep needs {new['needs'][name]}% less {name}, before {need}%"
    for name in old["allowed"].keys() - new["allowed"].keys():
        yield f"{name} has no limit any more"
    for name in new["allowed"].keys() & old["allowed"].keys() & old["numbers"].keys():
        before, after = (
            made["numbers"][name] + made["allowed"][name] if name.startswith("hidden_")
            else made["numbers"][name] * (1 + most_growth(made, name) / 100) for made in (old, new))
        if after > before:
            yield f"{name} may be {after:.4g}, before {before:.4g}"


def planted(batch, saved):
    """A measurement whose candidate needs `saved` percent less memory than it did."""
    batch = copy.deepcopy(batch)
    for round in batch[1]["rounds"]:
        for name in round:
            if name == "memory" or name.endswith("pss_mib_s"):
                round[name] *= 1 - saved / 100
    return batch


def replay(batches, reference, saved):
    """Counts the verdicts of `decide` when measurements of 1 commit against itself stand for a
    candidate that saves `saved` percent memory. Every order of 2 batches and every way to call
    their binaries main, candidate and reference is a try, so the tries are not independent."""
    count = Counter()
    for first, again in permutations(batches, 2):
        for roles in permutations(range(3)):
            tries = iter([planted([batch[role] for role in roles], saved) for batch in (first, again)])
            try:
                _, reasons, _ = decide(lambda: next(tries), reference, climb=True)
                count["REJECT" if reasons else "KEEP"] += 1
            except (NoVerdict, StopIteration):
                count["no verdict"] += 1
    return count
