"""Counts calls of memcmp and bcmp in an assembly file for Windows, and those whose length (r8) is a constant."""
import re, sys
from collections import Counter
total, constant, last = Counter(), Counter(), []
for line in open(sys.argv[1], errors="replace"):
    if re.match(r"\S+:\s*$", line) and not line.startswith(".L"): last = []
    if m := re.match(r"\s+(?:call|jmp)q?\s+\*?\"?(?:__imp_)?(memcmp|bcmp)\b", line):
        total[m[1]] += 1
        for before in reversed(last):
            if n := re.search(r"movl\s+\$(\d+), %r8d", before): constant[int(n[1])] += 1; break
            if re.search(r", ?%r8d?$|\bcallq?\b", before): break
    last = (last + [line.rstrip()])[-14:]
print(dict(total), "with a constant length", sum(constant.values()), sorted(constant.items()))
