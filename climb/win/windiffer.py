"""Plays the cases of differ.py with cielr.exe on Windows, each new binary against `main`, and calls them DIFFERENT, RARE and so on as differ.py does.

Usage: windiffer.py <folder of exes> [--seeds 3] [--seed 1] [--only NAME,...] [--keep DIR]
       windiffer.py --play <exe> <case> <seed> <out>   (internal: 1 play, in a process of its own)

It runs differ.py's own source with the parts for Linux replaced (`PATCHES` and `world`). Needs a runner it may change: it trusts a test CA and
names the providers in the machine's hosts file. What is not as on Linux:
  There are no namespaces, so paths are those of the machine, and cielR sees the runner's other processes.
  A named pipe is a plain file that a script waits for, because Git Bash has pipes of its own that Python cannot write to.
  "term" ends a process at once, as Windows has no such signal, and Ctrl+Break stands in for SIGINT.
  No file has a quote or a line end in its name. Modes only know read-only. `SSL_CERT_FILE` is not for Windows, where cielR asks the system.
"""
import argparse, collections, ctypes, ctypes.wintypes as wt, faulthandler, fnmatch, json, os, pickle, re, shutil, signal, socket, struct, subprocess, sys, threading, time, types
from pathlib import Path

HERE = Path(__file__).resolve().parent
DRIVE = Path(os.environ["RUNNER_TEMP"]).drive
TMP, GIT = Path(f"{DRIVE}/tmp"), Path(os.environ["ProgramFiles"]) / "Git"
HOSTS_FILE = Path(os.environ["SystemRoot"]) / "System32/drivers/etc/hosts"
ntdll = ctypes.WinDLL("ntdll")

GATE = '#!/bin/sh\n: > "$1.here"; until [ -s "$1" ]; do sleep 0.05; done; cat "$1"\n'  # Reads what the case writes to a gate, as `cat` does from a pipe.
PATCHES = [
    ('libc = ctypes.CDLL(None, use_errno=True)', 'libc = None'),
    ('/tmp/', f'{DRIVE}/tmp/'),
    ('ROOT / "cielr"', 'ROOT / "cielr.exe"'),
    ('struct.pack("ii", 1, 0)', 'struct.pack("hh", 1, 0)'),
    ('sock.shutdown(socket.SHUT_RDWR); sock.close()', 'sock.close()'),
    ('start_new_session=True', 'creationflags=0x200'),
    ('signal.SIGINT', 'signal.CTRL_BREAK_EVENT'),
    ('put("na me/with \\"quotes\\" \'and\' $x.txt"', 'put("na me/with \'and\' $x.txt"'),
    ('put("new\\nline.txt", "needle\\n")', 'put("newline.txt", "needle\\n")'),
    ('os.fsdecode(b"bad\\xffname.txt")', '"bad\\udcffname.txt"'),
    ('os.mkfifo(WORK / "pipe"); ', 'put("pipe", ""); '),
    ('"cat gate; echo slept"', '"gate gate; echo slept"'),
    ('; os.mkfifo(WORK / "gate")', ''),
    ('os.mkfifo(WORK / f"gate{number}"); ', ''),
    ('cat gate{n}', 'gate gate{n}'),
    ('f"cat gate{number}" in [c for _, c in processes()]', '(WORK / f"gate{number}.here").exists()'),
    ('"command": "python3"', '"command": sys.executable'),
    ('if tool == "orphan" and os.fork() == 0: os.execvp("sleep", ["sleep", "300"])', 'if tool == "orphan": __import__("subprocess").Popen(["sleep", "300"])'),
]

def threads():
    """The name, the parent and the states of the threads of every process."""
    size = 1 << 20
    while True:
        buffer, need = ctypes.create_string_buffer(size), wt.ULONG()
        if ntdll.NtQuerySystemInformation(5, buffer, size, ctypes.byref(need)) == 0: break
        size = need.value + (1 << 18)
    base, data, at, out = ctypes.addressof(buffer), buffer.raw, 0, {}
    while True:
        step, count = struct.unpack_from("<II", data, at); length, = struct.unpack_from("<H", data, at + 0x38); name, pid = struct.unpack_from("<QQ", data, at + 0x40)
        out[pid] = (data[name - base:name - base + length].decode("utf-16-le", "replace").lower() if name else "", [struct.unpack_from("<I", data, at + 0x100 + 0x50 * i + 0x44)[0] for i in range(count)])
        if not step: return out
        at += step

