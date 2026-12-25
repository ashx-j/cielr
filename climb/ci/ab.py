"""ab.py play <out.jsonl> "<scenario>[+pace] ..." [rounds]: plays lab.py's scenarios with every binary in bin/, in turns.
ab.py table <out.jsonl>...: medians per binary, and the change against the first with its spread over the runners. Below it stands
what the changes are worth in the exam's mix, when the first is release 0.1.0 and "start turn turn+pace long fleet" were played."""
import collections, json, statistics as st, subprocess, sys
from pathlib import Path

LAB = Path(__file__).parent.parent / "lab.py"

# What release 0.1.0 needs in the exam, in ms: medians of the exams of d17b39ec and 05237c08.
CPU = {"start.cpu": 36, "turn.cpu": 176, "turn+pace.cpu": 1036, "long.build_cpu": 1514, "long.cpu": 111, "fleet.cpu": 98}
# A time, the part of it that a bare client needs, and the least that the rest counts as (own/verdict.py).
TIMES = {"start": ("start.first_req", 6.27, 3.58, 0.2), "turn": ("turn.overhead_ms", 47.2, 7.63, 1), "resume": ("long.resume_first_req", 27.5, 7.21, 1)}

def mix(ratio):
    """How many times less each part of the exam's speed would cost, with ratio(key) as the lab's new number over the old one."""
    yield "CPU", sum(CPU.values()) / sum(ms * ratio(key) for key, ms in CPU.items())
    for name, (key, ms, floor, least) in TIMES.items(): yield name, (ms - floor) / max(ms * ratio(key) - floor, least)

def play(out, scenarios, rounds="10"):
    names = sorted((p.name for p in Path("bin").iterdir()), key=lambda n: (n != "main", n))
    for r in range(int(rounds or 10)):
        for s in scenarios.split():
            scenario, *options = s.split("+")
            for name in names if r % 2 == 0 else names[::-1]:
                p = subprocess.run([sys.executable, LAB, f"bin/{name}", scenario, *(f"--{o}" for o in options)], capture_output=True, text=True)
                with open(out, "a") as f:
                    f.write(json.dumps({"binary": name, "scenario": s, "result": json.loads(p.stdout) if p.returncode == 0 else p.stderr[-400:]}) + "\n")

def numbers(prefix, value):
    if isinstance(value, dict):
        for k, v in value.items():
            yield from numbers(f"{prefix}.{k}", v)
    elif isinstance(value, (int, float)):
        yield prefix, value

def table(*files):
    runs, names = collections.defaultdict(list), []
    for file in files:
        for line in open(file):
            x = json.loads(line); name = x["binary"]
            if name not in names: names.append(name)
            if isinstance(x["result"], str): print("FAILED", file, name, x["scenario"], x["result"]); continue
            for key, value in numbers(x["scenario"], x["result"]): runs[key, file, name].append(value)
    base, *others = names
    print(f"{'':34}" + "".join(f"{n:>12}" for n in names) + "".join(f"{n + ' change (runners)':>30}" for n in others))
    for key in dict.fromkeys(k for k, _, _ in runs):
        medians = [st.median(sum((runs[key, f, n] for f in files), []) or [float("nan")]) for n in names]
        row = f"{key:34}" + "".join(f"{m:12.3f}" for m in medians)
        for n in others:
            changes = [100 * (st.median(runs[key, f, n]) / b - 1) for f in files if runs[key, f, n] and runs[key, f, base] and (b := st.median(runs[key, f, base]))]
            row += f"{st.median(changes):+12.1f}% ({min(changes):+.1f} to {max(changes):+.1f})".rjust(30) if changes else " " * 30
        print(row)
    for n in others:
        needed = [*CPU, *(key for key, *_ in TIMES.values())]
        if missing := sorted({k.split(".")[0] for k in needed if not all(runs[k, f, x] for f in files for x in (base, n))}):
            print(f"in the exam's mix: not known without {' '.join(missing)}"); continue
        each = [dict(mix(lambda key: st.median(runs[key, f, n]) / st.median(runs[key, f, base]))) for f in files]
        print(f"{n} in the exam's mix, times less than {base}: " + ", ".join(f"{part} {st.median(e[part] for e in each):.2f}x ({min(e[part] for e in each):.2f} to {max(e[part] for e in each):.2f})" for part in each[0]))

{"play": play, "table": table}[sys.argv[1]](*sys.argv[2:])
