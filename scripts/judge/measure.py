"""Runs every scenario on each binary, interleaved, and prints the numbers of each as JSON.

Usage: agent-build measure.py <rounds> <seed> <binary>...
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
    every scenario together. `cpu_ms` is the same for CPU. Times are pooled over the scenarios, as
    their median and slowest."""
    numbers, times = {}, defaultdict(list)
    for scenario, values in runs.items():
        for name, value in values.items():
            if isinstance(value, list):
                times[name] += value
            else:
                numbers[f"{scenario}.{name}"] = value
    total = lambda ending: sum(value for name, value in numbers.items() if name.endswith(ending))
    return {"memory": total(".pss_mib_s"), "cpu_ms": total(".cpu_ms"), **numbers, **{name: median(values) for name, values in times.items()},
            **{f"slowest.{name}": max(values) for name, values in times.items()}}


def measure(binaries, rounds, seed):
    """For each binary its rounds, its numbers after 60 s idle, and why it failed, if it did."""
    rng = random.Random(seed)
    results = [{"rounds": [], "hold": {}, "failed": None} for _ in binaries]

    def attempt(which, *arguments):
        try:
            return run(binaries[which], *arguments)
        except Failed as error:
            results[which]["failed"] = results[which]["failed"] or str(error)

    with steady_clock():
        measure_rounds(attempt, results, rounds, rng)
    if any(result["failed"] for result in results):
        return results
    # Waiting costs no CPU, so these run at once.
    with ThreadPoolExecutor() as pool:
        holds = [(which, name, pool.submit(attempt, which, name, "hold", 60)) for which in range(len(binaries)) for name in HOLDS]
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


def measure_rounds(attempt, results, rounds, rng):
    order = list(range(len(results)))
    for which in order:
        attempt(which, "starts", "warm-up")
    for number in range(rounds):
        # The binaries of a round share its seed, and a round starts with another binary than the last.
        seed = f"{rng.getrandbits(32):08x}"
        runs = [{} for _ in results]
        for scenario in SCENARIOS:
            for which in order:
                runs[which][scenario] = attempt(which, scenario, seed)
        if any(result["failed"] for result in results):
            return
        for which in order:
            results[which]["rounds"].append(flat(runs[which]))
        order.append(order.pop(0))
        print(f"round {number + 1} of {rounds}", file=sys.stderr)


if __name__ == "__main__":
    rounds, seed, *binaries = sys.argv[1:]
    print(json.dumps(measure(binaries, int(rounds), seed)))
