"""What holds the long request back: the kernel's own account of the connection (ss) right after it, and the window that the provider's
system offered while it went out. Usage as far.py."""
import sys, os
src = open("far.py").read(); cut = src.index("alive = []; t0"); exec(src[:cut])
import collections
if "WINDOW" in os.environ: p.sock.setsockopt(socket.SOL_SOCKET, 33, int(os.environ["WINDOW"]))
for i in range(N):
    for b in BS[i % len(BS):] + BS[:i % len(BS)]:
        shutil.rmtree(long.home); shutil.copytree(kept, long.home); long.bin = BIN / b; x = long.start(); x.sid = LONG; r = x.call("session/resume", {"sessionId": LONG, "cwd": str(long.work), "mcpServers": SERVERS})[1]; assert "result" in r
        k = len(p.reqs); m = x.write(x.prompt(ASKS)); n = x.id; seen = []
        while n not in x.answers:
            t = time.monotonic(); o = subprocess.run(["ss", "-tinmH", "dst", "10.9.0.1"], capture_output=True, text=True).stdout.replace("\n", " "); g = lambda q: (re.search(q, o) or [0, "-"])[1]
            if "cwnd" in o: seen.append((round((t - m) * 1e3), g(r"cwnd:(\d+)"), g(r"snd_wnd:(\d+)"), g(r"notsent:(\d+)"), g(r"unacked:(\d+)"), g(r"tb(\d+)"), g(r"rwnd_limited:(\S+)"), g(r"sndbuf_limited:(\S+)"), g(r"retrans:(\S+)"), g(r" (cubic|reno|bbr)")))
            time.sleep(.008)
        x.wait(n); ms = (p.reqs[k][0] - m) * 1e3; x.end(); short, last = [], None
        for q in seen:
            if q[1:6] != last and (not short or q[0] - short[-1][0] > RTT * .4): short.append(q)
            last = q[1:6]
        print(f"{b:8} {ms:6.1f} ms ", "limited by receiver", seen[-1][6], "by send buffer", seen[-1][7], "retrans", seen[-1][8], seen[-1][9], "| ms:cwnd/peer window K/not sent K/unacked/sndbuf K", " ".join(f"{q[0]}:{q[1]}/{int(q[2]) // 1000 if q[2] != '-' else '-'}/{int(q[3]) // 1000 if q[3] != '-' else 0}/{q[4]}/{int(q[5]) // 1000}" for q in short), flush=True)
long.drop(); sh(f"ip netns del {NS}")
