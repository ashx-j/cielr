"""late.py <rounds> <label>=<binary>...: when each line of a scripted stream reaches the client, against when the provider sent its event.

Each case sends a tool call of 5,000 characters at 1 piece per 5 ms. `then` replaces what follows its first 3,000 characters.
Prints the median and the largest time from the send of the last event that the client can see to its line, in ms, or "-" when no line came within 3 s.
"""
import argparse, collections, json, os, select, socket, statistics as st, subprocess, sys, time
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent))
import lab
G = 0.005
def chunk(ev): return lab.frame(ev)
def split(c, data, n, gap):
    for i in range(0, len(data), n): c.sendall(data[i:i + n]); time.sleep(gap)
class Script(lab.Model):
    """Request 1 gets `case`, request 2 a short text."""
    case = None; marks = None
    def answer(self, c, items):
        if self.case is None: return super().answer(c, items)
        case, self.case = self.case, None
        evs = list(lab.events(items, 7))
        deltas = [i for i, e in enumerate(evs) if e["type"].endswith("arguments.delta")]
        head, tail = evs[:deltas[-1] + 1], evs[deltas[-1] + 1:]
        half = evs[:deltas[0] + 500]
        mark = lambda name: self.marks.append((name, time.monotonic()))
        def play(es):
            for e in es: time.sleep(G); c.sendall(chunk(e))
        def end(): [c.sendall(chunk(e)) for e in tail[1:]]
        if case == "whole": play(head); time.sleep(G); c.sendall(chunk(tail[0])); time.sleep(.02); mark("end"); end()
        elif case == "whole, end in pieces of 700 bytes":
            play(head); data = chunk(tail[0]) + chunk(tail[1]); split(c, data[:-300], 700, .003); mark("end"); c.sendall(data[-300:]); time.sleep(G); c.sendall(chunk(tail[2]))
        elif case == "whole, a keep-alive between pieces":
            for e in head: time.sleep(G); c.sendall(chunk(e)); c.sendall(b"c\r\n: keepalive\n\r\n")
            mark("end"); end()
        elif case == "item end without the arguments":
            play(head); mark("end"); w = {**tail[1], "item": {**tail[1]["item"], "arguments": ""}}; c.sendall(chunk(w)); time.sleep(1); end()
        elif case == "error event": play(half); mark("end"); c.sendall(chunk({"type": "error", "code": "server_error", "message": "The server had an error.", "param": None}))
        elif case == "response.failed": play(half); mark("end"); c.sendall(chunk({"type": "response.failed", "response": {"id": "r7", "status": "failed", "error": {"code": "server_error", "message": "x"}}}))
        elif case == "response.incomplete": play(half); mark("end"); c.sendall(chunk({"type": "response.incomplete", "response": {"id": "r7", "status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}}}))
        elif case == "body ends, connection open": play(half); mark("end"); c.sendall(b"0\r\n\r\n")
        elif case == "connection closes": play(half); mark("end"); c.unwrap() if 0 else c.shutdown(socket.SHUT_RDWR)
        elif case == "a second call starts": play(half); mark("end"); c.sendall(chunk({**evs[1], "output_index": 1, "item_id": "x", "item": {**evs[1]["item"], "id": "x", "call_id": "cx"}})); time.sleep(1); 
        elif case == "text beside the call": play(half); mark("end"); c.sendall(chunk({"type": "response.output_text.delta", "output_index": 1, "item_id": "x", "content_index": 0, "delta": "hello"})); time.sleep(1)
CASES = ["whole", "whole, end in pieces of 700 bytes", "whole, a keep-alive between pieces", "connection closes", "item end without the arguments", "error event", "response.failed", "response.incomplete", "body ends, connection open", "a second call starts", "text beside the call"]
def play(binary, case, seed):
    lab.Model = Script
    binary, _, ms = binary.partition("@"); os.environ["QUIET_MS"] = ms or "0"
    a = argparse.Namespace(binary=binary, pace=False, prof=None, strace=None, keep=False, seed=seed, nopin=False, socket=False, smaps=None)
    l = lab.Lab(a); x = l.start(); x.new(); l.model.marks = []; l.model.case = case
    x.ask([[l.write()], [{"text": "ok"}], [{"text": "ok"}], [{"text": "ok"}]])
    lines, buf, stop, fd = [], b"", None, x.p.stdout.fileno()
    while stop is None or time.monotonic() < stop:
        if stop is None and l.model.marks: stop = l.model.marks[0][1] + 3
        if select.select([fd], [], [], .02)[0]:
            at = time.monotonic(); d = x.p.stdout.raw.read(1 << 16); buf += d or b""
            if not d: break
            *done, buf = buf.split(b"\n"); lines += [(at, t) for t in done]
    x.p.kill(); x.p.wait(); subprocess.run(["rm", "-rf", str(l.dir)])
    sent = l.model.marks[0][1]; after = [at - sent for at, _ in lines if at >= sent]
    return after[0] * 1e3 if after else None
if __name__ == "__main__":
    names = [b.split("=", 1) for b in sys.argv[2:]]
    print(f"{'':38}" + "".join(f"{n:>20}" for n, _ in names))
    for case in CASES:
        got = collections.defaultdict(list)
        for r in range(int(sys.argv[1])):
            for n, b in names: got[n].append(play(b, case, str(r)))
        def show(v): return " / ".join("-" if x is None else f"{x:.2f}" for x in (sorted(v, key=lambda x: x or 9e9)[len(v) // 2], max(v, key=lambda x: 9e9 if x is None else x)))
        print(f"{case:38}" + "".join(f"{show(got[n]):>20}" for n, _ in names), flush=True)