STARTED = {"cielr.exe", "bash.exe", "sh.exe", "sleep.exe", "cat.exe", "seq.exe", "python.exe", "python3.exe", "true.exe", "nohup.exe"}  # what a case or cielR starts
def world():
    """differ.py's names, with what Windows does in another way."""
    sys.modules["fcntl"], sys.modules["termios"] = types.ModuleType("fcntl"), types.ModuleType("termios"); signal.SIGKILL = 9
    source = (HERE.parent / "differ.py").read_text(encoding="utf-8")
    for old, new in PATCHES: assert old in source, f"differ.py has no {old}"; source = source.replace(old, new)
    d = types.ModuleType("differ"); d.__file__ = str(HERE.parent / "differ.py"); sys.modules["differ"] = d; exec(compile(source, d.__file__, "exec"), d.__dict__)
    before = set(threads()); link = Path.symlink_to
    def symlink_to(self, to, target_is_directory=False): link(self, to, (self.parent / to).is_dir())
    Path.symlink_to = symlink_to
    def sleeps(a):
        """All threads wait. Nobody can ask the pipe whether it is empty: that waits for the read which the client's thread always has open."""
        return a.p.poll() is not None or all(state == 5 for state in threads().get(a.p.pid, ("", []))[1])
    d.Agent.sleeps = sleeps
    d.processes = lambda busy=None: [(pid, name) for pid, (name, _) in sorted(threads().items()) if pid not in before and name in STARTED]
    usual = d.World.environment
    def environment(self, **more):
        root = os.environ["SystemRoot"]; env = {k: os.environ[k] for k in ("SystemRoot", "SystemDrive", "windir", "ComSpec", "PATHEXT", "ProgramFiles", "ProgramData", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE") if k in os.environ}
        env |= {"USERPROFILE": str(d.USER), "APPDATA": str(d.USER / "roaming"), "LOCALAPPDATA": str(d.USER / "local"), "TEMP": str(TMP / "net/tmp"), "TMP": str(TMP / "net/tmp"), "CIELR_BASH_PATH": str(GIT / "bin/bash.exe")}
        # Windows' names have no case, so a variable a case takes away or gives in small letters goes that way too.
        return {k: v for k, v in (env | {k: v for k, v in usual(self, **more).items() if k != "PATH"} | {"PATH": f"{d.BIN};{GIT}\\usr\\bin;{GIT}\\cmd;{root}\\System32;{root}"}).items()}
    d.World.environment = environment
    begin = d.World.__init__
    def init(self, *a, **k): begin(self, *a, **k); (d.BIN / "gate").write_bytes(GATE.encode())
    d.World.__init__ = init
    listen = d.Server.listen
    def tolerant(self, port):
        try: listen(self, port)
        except OSError as e:
            if port not in (80, 443): raise
            print(f"port {port}: {e}", file=sys.stderr)
    d.Server.listen = tolerant; return d

def wipe(folder):
    """Links lead in circles, so nothing here may follow them."""
    def again(act, path, _): os.chmod(path, 0o700); act(path)
    for _ in range(50):
        if not folder.exists(): return
        subprocess.run(["cmd", "/c", "rd", "/s", "/q", "\\\\?\\" + str(folder)], capture_output=True)
        try: folder.exists() and shutil.rmtree(folder, onerror=again)
        except OSError: time.sleep(0.1)
    raise SystemExit(f"cannot remove {folder}")

def play(exe, case, seed, out):
    faulthandler.dump_traceback_later(400, exit=True)  # says where it hangs
    d = world(); (TMP / "net/tmp").mkdir(parents=True)
    for name, data in pickle.loads((HERE / "certs.pickle").read_bytes()).items(): (TMP / "net" / name).write_bytes(data)
    trace = d.play(getattr(d, "case_" + case), int(seed), Path(exe).read_bytes()); Path(out).write_bytes(pickle.dumps(trace)); d.kill_all(); sys.stdout.flush(); os._exit(0)

def prepare(d):
    for name in d.HOSTS:
        if name not in (text := HOSTS_FILE.read_text()): HOSTS_FILE.write_text(text + f"\n127.0.0.1 {name}\n")
    subprocess.run(["ipconfig", "/flushdns"], capture_output=True)
    for name in d.HOSTS: assert socket.gethostbyname(name) == "127.0.0.1", f"{name} is not this machine"
    os.environ["PATH"] = f"{GIT}\\mingw64\\bin;" + os.environ["PATH"]; files = d.certificates(); (HERE / "certs.pickle").write_bytes(pickle.dumps(files))
    TMP.mkdir(exist_ok=True); (TMP / "ca.pem").write_bytes(files["ca.pem"]); subprocess.run(["certutil", "-addstore", "-f", "Root", str(TMP / "ca.pem")], check=True, capture_output=True)

def main():
    faulthandler.dump_traceback_later(200, exit=True)
    p = argparse.ArgumentParser(); p.add_argument("folder"); p.add_argument("--seeds", type=int, default=3); p.add_argument("--seed", type=int, default=1); p.add_argument("--only", default=""); p.add_argument("--keep"); p.add_argument("--minutes", type=float, default=300); a = p.parse_args()
    d = world(); print('differ.py is patched', flush=True); prepare(d); faulthandler.cancel_dump_traceback_later(); print('ready', flush=True); sys.stdout.reconfigure(line_buffering=True, errors="backslashreplace"); began = time.monotonic()
    cases = [n[5:] for n, f in d.__dict__.items() if n.startswith("case_") and (any(fnmatch.fnmatch(n[5:], x) for x in a.only.split(",")) if a.only else not hasattr(f, "manual"))]
    new = sorted(f for f in Path(a.folder).glob("*.exe") if f.stem != "main"); count = collections.Counter(); wrong = collections.Counter(); shown = set(); size, pieces, plays = (collections.defaultdict(collections.Counter) for _ in range(3))
    def once(exe, case, seed):
        for folder in TMP / "w", TMP / "net", *(Path(f"{DRIVE}/{n}") for n in ("etc", "proc", "dev")): wipe(folder)  # Some cases write to /etc.
        out = TMP / "trace.pickle"; out.unlink(missing_ok=True)
        at = time.monotonic(); r = subprocess.run([sys.executable, __file__, "--play", str(exe), case, str(seed), str(out)], capture_output=True, text=True, errors="replace")
        if (took := time.monotonic() - at) > 60: print(f"   {case} {seed} with {exe.stem} took {took:.0f} s: {r.stderr[-3000:]}")
        trace = pickle.loads(out.read_bytes()) if out.exists() else {"broken": [f"the play ended without a trace: exit {r.returncode} {r.stderr[-1500:]}"]}
        pieces[case][exe.stem] += trace.pop(d.PIECES, 0); plays[case][exe.stem] += 1; return trace
    def problems(t): return t.get("broken", []) + [n for n in t.get("notes", []) if "broke" in n]
    for seed in range(a.seed, a.seed + a.seeds):
        for case in cases:
            if time.monotonic() - began > a.minutes * 60: print("out of time"); break
            if seed != a.seed and not a.only and hasattr(d.__dict__["case_" + case], "slow"): continue
            main_plays = [once(Path(a.folder) / "main.exe", case, seed)]
            for name, lines in main_plays[0].items(): size[case]["requests" if "requests" in name else "client lines" if name.startswith("messages") else "other lines"] += len(lines)
            size[case]["sessions"] += 1
            for n in main_plays[0].get("notes", []):
                if n not in shown: shown.add(n); print(f"NOTE seed {seed}, case {case}: {n}")
            for exe in new:
                where = f"seed {seed}, case {case}, {exe.stem}"; b = [once(exe, case, seed)]
                bad = problems(main_plays[0]) or problems(b[0]) or [n for n in main_plays[0].get("notes", []) if n.endswith("never came") and n in b[0].get("notes", [])]
                if bad: count["broken"] += 1; wrong[case, "broken"] += 1; print(f"BROKEN {where}\n{bad[0]}"); continue
                if main_plays[0] == b[0]: count["the same"] += 1; continue
                def fresh(): return [t for t in b if any(all(t.get(k) != u.get(k) for u in main_plays) for k in {*t, *main_plays[0]})]
                def more(n):
                    while len(b) < n: b.append(once(exe, case, seed))
                    while len(main_plays) < n: main_plays.append(once(Path(a.folder) / "main.exe", case, seed))
                more(d.TRIES); odd = fresh()
                if 0 < len(odd) < len(b): more(d.TRIES + 8); odd = fresh()
                label = "UNSTEADY" if not odd else "DIFFERENT" if len(odd) * 4 >= len(b) else "RARE"; count[label] += 1; wrong[case, label] += 1
                print(f"{label} {where} ({len(b)} plays each, {len(odd)} did what main never did)"); print("\n".join("  " + l for l in d.differences(main_plays[0], (odd or [t for t in b if t != main_plays[0]] or b)[0])))
                if a.keep and odd: Path(a.keep).mkdir(exist_ok=True); [(Path(a.keep) / f"{case}-{seed}-{n}.json").write_text(json.dumps(t, indent=1)) for n, t in (("main", main_plays[0]), (exe.stem, odd[0]))]
        print(f"-- seed {seed} done after {time.monotonic() - began:.0f} s: {dict(count)}")
    print("pieces of text in a play: " + "; ".join(f"{c}: " + ", ".join(f"{e} {n / plays[c][e]:.1f}" for e, n in x.items()) for c, x in pieces.items() if sum(x.values())))
    print("compared, of main: " + "; ".join(f"{c}: " + ", ".join(f"{n} {k}" for k, n in x.items()) for c, x in size.items())); print(f"{sum(count.values())} sessions: {dict(count)}"); print("by case: " + ", ".join(f"{c} {n} {label}" for (c, label), n in sorted(wrong.items())))

if __name__ == "__main__":
    if sys.argv[1] == "--play": play(*sys.argv[2:])
    else: main()
