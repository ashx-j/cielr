"""Why the long request takes the round trips it takes: far.py's long resume alone, with every packet and system call.
Usage: as far.py. Prints for each play when the bytes of the request left, as KB per round trip, and cielR's writes to the socket."""
import sys, os
src = open("far.py").read(); cut = src.index("alive = []; t0"); exec(src[:cut])
import collections
DIR = R / f"cap{os.getpid()}"; DIR.mkdir(); STRACE = "STRACE" in os.environ
for i in range(N):
    for b in BS[i % len(BS):] + BS[:i % len(BS)]:
        shutil.rmtree(long.home); shutil.copytree(kept, long.home); long.bin = BIN / b; pc = DIR / "p"; tr = DIR / "s"
        d = subprocess.Popen(["tcpdump", "-i", "v0", "-n", "-tt", "-l", "-S", "-s", "100", "-B", "20000", "tcp and port 443"], stdout=open(pc, "w"), stderr=subprocess.DEVNULL); time.sleep(.25)
        real = Acp.__init__; wrap = ("strace", "-f", "-ttt", "-e", "trace=sendto,sendmsg,write,writev,sendfile,splice,setsockopt", "-s", "0", "-o", str(tr)) if STRACE else ()
        x = long.start(wrap=wrap); x.sid = LONG; r = x.call("session/resume", {"sessionId": LONG, "cwd": str(long.work), "mcpServers": SERVERS})[1]; assert "result" in r; k = len(p.reqs); s = time.time(); m = time.monotonic(); r = x.ask(ASKS); ms = (p.reqs[k][0] - m) * 1e3; x.end(); time.sleep(.2); d.terminate(); d.wait()
        out, ack, segs = collections.Counter(), [], []
        for l in open(pc):
            if (g := re.match(r"([\d.]+) IP 10\.9\.0\.10\.\d+ > .*length (\d+)", l)) and int(g[2]): segs.append((float(g[1]) - s, int(g[2])))
        big = [q for q in segs]; t0 = segs[0][0]; flights, last = [], None
        for t, n in big:
            if last is None or t - last > RTT / 1e3 * .35: flights.append([round(t * 1e3), 0, t])
            flights[-1][1] += n; last = t
        print(f"{b:8} {ms:6.1f} ms  bytes out {sum(n for _, n in segs)}  flights", " ".join(f"{a}:{n / 1000:.0f}K({(e2 - e1) * 1e3:.0f})" for (a, n, e1), e2 in zip(flights, [max(t for t, _ in big if t >= f[2] and (j + 1 == len(flights) or t < flights[j + 1][2])) for j, f in enumerate(flights)])), flush=True)
        if STRACE:
            w = [(float(g[1]) - s, g[2], int(g[3])) for l in open(tr) if (g := re.match(r"\d+\s+([\d.]+) (\w+)\(.*= (\d+)$", l)) and int(g[3]) > 3000]; print("   writes", len(w), " ".join(f"{t * 1e3:.0f}:{n}" for t, c, n in w[:40]), flush=True)
shutil.rmtree(DIR); long.drop(); sh(f"ip netns del {NS}")
