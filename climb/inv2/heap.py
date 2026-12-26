"""heap.py <unstripped log binary> <inv out> <state> [--groups n] : what the heap of a state holds, from its allocation log and page map."""
import json, re, struct, subprocess, sys
from collections import Counter, defaultdict
from pathlib import Path
import mmap
CL = [(16,1),(32,1),(48,1),(64,1),(80,1),(96,1),(112,1),(128,1),(160,1),(192,1),(224,1),(256,1),(320,1),(384,1),(448,1),(512,1),(640,1),(768,1),(896,2),(1024,1),(1280,1),(1536,3),(2048,1),(2560,5),(3072,3),(3584,7)]
def cls(size, align):
    for c, (s, p) in enumerate(CL):
        if s >= size and (align <= 16 or s % align == 0): return c
W = 43
def live(path, upto):
    f = open(path, "rb"); m = mmap.mmap(f.fileno(), 0, prot=mmap.PROT_READ); now = {}; n = 0; total = 0; peak = cur = 0
    while n < upto:
        r = m[n * W * 8:(n + 1) * W * 8]
        if len(r) < W * 8: break
        w = struct.unpack("<43Q", r)
        if not w[0]: break
        n += 1
        if w[0] & 255 == 1: now[w[1]] = (w[0] >> 24, w[0] >> 8 & 0xffff, tuple(a for a in w[3:] if a)); total += 1; cur += w[0] >> 24
        else:
            o = now.pop(w[1], None)
            if o: cur -= o[0]
        peak = max(peak, cur)
    return now, total, peak
def symbols(binary, addrs):
    addrs = sorted(addrs)
    out = subprocess.run(["addr2line", "-e", binary, "-f", "-i", "-C", "-a"], input="\n".join(hex(a - 1) for a in addrs), capture_output=True, text=True).stdout.splitlines()
    res, i, cur = {}, -1, None
    j = 0
    while j < len(out):
        if out[j].startswith("0x"): i += 1; cur = res[addrs[i]] = []; j += 1; continue
        cur.append((out[j], out[j + 1])); j += 2
    return res
def short(fn): fn = re.sub(r"::h[0-9a-f]{16}$", "", fn); return re.sub(r"<([^<>]*)>", lambda m: m[0] if len(m[1]) < 60 else "<..>", fn)[:150]
def main():
    binary, out, state = sys.argv[1:4]; groups = int(sys.argv[sys.argv.index("--groups") + 1]) if "--groups" in sys.argv else 45
    now, total, peak = live(f"{out}/{state}.heaplog", int(Path(f"{out}/{state}/logged").read_text()))
    pages = {int(k): v for k, v in json.loads(Path(f"{out}/{state}/pages.json").read_text()).items()}
    maps = []
    for l in Path(f"{out}/{state}/maps").read_text().splitlines():
        r, *_ = l.split(); s, e = (int(v, 16) for v in r.split("-")); maps.append((s, e, l))
    used = defaultdict(int); size = waste = 0; big = 0
    chunks = Counter()
    for b, (s, al, st) in now.items():
        c = cls(s, al); real = CL[c][0] if c is not None else (s + 4095) & ~4095
        if c is None and s > 64 * 4096: big += s
        else: chunks[b >> 20] += 1
        size += s; waste += real - s
        a = b
        while a < b + real: n = min(b + real, (a | 4095) + 1); used[a & ~4095] += n - a; a = n
    inch = [p for p in pages if pages[p] == "anon" and p >> 20 in chunks]
    head = [p for p in inch if p % (1 << 20) < 4 * 4096]
    body = [p for p in inch if p % (1 << 20) >= 4 * 4096]
    empty = [p for p in body if p not in used]
    part = sum(4096 - used[p] for p in body if p in used)
    absent = sum(v for p, v in used.items() if p not in pages)
    k = 1024
    print(f"== {state}: {len(now)} live blocks, {total} made, peak live {peak/k:.0f} KiB")
    print(f"heap pages {len(inch)*4} KiB = heads {len(head)*4} + free pages {len(empty)*4} + free blocks in used pages {part/k:.1f} + rounding {waste/k:.1f} + asked for and resident {(sum(used.values())-waste-absent)/k:.1f} (live {size/k:.1f}, never touched {absent/k:.1f}, own mappings {big/k:.1f})")
    if "--pages" in sys.argv:
        by = defaultdict(lambda: [0, 0, 0])
        for b, (s, al, st) in now.items():
            c = cls(s, al)
            if c is not None: by[c][0] += 1; by[c][1] += s; by.setdefault(("p", c), set()).add(b & ~4095)
        for c in sorted(k for k in by if isinstance(k, int)):
            n, s, _ = by[c]; z = CL[c][0]; pg = by[("p", c)]
            print(f"  class {z:5}: {n:4} blocks {n*z/k:6.1f} KiB asked {s/k:6.1f} on {len(pg):3} pages ({len(pg)*4} KiB)")
    sy = symbols(binary, {a for o in now.values() for a in o[2]})
    g = defaultdict(lambda: [0, 0, 0, Counter()])
    skip = re.compile(r"^(<?alloc::|<?core::|<?hashbrown::|<?std::|__rust|cielr::heap|<cielr::heap|<?cielr::heaplog|malloc$|calloc$|strdup$|<?bytes::|<?serde|<?&|_R)|alloc::GlobalAlloc")
    for b, (s, al, st) in now.items():
        c = cls(s, al); real = CL[c][0] if c is not None else (s + 4095) & ~4095
        fr = [f for a in st for f in sy.get(a, [])]
        names = [short(f[0]) for f in fr]
        inner = next((n for n in names if not skip.search(n)), names[-1] if names else "?")
        own = next((f"{n} {Path(f[1].split(' ')[0]).name}" for n, f in zip(names, fr) if "cielr::" in n and "cielr::heap" not in n and "/src/" in f[1]), "-")
        key = (inner, own); g[key][0] += real; g[key][1] += 1; g[key][2] += s; g[key][3][s] += 1
    for (inner, own), (r, n, s, sz) in sorted(g.items(), key=lambda x: -x[1][0])[:groups]:
        print(f"{r/k:7.1f} KiB {n:5} blocks (asked {s/k:.1f}) sizes {','.join(f'{a}x{b}' for a, b in sz.most_common(3))}\n          {inner}\n          <- {own}")
    print(f"rest: {sum(v[0] for v in sorted(g.values(), key=lambda v: -v[0])[groups:])/k:.1f} KiB")
if __name__ == "__main__": main()
