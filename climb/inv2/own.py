"""own.py <binary with symbols> <inv out> <states..> : the process's own pages by mapping, and which words of the program's data pages differ from the file."""
import json, struct, subprocess, sys
from bisect import bisect_right
from collections import Counter
from pathlib import Path
binary, out, *states = sys.argv[1:]
image = open(binary, "rb").read()
segs = []
for l in subprocess.run(["readelf", "-lW", binary], capture_output=True, text=True).stdout.splitlines():
    f = l.split()
    if f and f[0] == "LOAD": segs.append(tuple(int(v, 16) for v in (f[2], f[1], f[4], f[5])))
def filebyte(at, n):
    for v, o, fs, ms in segs:
        lo = v & ~4095
        if lo <= at < ((v + ms + 4095) & ~4095):
            off = o - (v - lo) + at - lo; b = image[off:off + n] if off < o + fs + 4096 else b""; end = v + fs
            if at + n > end: b = b[:max(0, end - at)]
            return b.ljust(n, b"\0")
    return b"\0" * n
syms = sorted((int(f[1], 16), int(f[2], 0), f[7], f[3]) for f in (l.split() for l in subprocess.run(["readelf", "-sW", "-C", binary], capture_output=True, text=True).stdout.splitlines()) if len(f) > 7 and f[3] in ("OBJECT", "TLS", "NOTYPE") and f[6].isdigit())
starts = [s[0] for s in syms]
def sym(at):
    i = bisect_right(starts, at) - 1
    while i >= 0 and syms[i][0] > at - 65536:
        if syms[i][0] <= at < syms[i][0] + max(syms[i][1], 1): return syms[i][2]
        i -= 1
    return "?"
for st in states:
    d = Path(out) / st; pages = {int(k) for k, v in json.loads((d / "pages.json").read_text()).items() if v == "anon"}
    raw = (d / "mem").read_bytes(); mem = {struct.unpack_from("<Q", raw, i)[0]: raw[i + 8:i + 4104] for i in range(0, len(raw), 4104)}
    maps = [(int(r.split("-")[0], 16), int(r.split("-")[1], 16), prot, " ".join(rest[3:])) for r, prot, *rest in (l.split() for l in (d / "maps").read_text().splitlines())]
    thr = [l.split() for l in (d / "threads").read_text().splitlines() if l.strip()]
    sps = {}
    for t in thr:
        try: sps[int(t[-2], 16)] = t[1]
        except (ValueError, IndexError): pass
    tot = Counter()
    print("==", st, "own pages", len(pages) * 4, "KiB")
    for s, e, prot, name in maps:
        ps = [p for p in pages if s <= p < e]
        if not ps or s >= 1 << 47: continue
        kind = name.split("/")[-1] or ""
        who = [n for sp, n in sps.items() if s <= sp < e]
        nz = sum(1 for p in ps for i in range(0, 4096, 8) if mem[p][i:i + 8] != b"\0" * 8) * 8
        if not name and s % (1 << 20) == 0 and (e - s) % (1 << 20) == 0: k = "heap"
        elif who and "[stack]" not in name: k = f"stack of {who[0]}"
        elif "[stack]" in name: k = "main stack"
        elif name or s < 0x2000000: k = "program data " + hex(s)
        else: k = "other"
        tot[k] += len(ps) * 4
        print(f"  {s:x}-{e:x} {prot} {len(ps)*4:4} KiB nonzero {nz/1024:6.1f} {k} {kind} at {[hex(p - s) for p in sorted(ps)][:12] if len(ps) < 13 else ''} from end {(e-min(ps))//1024} KiB")
        if s < 0x2000000:
            for p in sorted(ps):
                f = filebyte(p, 4096); dif = [p + i for i in range(0, 4096, 8) if mem[p][i:i + 8] != f[i:i + 8]]
                c = Counter(sym(a) for a in dif)
                print(f"      page {p:x}: {len(dif)*8} bytes changed: " + "; ".join(f"{n} {v*8}" for n, v in c.most_common(9)))
    print("  ", dict(tot))
