"""data.py <sym binary> <out.json> <play>...: which addresses of the program's data each session reads or writes, by valgrind."""
import json, re, shutil, subprocess, sys, tempfile, time
from pathlib import Path
b, out, *plays = sys.argv[1:]; b = Path(b).resolve(); D = Path(tempfile.mkdtemp()); secs = []; res = {}
for l in subprocess.run(["readelf", "-SW", b], capture_output=True, text=True).stdout.splitlines():
    m = re.match(r"\s*\[\s*\d+\]\s+(\S+)\s+\S+\s+(\w+)\s+(\w+)\s+(\w+)\s+\w+\s+(\S*A\S*)", l)
    if m: secs.append((int(m[2], 16), int(m[4], 16), m[1]))
lo, hi = min(s[0] for s in secs), max(s[0] + s[1] for s in secs); L, H = f"{lo:08x}", f"{hi:08x}"
for play in plays:
    t = time.time(); log = D / "reads"; log.unlink(missing_ok=True); w = D / "cielr"
    awk = f'/^ [LSM] / && index($2, ",") == {len(L)+1} && $2 >= "{L}" && $2 < "{H}" && !seen[$1 $2]++ {{ print $1, $2 }}'
    w.write_text(f"""#!/bin/bash
[ "$1" = acp ] || exec {b} "$@"
{{ {shutil.which("valgrind")} --tool=lackey --trace-mem=yes --log-fd=9 {b} "$@" 9>&1 >&8 | awk '{awk}' >> {log}; }} 8>&1
"""); w.chmod(0o755)
    r = subprocess.run([sys.executable, "-B", Path(__file__).parent / "play.py", w, play], capture_output=True, text=True)
    got = [l.split() for l in log.read_text().splitlines()]
    res[play] = [[k, int(v.split(",")[0], 16), int(v.split(",")[1])] for k, v in got]
    print(play, len(got), "places", "exit", r.returncode, r.stderr[-600:] if r.returncode else "", f"{time.time()-t:.0f} s", flush=True)
json.dump(res, open(out, "w"))
