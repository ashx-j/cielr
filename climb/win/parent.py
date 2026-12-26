"""parent.py: CPU that starting bash costs the starting process, by both ways, and that of the looks before it."""
import ctypes, os, statistics as st, subprocess, sys, time
import ways
k = ctypes.windll.kernel32; k.GetCurrentProcess.restype = ctypes.c_void_p; k.QueryProcessCycleTime.argtypes = [ctypes.c_void_p, ctypes.c_void_p]; me = k.GetCurrentProcess()
def cyc(): n = ctypes.c_ulonglong(); k.QueryProcessCycleTime(me, ctypes.byref(n)); return n.value
t, c = time.perf_counter(), cyc()
while time.perf_counter() - t < .3: pass
rate = (cyc() - c) / 300; git = ways.GITS["installed"]; at = ways.folder(git); base = ways.envs(at)["usual"]; pre = ways.prepared(base, git); got = {}
for i in range(60):
    for way, exe, env in (("launcher", git / "bin/bash.exe", base), ("direct", git / "usr/bin/bash.exe", pre)):
        time.sleep(.01); a, b = cyc(), time.perf_counter(); p = subprocess.Popen([str(exe), "-c", "true"], env=env, cwd=at, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, creationflags=0x08000000); got.setdefault(way, []).append(((cyc() - a) / rate, (time.perf_counter() - b) * 1e3)); p.wait()
    time.sleep(.01); a, b = cyc(), time.perf_counter(); L = git / "bin/bash.exe"; os.path.realpath(L); os.stat(L); os.path.isfile(git / "usr/bin/bash.exe"); os.path.exists(git / "etc/git-bash.config"); got.setdefault("looks", []).append(((cyc() - a) / rate, (time.perf_counter() - b) * 1e3))
for w, v in got.items(): print(w, "cpu %.2f ms, time %.2f ms" % tuple(st.median(x) for x in zip(*v)))
ways.shutil.rmtree(at, ignore_errors=True)
