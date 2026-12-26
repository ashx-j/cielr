"""Plants faults in the messages of a binary, and says whether differ.py finds each one.

Usage: differ_faults.py <binary> [--seeds 20] [--seed FIRST] [--only steer] [--jobs 1]

Each session plays `TRIES` times as it is and once with each fault. A fault is found when that play has what none of the others has.
"""
import argparse, collections, json, random, sys
from pathlib import Path
import differ as d

def text(line): u = ((line[1] or {}).get("params") or {}).get("update") or {} if line[0] else {}; return u["content"].get("text") if u.get("sessionUpdate") in ("agent_message_chunk", "agent_thought_chunk") else None
def kind(line): return line[1]["params"]["update"]["sessionUpdate"]
def replaced(lines):
    """The answers to prompts that a steering message replaced, which are those with an update of the same turn behind them."""
    turn = lambda of: ((of.get("_meta") or {}).get("cielr") or {}).get("turnId")
    return [i for i, (raw, m) in enumerate(lines) if raw and (m.get("result") or {}).get("stopReason") == "end_turn" and any(r and turn(n.get("params") or {}) == turn(m["result"]) for r, n in lines[i:])]
def marks(lines, words): return [i for i, (raw, m) in enumerate(lines) if raw is None and words in m]

def lost(lines, rng):
    """A piece of text is missing."""
    if at := [i for i, l in enumerate(lines) if text(l)]: del lines[rng.choice(at)]; return True
def twice(lines, rng):
    """A piece of text comes 2 times."""
    if at := [i for i, l in enumerate(lines) if text(l)]: i = rng.choice(at); lines.insert(i, (lines[i][0], json.loads(lines[i][0]))); return True
def swapped(lines, rng):
    """2 pieces of a text that follow each other are the wrong way around."""
    at = [i for i, (l, m) in enumerate(zip(lines, lines[1:])) if text(l) and text(m) and kind(l) == kind(m) and text(l) + text(m) != text(m) + text(l)]
    if at: i = rng.choice(at); lines[i], lines[i + 1] = lines[i + 1], lines[i]; return True
def early(lines, rng):
    """A prompt is answered before the model began to answer the request with the steering message."""
    at = [(i, max(before)) for i in replaced(lines) if (before := [m for m in marks(lines[:i], "-- request before") if all(text(l) is not None or not l[0] or n in replaced(lines) for n, l in enumerate(lines[m:i], m))])]
    if at: i, to = rng.choice(at); lines.insert(to, lines.pop(i)); return True
def late(lines, rng):
    """A prompt is answered only after the middle of the answer to the request with the steering message."""
    at = [(i, min(behind)) for i in replaced(lines) if (behind := [m for m in marks(lines, "-- in the middle") if m > i and all(text(l) is not None or n in replaced(lines) for n, l in enumerate(lines[i:m], i))])]
    if at: i, to = rng.choice(at); lines.insert(to, lines.pop(i)); return True
FAULTS = [lost, twice, swapped, early, late]

def faulty(case, fault):
    def play(w):
        case(w)
        for a in w.agents:
            if a.exit is None: a.end()
        w.planted = any([fault(a.lines, random.Random(w.seed)) for a in w.agents[:1]])
        if not w.planted: w.note("NOT PLANTED")
    play.__name__ = case.__name__; play.route = getattr(case, "route", None); return play

def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter); p.add_argument("binary", type=Path); p.add_argument("--seeds", type=int, default=20); p.add_argument("--seed", type=int, default=1); p.add_argument("--only", default="steer"); p.add_argument("--jobs", type=int, default=1); a = p.parse_args()
    binary, case, traces = a.binary.read_bytes(), getattr(d, "case_" + a.only), collections.defaultdict(list); seeds = range(a.seed, a.seed + a.seeds)
    plays = [((s, f.__name__ if f else ""), faulty(case, f) if f else case, s, binary) for s in seeds for f in [None] * d.TRIES + FAULTS]
    for key, trace in d.play_all(plays, a.jobs, d.certificates()): trace.pop(d.PIECES, None); traces[key].append(trace)
    missed = 0
    for f in FAULTS:
        planted = {s: t for s in seeds for t in traces[s, f.__name__] if "NOT PLANTED" not in t["notes"]}
        hidden = [s for s, t in planted.items() if not any(all(t.get(k) != u.get(k) for u in traces[s, ""]) for k in t)]; missed += len(hidden)
        print(f"{f.__name__:8} found in {len(planted) - len(hidden)} of {len(planted)} sessions" + (f", not in seeds {hidden}" if hidden else "") + f"   {f.__doc__}")
    return 1 if missed else 0

if __name__ == "__main__": sys.exit(main())
