"""Runs every scenario on each binary, interleaved, and prints the numbers of each as JSON.

Usage: agent-build measure.py '{"binaries": [...], "rounds": 5, "seed": "...", "needs": {...}}'

With `needs`, the percent the second binary must save against the first by number, it stops once
no median of the rounds can get there.
"""

import ctypes
import json
import os
import random
import subprocess
import sys
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from statistics import fmean, median

from run import SCENARIOS
from sandbox import sandbox

HERE = Path(__file__).resolve().parent
# The states whose memory and context switches PLAN.md reads after 60 s idle.
HOLDS = ["idle", "short", "resume"]
# Too small or too short to say anything about one scenario.
TOTAL_ONLY = ["hidden_mib", "hidden_cpu_ms", "idle_switches"]
# 1 command of a few ms, and it is luck whether a sample catches it. `rounds` has 8 and always does.
LUCK = ["short.peak_own_mib"]
# A run takes seconds, so one that takes this long hangs.
RUN_SECONDS = 180

def cores():
    """The processors of the first core, and the others."""
    core = {cpu: Path(f"/sys/devices/system/cpu/cpu{cpu}/topology/core_id").read_text() for cpu in os.sched_getaffinity(0)}
    first = [cpu for cpu in core if core[cpu] == core[min(core)]]
    return first, [cpu for cpu in core if cpu not in first]


# The runs have a core of their own, and `steady_clock` keeps the others busy. A request after a
# pause then differs by 2% from run to run, and by 26% when the kernel picks the processors.
RUNS_ON, BUSY = cores()
SCOPE = ["systemd-run", "--user", "--scope", "--quiet", "--collect", "--slice-inherit",
         "--expand-environment=no"]
# Splits the scope's cgroup in 2, joins the first half and leaves the other for the measured
# cielR. Only here is the cgroup's path known, so it goes into the command that follows here.
SPLIT = """cg=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)
mkdir "$cg/driver" "$cg/cielr" && echo $$ >"$cg/driver/cgroup.procs" &&
echo "+memory +cpu" >"$cg/cgroup.subtree_control" && exec "${@/#@CGROUP@/$cg}"
"""


class Failed(Exception):
    pass


def run(binary, scenario, seed, *idle):
    command = [*pinned(RUNS_ON), *SCOPE, "-p", "Delegate=yes", "bash", "-c", SPLIT, "judge",
               *sandbox(readable=[HERE, binary]), "--bind", "@CGROUP@", "/tmp/cgroup",
               sys.executable, "-B", HERE / "run.py", binary, scenario, seed, *idle]
    try:
        done = subprocess.run([*map(str, command)], capture_output=True, text=True, timeout=RUN_SECONDS)
    except subprocess.TimeoutExpired:
        raise Failed(f"{scenario}, seed {seed}: still running after {RUN_SECONDS} s")
    if done.returncode:
        raise Failed(f"{scenario}, seed {seed}: {(done.stderr.strip() or 'it ended without a word').splitlines()[-1]}")
    return json.loads(done.stdout)


def pinned(cpus):
    return ["taskset", "-c", ",".join(map(str, cpus))]


def average(runs):
    """One set of numbers from several runs of a scenario: the mean, and of times and `front` all."""
    return {name: [time for run in runs for time in run[name]] if isinstance(value, list)
            else fmean(run[name] for run in runs) if isinstance(value, (int, float)) else [run[name] for run in runs]
            for name, value in runs[0].items()}


