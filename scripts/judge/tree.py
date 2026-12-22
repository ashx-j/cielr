"""Memory and context switches of a process tree, followed by parent process.

Not by cgroup: the `claude` command moves Claude Code into a systemd scope of its own, so a
cgroup would miss it. `run.py` holds a cgroup against the tree, for what the tree misses.

Run by hand on a live cielR: `python3 scripts/judge/tree.py <pid>` prints its tree's memory and
counts its context switches for 30 s.
"""

import glob
import re
import sys
import threading
import time


class Unreadable(Exception):
    """A living process hides its memory, or nobody looked, so nothing can be said about the tree."""


def read(path):
    try:
        with open(path) as file:
            return file.read()
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        return ""


def descendants(pid, skip=()):
    """Every process below `pid`, without the ones in `skip` and what is below them."""
    found = []
    for path in glob.glob(f"/proc/{pid}/task/*/children"):
        for child in map(int, read(path).split()):
            if child not in skip:
                found += [child, *descendants(child, skip)]
    return found


def fields(pid):
    """The process's smaps_rollup in KiB, empty for one that ended."""
    for _ in range(20):
        found = {name: int(kib) for name, kib in re.findall(r"^(\w+): +(\d+) kB", read(f"/proc/{pid}/smaps_rollup"), re.M)}
        if "Pss" in found:
            return found
        state = read(f"/proc/{pid}/stat").rpartition(")")[2].split()
        if not state or state[0] in "ZX":
            return {}
        # A process on its way out has no memory left for a moment before it is a zombie.
        time.sleep(0.005)
    raise Unreadable(f"process {pid} ({read(f'/proc/{pid}/comm').strip()}) runs and hides its memory")


def memory(pids):
    """`(pss, own)` of the processes together, in MiB, swapped memory included. `own` is what
    they allocated themselves: no page of a file, and so none of the binary."""
    pss = own = 0
    for pid in pids:
        found = fields(pid)
        swap = found.get("SwapPss", 0)
        pss += found.get("Pss", 0) + swap
        own += found.get("Pss_Anon", 0) + swap
    return pss / 1024, own / 1024


def file_pages(pid, path):
    """MiB of the pages of the file at `path` that the process holds, shared or not."""
    kib, ours = 0, False
    for line in read(f"/proc/{pid}/smaps").splitlines():
        if re.match(r"[0-9a-f]+-[0-9a-f]+ ", line):
            ours = line.endswith(f" {path}")
        elif ours and line.startswith("Rss:"):
            kib += int(line.split()[1])
        elif ours and line.startswith("Anonymous:"):
            kib -= int(line.split()[1])
    return kib / 1024


def switches(pids):
    """Voluntary context switches of every thread of the processes."""
    return sum(
        int(line.split()[1])
        for pid in pids
        for path in glob.glob(f"/proc/{pid}/task/*/status")
        for line in read(path).splitlines()
        if line.startswith("voluntary_ctxt_switches:")
    )


class Sampler(threading.Thread):
    """Samples the memory of the tree below `root`, without `root` and `skip`, until `stop`."""

    BUSY, IDLE = 0.002, 0.05

    def __init__(self, root, skip):
        super().__init__(daemon=True)
        self.root, self.skip = root, skip
        self.samples, self.error = [], None
        self.wait = self.BUSY
        self.stopped = threading.Event()

    def run(self):
        try:
            while not self.stopped.wait(self.wait):
                before = time.time()
                pss, own = memory(descendants(self.root, self.skip))
                self.samples.append(((before + time.time()) / 2, pss, own))
        except Exception as error:
            self.error = error

    def stop(self):
        self.stopped.set()
        self.join()
        if self.error:
            raise self.error

    def mib_seconds(self, start, end):
        """PSS integrated over time."""
        points = [(at, pss) for at, pss, _ in self.between(start, end)]
        points = [(start, points[0][1]), *points, (end, points[-1][1])]
        return sum((b[0] - a[0]) * (a[1] + b[1]) / 2 for a, b in zip(points, points[1:]))

    def own(self, start, end):
        """The own memory of each sample between 2 times."""
        return [own for _, _, own in self.between(start, end)]

    def between(self, start, end):
        found = [sample for sample in self.samples if start <= sample[0] <= end]
        if not found:
            raise Unreadable(f"no sample of the memory in {end - start:.3f} s") from self.error
        return found


if __name__ == "__main__":
    tree = [int(sys.argv[1]), *descendants(int(sys.argv[1]))]
    pss, own = memory(tree)
    print(f"{len(tree)} processes, {own:.2f} MiB of their own, {pss:.2f} MiB PSS")
    before = switches(tree)
    time.sleep(30)
    print(f"{switches(tree) - before} voluntary context switches in 30 s")
