"""cost.py: time, CPU and processes of a command by both ways, started as cielR starts it."""
import ctypes, ctypes.wintypes as w, statistics as st, subprocess, time, sys, os
from pathlib import Path
import ways
k = ctypes.WinDLL("kernel32", use_last_error=True); k.CreateJobObjectW.restype = ctypes.c_void_p; k.AssignProcessToJobObject.argtypes = [ctypes.c_void_p] * 2; k.QueryInformationJobObject.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p, w.DWORD, ctypes.c_void_p]; k.CloseHandle.argtypes = [ctypes.c_void_p]
nt = ctypes.WinDLL("ntdll"); nt.NtResumeProcess.argtypes = [ctypes.c_void_p]
class Acc(ctypes.Structure): _fields_ = [("user", ctypes.c_int64), ("kernel", ctypes.c_int64), ("a", ctypes.c_int64), ("b", ctypes.c_int64), ("faults", w.DWORD), ("total", w.DWORD), ("active", w.DWORD), ("ended", w.DWORD)]
class Ext(ctypes.Structure): _fields_ = [("pad", ctypes.c_ubyte * 144)]
git = ways.GITS["installed"]; at = ways.folder(git); base = ways.envs(at)["usual"]
def run(way, command):
    env = ways.prepared(base, git) if way != "launcher" else base; exe = git / ("bin/bash.exe" if way == "launcher" else "usr/bin/bash.exe")
    job = k.CreateJobObjectW(None, None); t = time.perf_counter()
    p = subprocess.Popen([str(exe), "-c", command], env=env, cwd=at, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, creationflags=0x08000000 | 4)
    k.AssignProcessToJobObject(job, int(p._handle)); nt.NtResumeProcess(int(p._handle)); p.stdout.read(); p.wait(); ms = (time.perf_counter() - t) * 1e3
    a = Acc(); k.QueryInformationJobObject(job, 1, ctypes.byref(a), ctypes.sizeof(a), None); e = Ext(); k.QueryInformationJobObject(job, 9, ctypes.byref(e), 144, None); peak = int.from_bytes(bytes(e.pad[136:144]), "little") / 2**20; k.CloseHandle(job)
    return ms, (a.user + a.kernel) / 1e4, a.total, a.faults, peak
for c in ("true", "ls | wc -l", "git status 2>&1 | head -1", "cmd //c set"):
    got = {x: [] for x in ("launcher", "direct")}
    for i in range(25):
        for x in (list(got) if i % 2 else list(got)[::-1]): got[x].append(run(x, c))
    for x, r in got.items(): print(f"{c:28} {x:9} %.1f ms, cpu %.1f ms, %d processes, %d page faults, job peak %.1f MB" % tuple(st.median(v) for v in zip(*r)))
ways.shutil.rmtree(at, ignore_errors=True)