def flat(runs):
    """The numbers of one round of scenarios. `memory` is the PSS over time of every scenario
    together, and `cpu_ms` and the `hidden_` numbers are totals too. Times are pooled over the
    scenarios, as their median and slowest."""
    numbers, times = {}, defaultdict(list)
    for scenario, values in runs.items():
        for name, value in values.items():
            if isinstance(value, list) and name != "front":
                times[name] += value
            elif name not in TOTAL_ONLY and f"{scenario}.{name}" not in LUCK:
                numbers[f"{scenario}.{name}"] = value
    for total, name in [("memory", "pss_mib_s"), ("cpu_ms", "cpu_ms"), ("hidden_mib", "hidden_mib"),
                        ("hidden_cpu_ms", "hidden_cpu_ms")]:
        numbers[total] = sum(values.get(name, 0) for values in runs.values())
    return {**numbers, **{name: median(values) for name, values in times.items()},
            **{f"slowest.{name}": max(values) for name, values in times.items()}}


def measure(binaries, rounds, seed, needs=None):
    """For each binary its rounds, its numbers after 60 s idle, and why it failed, if it did."""
    results = [{"rounds": [], "hold": {}, "failed": None} for _ in binaries]

    def attempt(which, *arguments):
        try:
            return run(binaries[which], *arguments)
        except Failed as error:
            results[which]["failed"] = results[which]["failed"] or str(error)

    with steady_clock():
        going = measure_rounds(attempt, results, rounds, random.Random(seed), needs)
    if not going:
        return results
    # Waiting costs no CPU, so these run at once.
    with ThreadPoolExecutor(max_workers=9) as pool:
        holds = [(which, name, pool.submit(attempt, which, name, "hold", 60))
                 for which in range(len(binaries)) for name in HOLDS]
    for which, name, hold in holds:
        for number in "idle_own_mib", "binary_mib", "idle_switches":
            results[which]["hold"][f"{name}.60s.{number}"] = (hold.result() or {}).get(number)
    return results


def measure_rounds(attempt, results, rounds, rng, needs):
    """Returns whether to go on after the rounds."""
    order = list(range(len(results)))
    rng.shuffle(order)
    for which in order:
        attempt(which, "starts", "warm-up")
    for number in range(1, rounds + 1):
        # The binaries of a round share its seed.
        seed = f"{rng.getrandbits(32):08x}"
        runs = [{} for _ in results]
        for scenario, times in {"starts": 1, **{name: scenario.runs for name, scenario in SCENARIOS.items()}}.items():
            found = [[] for _ in results]
            for time in range(times):
                for which in order:
                    found[which].append(attempt(which, scenario, f"{seed}-{time}"))
                # A round has an odd number of these, so each of 2 binaries goes first in turn.
                order.reverse()
            if any(result["failed"] for result in results):
                return False
            for which in order:
                runs[which][scenario] = average(found[which])
        for which in order:
            results[which]["rounds"].append(flat(runs[which]))
        print(f"round {number} of {rounds}", file=sys.stderr, flush=True)
        if needs and all(lost(results, name, need) > rounds // 2 for name, need in needs.items()):
            return False
    return True


def lost(results, name, need):
    """How many rounds the second binary did not save `need` percent. Once it is more than half of
    all rounds, the median cannot either."""
    return sum(b[name] >= a[name] * (1 - need / 100) for a, b in zip(results[0]["rounds"], results[1]["rounds"]))


@contextmanager
def steady_clock():
    """Keeps the processor's clock up with busy loops beside the runs, which only run when nothing
    else wants to. Without them the same work takes up to 60% more CPU time whenever the clock had
    dropped."""
    # Weighed against other work by cgroup, so their cgroup must be idle as well. They die with
    # this process, also when that is killed.
    loops = [subprocess.Popen([*pinned([cpu]), *SCOPE, "-p", "CPUWeight=idle", "setpriv", "--pdeathsig", "KILL",
                               "chrt", "--idle", "0", "sh", "-c", "while :; do :; done"]) for cpu in BUSY]
    try:
        yield
    finally:
        for loop in loops:
            loop.kill()
            loop.wait()


if __name__ == "__main__":
    # Dies with the judge, and the sandboxes with it.
    ctypes.CDLL(None).prctl(1, 9, 0, 0, 0)  # PR_SET_PDEATHSIG, SIGKILL
    print(json.dumps(measure(**json.loads(sys.argv[1]))))
