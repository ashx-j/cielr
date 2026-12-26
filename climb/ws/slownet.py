"""The lab's network with a real delay: Linux itself holds every packet to and from port 443 back for half a round trip, with a path of
1,500 bytes, so TCP starts slowly as on a real line. Run under `unshare -Urmn`. NET_MS is the round trip, NET_MBIT the speed up."""
import ctypes, http.server, os, socket, struct, subprocess, sys, threading
from pathlib import Path
import lab
from lab import REAL, Tools, away
def real_network(far):
    """Moves this process, which has 1 thread yet, into a network of its own, where every name is this machine."""
    import fcntl  # Windows, where soak.py also runs, has none.
    libc = ctypes.CDLL(None, use_errno=True)
    def call(f, *a):
        if getattr(libc, f)(*a): raise OSError(ctypes.get_errno(), f"{f}: {os.strerror(ctypes.get_errno())}. Ubuntu 24.04 needs `sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`")
    call("mount", b"none", b"/", None, 1 << 18 | 1 << 14, None)  # private
    for f, t in ("resolv.conf", "/etc/resolv.conf"), ("bundle.pem", "/etc/ssl/certs/ca-certificates.crt"): call("mount", bytes(REAL / f), os.path.realpath(t).encode(), None, 1 << 12, None)
    with socket.socket() as s: fcntl.ioctl(s, 0x8914, struct.pack("16sh", b"lo", 1))
    dns = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); dns.bind(("127.0.0.1", 53))
    def names():
        while True:
            q, who = dns.recvfrom(512); end = q.index(b"\0", 12) + 5; a = q[end - 3] == 1
            dns.sendto(q[:2] + b"\x81\x80\0\1\0" + bytes([a]) + b"\0\0\0\0" + q[12:end] + (b"\xc0\x0c\0\1\0\1\0\0\0\x3c\0\4\x7f\0\0\1" if a else b""), who)
    threading.Thread(target=names, daemon=True).start()
    s = http.server.ThreadingHTTPServer(("127.0.0.1", 0 if far else 8931), Tools); s.daemon_threads = True; far and away(8931, s.server_port, far); threading.Thread(target=s.serve_forever, daemon=True).start()


    ms = float(os.environ["NET_MS"]); rate = os.environ.get("NET_MBIT")
    def tc(*a): subprocess.run(["tc", *a], check=True)
    if os.environ.get("NET_IDLE"): Path("/proc/sys/net/ipv4/tcp_slow_start_after_idle").write_text(os.environ["NET_IDLE"])
    subprocess.run(["ip", "link", "set", "lo", "mtu", "1500"], check=True)
    tc("qdisc", "add", "dev", "lo", "root", "handle", "1:", "prio", "priomap", *["0"] * 16)
    tc("qdisc", "add", "dev", "lo", "parent", "1:3", "handle", "30:", "netem", "delay", f"{ms / 2}ms", "limit", "200000", *(["rate", f"{rate}mbit"] if rate else []))
    for side in ("sport", "dport"): tc("filter", "add", "dev", "lo", "parent", "1:", "protocol", "ip", "u32", "match", "ip", side, "443", "0xffff", "flowid", "1:3")
lab.real_network = real_network
