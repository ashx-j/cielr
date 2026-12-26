"""ways.py installed|portable|junction: runs commands by Git's launcher and by usr/bin/bash.exe, and prints what differs. The last 2 are a copy of Git and a junction to it next to this file."""
import concurrent.futures as cf, json, os, re, shutil, subprocess, sys, tempfile
from pathlib import Path
HERE = Path(__file__).resolve().parent; GITS = {"installed": Path(r"C:\Program Files\Git"), "portable": HERE / "Gït portable", "junction": HERE / "current"}
def system32(p): return re.fullmatch(r"(?i).:[\\/]windows[\\/]system32[\\/]?", p) is not None
def prepared(env, git):
    """The environment the launcher gives bash, from its source."""
    e = dict(env); get = lambda n: next((v for k, v in e.items() if k.upper() == n), None)
    def put(n, v):
        for k in [k for k in e if k.upper() == n]: del e[k]
        e[n] = v
    put("EXEPATH", str(git / "bin")); put("MSYSTEM", "MINGW64")
    if get("PLINK_PROTOCOL") is None: put("PLINK_PROTOCOL", "ssh")
    if get("HOME") is None:
        h = (get("HOMEDRIVE") or "") + get("HOMEPATH") if get("HOMEPATH") else None
        if h and not system32(h) and os.path.isdir(h): put("HOME", h)
        elif get("USERPROFILE"): put("HOME", get("USERPROFILE"))
    home = get("HOME"); put("PATH", f"{git}\\mingw64\\bin;{git}\\usr\\bin;" + (f"{home}\\bin;" if home is not None and len(home) + 7 < 4096 else "") + (get("PATH") or ""))
    f = git / "etc/git-bash.config"
    for line in f.read_text().splitlines() if f.exists() else ():
        if line.startswith("MSYS="): put("MSYS", line[5:] + (" " + get("MSYS") if get("MSYS") else ""))
    return e
PY = sys.executable.replace("\\", "/"); probe = "import ctypes,os,sys;k=ctypes.windll.kernel32;a=(ctypes.c_uint*64)();h=ctypes.c_uint();k.GetProcessHandleCount(-1,ctypes.byref(h));print('console',bool(k.GetConsoleWindow()),k.GetConsoleProcessList(a,64)>0,k.GetConsoleCP(),k.GetConsoleOutputCP(),'std',[k.GetFileType(k.GetStdHandle(i)) for i in (-10,-11,-12)],os.getcwd())"
COMMANDS = {"env": "env | sort", "set of cmd": "cmd //c set | sort", "folder": "pwd; pwd -W; cmd //c cd; cd ..; pwd", "shell": 'echo "$- $0 $BASH $SHLVL $SHELL $BASH_VERSION $OSTYPE"; shopt | sort; set -o; umask; ulimit -a; type -a sh',
  "programs": "for p in git node python python3 perl sh bash ssh curl vim gcc make cmd powershell find sort tar; do type -p $p || echo no $p; done", "git": "git --version; git config --list --show-origin; git rev-parse --show-toplevel; git --exec-path", "node": "node -e 'console.log(process.cwd(), process.env.HOME, process.env.MSYSTEM, process.stdout.isTTY, process.env.PATH)'",
  "python": f'"{PY}" -c "{probe}"', "python in a pipe": f'echo x | "{PY}" -c "{probe}" | cat', "scripts": "for s in ./sh.sh ./env.sh ./py.py; do $s a 'b c'; echo $?; done", "pipe": "seq 1 20000 | sort -n | tail -2 | wc -c; echo ${PIPESTATUS[@]}", "cmd": "cmd //c 'echo hi & exit 7'; echo $?; cmd /c echo hi", "login": "bash -lc 'env | sort; pwd; echo $PROFILE_SAYS'",
  "login by sh": "sh -lc 'env | sort'", "interactive": "bash -ic 'env | sort; alias' 2>&1", "exit 3": "exit 3", "exit 300": "exit 300", "exit -1": f"exec '{PY}' -c 'import os; os._exit(-1)'", "crash": f"exec '{PY}' -c 'import ctypes; ctypes.windll.kernel32.ExitProcess(0xC0000005)'", "kill -9": "kill -9 $$", "kill -TERM": "kill -TERM $$", "a trap": "trap 'echo bye' EXIT; kill -INT $$; echo after",
  "stdin": "cat; read x; echo \"[$x]\"", "both outputs": "echo a; echo b >&2; echo c; (echo d >&2)", "a child left": "(sleep 0.4; echo late) & echo first", "links": "rm -f l; ln -s sh.sh l; ls -l l | cut -c1-10; cat l | head -1; cmd //c dir l* | grep -i 'l' | wc -l", "glob and quotes": "printf '[%s]' *.sh 'a\\b' \"c:\\\\d\" /tmp /c/x; node -p 'process.argv.slice(1)' /tmp a/b 'x y'", "tmp": "echo $TMP $TEMP $TMPDIR; mktemp -u; cygpath -w /tmp / ~", "tty": "tty; stty size; chcp.com", "exec chain": "exec bash -c 'exec env | grep -c .'", "parents": "ps -f | wc -l; cat /proc/$$/ppid; cat /proc/$PPID/winexename 2>/dev/null", "locale": "locale; printf '\\u00fc\\n' | od -c; date +%Z"}
