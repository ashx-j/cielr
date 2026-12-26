"""tree.py <label>=<exe>,... [calls]: CPU of cielR with all it starts, for each bash call. A job counts it, also for processes that ended.
Windows counts in ticks of 15.6 ms, so 1 call says nothing and only the sum of many does."""
import ctypes, ctypes.wintypes as w, random, statistics as st, sys, time
import pc
k = pc.winlab.k32; k.CreateJobObjectW.restype = ctypes.c_void_p; k.AssignProcessToJobObject.argtypes = [ctypes.c_void_p] * 2; k.QueryInformationJobObject.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p, w.DWORD, ctypes.c_void_p]
class Used(ctypes.Structure): _fields_ = [("user", ctypes.c_int64), ("kernel", ctypes.c_int64), ("a", ctypes.c_int64 * 2), ("faults", w.DWORD), ("total", w.DWORD), ("active", w.DWORD), ("ended", w.DWORD)]
def used(job): u = Used(); assert k.QueryInformationJobObject(job, 1, ctypes.byref(u), ctypes.sizeof(u), None); return (u.user + u.kernel) / 1e4, u.total
pc.winlab.RATE = pc.winlab.cycles_per_ms(); binaries = [b.split("=", 1) for b in sys.argv[1].split(",")]; calls = int(sys.argv[2]) if len(sys.argv) > 2 else 60; got = {}
for r in range(3):
    for label, exe in binaries if r % 2 else binaries[::-1]:
        l = pc.Lab(exe, 300 + r, name=f"tree-{label}", pin=False); x = l.start(); job = k.CreateJobObjectW(None, None); assert k.AssignProcessToJobObject(job, x.h); x.new()
        x.turn([[{"call": "bash", "args": {"command": "true"}}], [{"text": "ok"}]]); time.sleep(1.5)
        for name, command in (("true", "true"), ("git status", "git --version; ls | wc -l")):
            (ms, n), look, scan, t = used(job), x.look(), pc.scanner(), time.perf_counter()
            for _ in range(calls): x.turn([[{"call": "bash", "args": {"command": command}}], [{"text": "ok"}]])
            t = (time.perf_counter() - t) * 1e3; (ms2, n2), own = used(job), x.since(look)
            got.setdefault((name, label), []).append(((ms2 - ms) / calls, own["cpu ms"] / calls, (n2 - n) / calls, (pc.scanner() - scan) / pc.winlab.RATE / calls, t / calls))
        x.end(); l.close()
print("| Command | Binary | CPU of the whole tree, ms | of it cielR, cycles as ms | Processes | Scanner's CPU, ms | Turn, ms |\n| --- | --- | --- | --- | --- | --- | --- |")
for (name, label), v in sorted(got.items()): print(f"| {name} | {label} |", " | ".join("%.1f (%.1f to %.1f)" % (st.median(q), min(q), max(q)) for q in zip(*v)), "|")
