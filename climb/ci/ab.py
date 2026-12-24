"""ab.py play <out.jsonl> "<scenario>[+pace] ..." [rounds]: plays lab.py's scenarios with every binary in bin/, in turns.
ab.py table <out.jsonl>...: medians per binary, and the change against the first with its spread over the runners."""
import collections, json, statistics as st, subprocess, sys
from pathlib import Path

LAB = Path(__file__).parent.parent / "lab.py"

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

{"play": play, "table": table}[sys.argv[1]](*sys.argv[2:])
