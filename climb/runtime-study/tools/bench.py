"""bench.py <folder of binaries> [--rounds n] [--events n] [--gap ms] [--only a,b] [--strace folder]

Runs the study program over each runtime in turns against a TLS server that streams 1 delta every `gap` ms.
Needs the climb lab's certificates (run climb/lab.py once). Prints medians as JSON.
"""
import argparse, json, os, re, socket, ssl, statistics, subprocess, tempfile, threading, time
from pathlib import Path
CERTS = Path.home() / ".cache/cielr-climb/certs"

class Model:
    def __init__(self, events, gap):
        self.events, self.gap, self.sent, self.before = events, gap, [], None
        self.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); self.ctx.load_cert_chain(CERTS / "s.pem", CERTS / "s.key")
        self.sock = socket.create_server(("127.0.0.1", 0)); self.at = "127.0.0.1:%d" % self.sock.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()
    def accept(self):
        while True: threading.Thread(target=self.serve, args=(self.sock.accept()[0],), daemon=True).start()
    def serve(self, c):
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); c = self.ctx.wrap_socket(c, server_side=True)
        while (got := c.recv(4096)):
            if not got.endswith(b"{}"): continue
            self.sent = []
            for i in range(self.events):
                if self.before: self.before(i)
                elif self.gap: time.sleep(self.gap)
                e = json.dumps({"type": "delta", "item_id": "i1_0", "output_index": 0, "content_index": 0, "sequence_number": i, "delta": "sigma "})
                self.sent.append(time.monotonic()); c.sendall(f"event: response.output_text.delta\ndata: {e}\n\n".encode())
            c.sendall(b'data: {"type": "done"}\n\n')

class App:
    def __init__(self, binary, model, folder, wrap=()):
        self.p = subprocess.Popen([*wrap, str(binary), model.at, str(CERTS / "ca.pem"), f"{folder}/log"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, preexec_fn=lambda: os.sched_setaffinity(0, {0}))
        self.pid = self.p.pid; assert self.line() == b"ready\n"
    def line(self): return self.p.stdout.readline()
    def ask(self, what, answer):
        self.p.stdin.write(what.encode() + b"\n"); self.p.stdin.flush(); at = []; self.lines = 0
        while True:
            l = self.line(); now = time.monotonic()
            if not l: raise SystemExit(f"ended with {self.p.wait()} in {what}")
            if l.startswith(b"error"): raise SystemExit(l)
            if l.startswith(answer.encode()): return l.decode().strip(), at
            at.append(now); self.lines = len(at)
    def cpu(self): return time.clock_gettime_ns(((~self.pid) << 3) | 2) / 1e3
    def mem(self):
        t = Path(f"/proc/{self.pid}/smaps_rollup").read_text(); g = lambda k: int(re.search(rf"^{k}:\s+(\d+)", t, re.M)[1])
        return {"rss": g("Rss"), "own": g("Anonymous"), "threads": len(os.listdir(f"/proc/{self.pid}/task"))}
    def switches(self):
        return sum(int(re.search(r"^voluntary_ctxt_switches:\s+(\d+)", Path(f"/proc/{self.pid}/task/{t}/status").read_text(), re.M)[1]) for t in os.listdir(f"/proc/{self.pid}/task"))
    def end(self): self.p.stdin.close(); assert self.p.wait(10) == 0

def one(binary, a, folder):
    m = Model(a.events, a.gap / 1000); out = {}
    x = App(binary, m, folder); out["ready_cpu_us"] = x.cpu(); time.sleep(.3)
    for k, v in x.mem().items(): out["idle_" + k] = v
    x.ask("turn", "turn"); m_sent = m.sent; c0 = x.cpu(); w0 = x.switches(); _, at = x.ask("turn", "turn"); n = a.events
    out["us_per_event"] = (x.cpu() - c0) / n; out["switches_per_event"] = (x.switches() - w0) / n
    out["delay_us"] = statistics.median((b - s) * 1e6 for s, b in zip(m.sent, at))
    for k, v in x.mem().items(): out["turn_" + k] = v
    if a.stream: x.end(); return out
    c0 = x.cpu(); [x.ask("tool", "tool") for _ in range(50)]; out["us_per_command"] = (x.cpu() - c0) / 50
    c0 = x.cpu(); w0 = x.switches(); said, _ = x.ask("jobs 4000", "jobs"); out["switches_per_job"] = (x.switches() - w0) / 4000; out["cpu_us_per_job"] = (x.cpu() - c0) / 4000; out["us_per_job"] = float(said.split()[1])
    for k, v in x.mem().items(): out["jobs_" + k] = v
    time.sleep(12)
    for k, v in x.mem().items(): out["later_" + k] = v
    said, _ = x.ask("micro", "micro"); out |= {"ns_" + k: float(v) for k, v in (w.split("=") for w in said.split()[1:])}
    x.end(); return out

def main():
    p = argparse.ArgumentParser(); p.add_argument("folder", type=Path); p.add_argument("--rounds", type=int, default=5); p.add_argument("--events", type=int, default=1000); p.add_argument("--gap", type=float, default=4); p.add_argument("--only", default="today,tuned,own,smol"); p.add_argument("--strace"); p.add_argument("--stream", action="store_true", help="only the streamed turn")
    a = p.parse_args(); names = a.only.split(",")
    with tempfile.TemporaryDirectory(dir="/dev/shm") as folder:
        if a.strace:
            for n in names:
                m = Model(300, .004); x = App(a.folder / n, m, folder, ("strace", "-f", "-ttt", "-o", f"{a.strace}/{n}.st")); x.ask("turn", "turn"); x.ask("tool", "tool"); x.ask("jobs 8", "jobs"); x.end()
            return
        runs = {n: [] for n in names}
        for i in range(a.rounds):
            for n in (names if i % 2 == 0 else names[::-1]): runs[n].append(one(a.folder / n, a, folder))
    keys = runs[names[0]][0].keys()
    print("%-22s" % "" + "".join(("%26s" if a.stream else "%12s") % n for n in names))
    for k in keys: print("%-22s" % k + "".join("%12.1f" % statistics.median(r[k] for r in runs[n]) + (" [%5.1f-%5.1f]" % (min(r[k] for r in runs[n]), max(r[k] for r in runs[n])) if a.stream else "") for n in names))
main()