def play(way, git, env, command, at):
    git = Path(os.path.realpath(git)) if way == "prepared" else git; exe = git / ("bin/bash.exe" if way.startswith("launcher") else "usr/bin/bash.exe"); e = prepared(env, git) if way == "prepared" else env
    f = at / "c.command"; f.write_bytes(command.encode()); n = str(f).replace("\\", "/")
    try: r = subprocess.run([str(exe), "-c", f"mapfile -d '' <'{n}' && eval \"$MAPFILE\""], env=e, cwd=at, input=b"one\ntwo\n", capture_output=True, creationflags=0x08000000, timeout=40)
    except subprocess.TimeoutExpired: return ["timeout", "", ""]
    clean = lambda t: re.sub(r"tmp\.\w{10}", "tmp.X", re.sub(r"(?m)^(BASHPID|_|!.*|\d+)=.*\n", "", t.decode("utf-8", "replace"))).replace(at.name, "<at>")
    return [r.returncode, clean(r.stdout), clean(r.stderr)]
def folder(git):
    at = Path(tempfile.mkdtemp(prefix="way-", dir=HERE)); (at / "sh.sh").write_bytes(b"#!/bin/sh\necho sh \"$@\" $0; exit 4\n"); (at / "env.sh").write_bytes(b"#!/usr/bin/env bash\necho env \"$@\" $BASH\n"); (at / "py.py").write_bytes(b"#!/usr/bin/env python\nimport sys; print(sys.argv[1:])\n")
    h = at / "home"; (h / "bin").mkdir(parents=True); (h / ".bash_profile").write_bytes(b"export PROFILE_SAYS=hello\nPATH=\"$HOME/own:$PATH\"\n"); (h / ".bashrc").write_bytes(b"alias ll='ls -l'\nexport RC=1\n"); (h / "bashenv").write_bytes(b"export FROM_BASH_ENV=1\n"); return at
def envs(at):
    keep = {k: os.environ[k] for k in ("SystemRoot", "SystemDrive", "windir", "ComSpec", "PATHEXT", "ProgramFiles", "ProgramData", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE") if k in os.environ}; r = os.environ["SystemRoot"]; home = str(at / "home")
    base = keep | {"USERPROFILE": home, "TEMP": str(at), "TMP": str(at), "LOCALAPPDATA": home, "APPDATA": home, "PATH": f"C:\\Program Files\\Git\\cmd;C:\\Program Files\\nodejs;{Path(sys.executable).parent};{r}\\System32;{r};{r}\\System32\\WindowsPowerShell\\v1.0", "PYTHONUTF8": "1"}
    return {"usual": base, "HOME set": base | {"HOME": str(at / "home")}, "HOME missing": base | {"HOME": "C:\\not\\there"}, "HOME empty": base | {"HOME": ""}, "drive and path": base | {"HOMEDRIVE": str(at)[:2], "HOMEPATH": str(at / "home")[2:]}, "home in system32": base | {"HOMEDRIVE": "C:", "HOMEPATH": "\\Windows\\system32"}, "MSYSTEM is UCRT64": base | {"MSYSTEM": "UCRT64", "PLINK_PROTOCOL": "raw", "CHERE_INVOKING": "1"}, "BASH_ENV": base | {"BASH_ENV": str(at / "home/bashenv").replace("\\", "/"), "MSYS": "nonativeinnerlinks", "SHELLOPTS": "nounset"}, "no PATH": {k: v for k, v in base.items() if k != "PATH"}, "started in Git Bash": base | {"SHLVL": "1", "TERM": "xterm-256color", "HOME": str(at / "home"), "MSYSTEM": "MINGW64", "EXEPATH": "C:\\other", "ORIGINAL_PATH": "x"}, "Path in other case": {k: v for k, v in base.items() if k != "PATH"} | {"Path": base["PATH"], "home": str(at / "home")}}
def one(git_name, env_name):
    git = GITS[git_name]; at = folder(git); env = envs(at)[env_name]; out = {}
    try:
        for name, c in COMMANDS.items(): out[name] = {way: play(way, git, env, c, at) for way in ("launcher", "prepared", "plain", "launcher again")}
    finally: shutil.rmtree(at, ignore_errors=True)
    return git_name, env_name, out
if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8"); only = sys.argv[1:]; names = [(g, e) for g in GITS if g in only for e in envs(HERE)]
    with cf.ThreadPoolExecutor(5) as pool: got = list(pool.map(lambda x: one(*x), names))
    json.dump(got, open(HERE / f"ways-{only[0]}.json", "w", encoding="utf-8"), indent=1, ensure_ascii=False); n = noisy = 0; bad = []; plain = {}
    for g, e, out in got:
        for c, w in out.items():
            n += 1
            if w["launcher"] != w["launcher again"]: noisy += 1; print("unsteady by itself:", g, "|", e, "|", c); continue
            if w["launcher"] != w["prepared"]: bad.append((g, e, c, w["launcher"], w["prepared"]))
            if w["launcher"] != w["plain"]: plain.setdefault(c, []).append((g, e, w["launcher"], w["plain"]))
    def lines(a, b): x, y = "\n".join(map(str, a)).split("\n"), "\n".join(map(str, b)).split("\n"); return [f"      launcher {l[:230]}" for l in x if l not in y][:5] + [f"      direct   {l[:230]}" for l in y if l not in x][:5]
    print(f"{n} plays, {noisy} unsteady\n\nPREPARED differs in {len(bad)}")
    for g, e, c, a, b in bad[:40]: print(f"  {g} | {e} | {c}", *lines(a, b), sep="\n")
    print(f"\nPLAIN differs in {sum(map(len, plain.values()))}, by command:")
    for c, x in plain.items(): print(f"  {c}: {len(x)}", *lines(x[0][2], x[0][3])[:8], sep="\n")
