"""Sums up what `soak.py cost --perf` recorded: the time or page faults per turn, by thread, by function, and by the first functions of
cielR on the stack. Usage: perf script --no-inline -F comm,tid,event,ip,sym | stacks.py <label> <turns>"""
import collections, re, sys

label, turns = sys.argv[1], int(sys.argv[2]); threads, leaves, own, whole, all_ = (collections.Counter() for _ in range(5)); total = 0
def name(l): return re.sub(r"::h[0-9a-f]{16}$", "", l.strip().split(None, 1)[-1])
def count(head, frames):
    global total
    if not head or not frames: return
    total += 1; threads[head.split()[0]] += 1; leaves[frames[0]] += 1; mine = [f for f in frames if "cielr" in f and "heap" not in f]
    own[" < ".join(mine[:3]) or "(none of cielR's) " + " < ".join(frames[:3])] += 1; whole[" < ".join(frames[:14])] += 1
    for f in set(frames): all_[f] += 1
head, frames = None, []
for l in sys.stdin:
    if not l.strip(): count(head, frames); head, frames = None, []
    elif l[0].isspace() and head: frames.append(name(l))
    else: head = l.strip()
count(head, frames)
print(f"== {label}: {total} samples, {total / turns:.1f} in a turn")
for title, c, n in (("by thread", threads, 8), ("by function", leaves, 30), ("by cielR's own functions, innermost first", own, 45), ("functions with what they call", all_, 70), ("whole stacks", whole, 40)):
    print(f"-- {title}")
    for k, v in c.most_common(n): print(f"{v / turns:8.2f}  {k[:420]}")
