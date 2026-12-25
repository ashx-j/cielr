"""far.py's long thread alone, a resume and a 2nd turn, with the kernel's congestion control CC (cubic or reno). reno has no HyStart,
which in cubic can end the fast growth of a connection's window early. WINDOW=<bytes> is what the provider takes at once from the start.
Without it the provider's system finds its own window, and how fast that grows differs from one connection to the next (far-why.py)."""
import sys, os
src = open("far.py").read(); cut = src.index("alive = []; t0"); exec(src[:cut])
for ns in ("", f"ip netns exec {NS} "): sh(ns + f"sysctl -qw net.ipv4.tcp_congestion_control={os.environ['CC']}")
if "WINDOW" in os.environ: p.sock.setsockopt(socket.SOL_SOCKET, 33, int(os.environ["WINDOW"]))  # SO_RCVBUFFORCE, which the accepted connections inherit
for i in range(N):
    for b in BS[i % len(BS):] + BS[:i % len(BS)]:
        shutil.rmtree(long.home); shutil.copytree(kept, long.home); long.bin = BIN / b; s = time.monotonic(); x = resume(long, LONG); turn("resume, long", b, x, True, s); time.sleep(.35); turn("second, kept, long", b, x, False); x.end()
long.drop(); sh(f"ip netns del {NS}")
