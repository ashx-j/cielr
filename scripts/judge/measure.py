"""Runs every scenario on 2 binaries, interleaved, and prints the numbers of each as JSON.

Usage: agent-build measure.py <binary> <binary> <pairs> <seed>
"""

import json
import random
import subprocess
import sys
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from statistics import median

SCENARIOS = ["starts", "idle", "short", "rounds", "resume"]
# The states whose memory and context switches PLAN.md reads after 60 s idle.
HOLDS = ["idle", "short", "resume"]


class Failed(Exception):
    pass


def run(binary, scenario, seed, *idle):
    command = [sys.executable, Path(__file__).with_name("run.py"), binary, scenario, seed, *map(str, idle)]
    done = subprocess.run(command, capture_output=True, text=True)
    if done.returncode:
        raise Failed(f"{scenario}, seed {seed}: {done.stderr.strip().splitlines()[-1]}")
    return json.loads(done.stdout)


def flat(runs):
    """The numbers of one round of scenarios. `memory` is the main number: the PSS over time of
    every scenario together. Times are pooled over the scenarios, as their median and slowest."""
    numbers, times = {}, defaultdict(list)
    for scenario, values in runs.items():
        for name, value in values.items():
            if isinstance(value, list):
                times[name] += value
            else:
                numbers[f"{scenario}.{name}"] = value
    memory = sum(value for name, value in numbers.items() if name.endswith(".pss_mib_s"))
    return {"memory": memory, **numbers, **{name: median(values) for name, values in times.items()},
            **{f"slowest.{name}": max(values) for name, values in times.items()}}


def measure(binaries, pairs, seed):
    """For each binary its rounds, its numbers after 60 s idle, and why it failed, if it did."""
    rng = random.Random(seed)
    results = [{"rounds": [], "hold": {}, "failed": None} for _ in binaries]

    def attempt(which, *arguments):
        try:
            return run(binaries[which], *arguments)
        except Failed as error:
            results[which]["failed"] = results[which]["failed"] or str(error)

    with steady_clock():
        measure_pairs(attempt, results, pairs, rng)
    if any(result["failed"] for result in results):
        return results
    # Waiting costs no CPU, so these run at once.
    with ThreadPoolExecutor() as pool:
        holds = [(which, name, pool.submit(attempt, which, name, "hold", 60)) for which in (0, 1) for name in HOLDS]
    for which, name, hold in holds:
        for number in "idle_private_mib", "idle_switches":
            results[which]["hold"][f"{name}.60s.{number}"] = (hold.result() or {}).get(number)
    return results


@contextmanager
def steady_clock():
    """Keeps the processor's clock up with a busy loop that only runs when nothing else wants to.
    Without it the same work takes up to 60% more CPU time whenever the clock had dropped."""
    # It dies with this process, also when that is killed.
    loop = subprocess.Popen(["setpriv", "--pdeathsig", "KILL", "chrt", "--idle", "0", "sh", "-c", "while :; do :; done"])
    try:
        yield
    finally:
        loop.kill()
        loop.wait()


def measure_pairs(attempt, results, pairs, rng):
    for which in 0, 1:
        attempt(which, "starts", "warm-up")
    for pair in range(pairs):
        pair_seed = f"{rng.getrandbits(32):08x}"
        runs = [{}, {}]
        for scenario in SCENARIOS:
            for which in (0, 1) if pair % 2 == 0 else (1, 0):
                runs[which][scenario] = attempt(which, scenario, pair_seed)
        if any(result["failed"] for result in results):
            return
        for which in 0, 1:
            results[which]["rounds"].append(flat(runs[which]))
        print(f"pair {pair + 1} of {pairs}", file=sys.stderr)


if __name__ == "__main__":
    *binaries, pairs, seed = sys.argv[1:]
    print(json.dumps(measure(binaries, int(pairs), seed)))
