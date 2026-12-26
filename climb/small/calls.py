"""Counts calls of bcmp and memcmp in a binary with symbols, also over its GOT, and those whose length is a constant."""
import re, struct, subprocess, sys
from collections import Counter
run = lambda *a: subprocess.run(a, check=True, capture_output=True, text=True).stdout
for path in sys.argv[1:]:
    data = open(path, "rb").read(); exe = data[:2] == b"MZ"
    segments = [(int(m[2], 16), int(m[1], 16), int(m[3], 16)) for m in re.finditer(r"LOAD\s+(0x\w+) (0x\w+) 0x\w+ (0x\w+)", "" if exe else run("readelf", "-lW", path))]
    wanted = {int(m[1], 16): m[2] for m in re.finditer(r"^(\w+) . ((?:__imp_)?(?:bcmp|memcmp))$", run("nm", path), re.M)}
    relocated = {int(m[1], 16): int(m[2], 16) for m in re.finditer(r"^(\w+)\s+\w+ R_X86_64_RELATIVE\s+(\w+)", "" if exe else run("readelf", "-rW", path), re.M)}
    def target(slot):
        if slot in relocated: return wanted.get(relocated[slot])
        for start, offset, size in segments:
            if start <= slot < start + size: return wanted.get(struct.unpack_from("<Q", data, offset + slot - start)[0])
    p = subprocess.Popen(["objdump", "-d", "--no-show-raw-insn", path], stdout=subprocess.PIPE, text=True)
    last, total, constant, lengths, where, function = [], Counter(), 0, Counter(), Counter(), ""
    for line in p.stdout:
        if m := re.match(r"[0-9a-f]+ <(.*)>:$", line): function, last = m[1], []; continue
        name = None
        if m := re.search(r"\b(?:call|jmp)\s.*(?:# |\s)([0-9a-f]+) <", line):
            at = int(m[1], 16); name = target(at) if "rip" in line else wanted.get(at)
        if name:
            total[name] += 1
            for before in reversed(last):
                if m := re.search(r"mov\s+\$0x([0-9a-f]+),%[er]dx", before): constant += 1; lengths[int(m[1], 16)] += 1; where[function[:110]] += 1; break
                if re.search(r"[, ]%[er]dx$|%dl$|\bcall\b", before): break
        last = (last + [line.rstrip()])[-14:]
    print(path.rsplit("/", 1)[1], "calls", dict(total), "with a constant length", constant, "longest", max(lengths, default=0), sorted(lengths.items()))
    if constant < 200: print(*where.most_common(60), sep="\n")
