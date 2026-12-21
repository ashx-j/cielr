"""Memory and context switches of a process tree, followed by parent process.

Not by cgroup: the `claude` command moves Claude Code into a systemd scope of its own, so a
cgroup would miss it.

Run by hand on a live cielR: `python3 scripts/judge/tree.py <pid>` prints its tree's memory and
counts its context switches for 30 s.
"""

import glob
import sys
import threading
import time


def descendants(pid):
    """Every process below `pid`. One that exits while this reads is left out."""
    found = []
    for path in glob.glob(f"/proc/{pid}/task/*/children"):
        for child in map(int, read(path).split()):
            found += [child, *descendants(child)]
    return found


def read(path):
    try:
        with open(path) as file:
            return file.read()
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        return ""


def memory(pids):
    """`(pss, private)` of the processes together, in MiB."""
    pss = private = 0
    for pid in pids:
        for line in read(f"/proc/{pid}/smaps_rollup").splitlines():
            if line.startswith("Pss:"):
                pss += int(line.split()[1])
            elif line.startswith(("Private_Clean:", "Private_Dirty:")):
                private += int(line.split()[1])
    return pss / 1024, private / 1024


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
    """Samples the memory of the tree below `root`, without `root` itself, until `stop`."""

    BUSY, IDLE = 0.002, 0.05

    def __init__(self, root):
        super().__init__(daemon=True)
        self.root = root
        self.samples = []
        self.wait = self.BUSY
        self.stopped = threading.Event()

    def run(self):
        while not self.stopped.wait(self.wait):
            before = time.time()
            pss, private = memory(descendants(self.root))
            self.samples.append(((before + time.time()) / 2, pss, private))

    def stop(self):
        self.stopped.set()
        self.join()

    def mib_seconds(self, start, end):
        """PSS integrated over time."""
        points = [(at, pss) for at, pss, _ in self.samples if start <= at <= end]
        points = [(start, points[0][1]), *points, (end, points[-1][1])]
        return sum((b[0] - a[0]) * (a[1] + b[1]) / 2 for a, b in zip(points, points[1:]))

    def private(self, start, end):
        """The private memory of each sample between 2 times."""
        return [private for at, _, private in self.samples if start <= at <= end]


if __name__ == "__main__":
    tree = [int(sys.argv[1]), *descendants(int(sys.argv[1]))]
    pss, private = memory(tree)
    print(f"{len(tree)} processes, {private:.2f} MiB private, {pss:.2f} MiB PSS")
    before = switches(tree)
    time.sleep(30)
    print(f"{switches(tree) - before} voluntary context switches in 30 s")
