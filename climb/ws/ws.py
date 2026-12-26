"""What goes wrong with a WebSocket, played on 1 binary: ws.py <binary>. Prints for each case whether the turn ended well, how long it took,
and the requests it sent: W is a whole one, P one with only the new items, and the sockets that were opened. Every whole request after
a named response is compared by lab.py. The binary's name starts with `ws`, as lab.py wants. Any other name plays only the idle case."""
import argparse, json, re, sys, time
from pathlib import Path
import lab
from lab import small

def error(status, code): return json.dumps({"status": status, "error": {"type": "invalid_request_error", "code": code, "message": "no"}})
LOST, OLD, LIMIT, BUSY = error(400, "previous_response_not_found"), error(400, "websocket_connection_limit_reached"), error(429, "rate_limit_exceeded"), error(500, "server_error")
def wakes(x): return sum(int(re.search(r"^voluntary_ctxt_switches:\s+(\d+)", (t / "status").read_text(), re.M)[1]) for t in Path(f"/proc/{x.pid}/task").iterdir())

def main(binary):
    a = argparse.Namespace(binary=binary, real=False, far=0, disk=False, pace=False, prof=None, strace=None, keep=False, seed="1", nopin=False, socket=False)
    l = lab.Lab(a); m = l.model
    def play(name, before, script, after=None):
        x = l.start(); x.new(); x.turn(small(l)); before and before(x); time.sleep(.2)
        seen = m.whole, m.pieces, m.shakes; end = {}
        s, _ = x.ask(script if script else small(l))
        if after: after(x)
        try: at, r = x.wait(); end = r["stopReason"]
        except SystemExit as e: at, end = time.monotonic(), str(e)[:160]
        w, p, k = (n - o for n, o in zip((m.whole, m.pieces, m.shakes), seen))
        line = {"case": name, "end": end, "ms": round((at - s) * 1e3), "whole": w, "pieces": p, "sockets": k}
        w, p, k = m.whole, m.pieces, m.shakes; x.turn(small(l)); line["next turn"] = {"whole": m.whole - w, "pieces": m.pieces - p, "sockets": m.shakes - k}
        print(json.dumps(line), flush=True); x.end()
    two = lambda: small(l)
    def breaks():
        play("nothing", None, None)
        play("the server closes the idle socket", lambda x: (m.live.shutdown(2)), None)
        for name, how in ("the response is gone", LOST), ("the socket is 60 minutes old", OLD), ("rate limit", LIMIT), ("server error", BUSY), ("the socket closes after the request", "close"): play(name, None, [how, *two()])
        play("the socket closes after 1 word", None, ["cut"])
        def stop(x): time.sleep(.3); x.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": x.sid}}).encode() + b"\n"); x.p.stdin.flush()
        m.think = 1; play("the user stops the answer", None, [[{"text": l.text(300)}]], stop); m.think = 0
        play("compaction", lambda x: (setattr(m, "script", [[{"text": "The summary."}]]), x.ask([[{"text": "The summary."}]], text="/compact"), x.wait()), None)
    ws = Path(binary).name.startswith("ws")
    try:
        if ws: breaks()
        for secs in (0, 0.05) if ws else (0,):  # Idle, without and with a ping each 50 ms. The threads for files end after 10 s.
            x = l.start(); x.new(); x.turn(small(l)); time.sleep(12); w, c, n, end = wakes(x), x.cpu(), 0, time.monotonic() + 10
            lab.PONGS.clear()
            while time.monotonic() < end:
                time.sleep(secs or 1)
                if secs: m.live.sendall(b"\x89\x04ping"); n += 1
            time.sleep(.1); print(json.dumps({"case": f"{Path(binary).name}: 10 s idle, {n} pings", "pongs": len(lab.PONGS), "wakes": wakes(x) - w, "cpu_ms": round(x.cpu() - c, 3)}), flush=True); x.end()
    finally: lab.shutil.rmtree(l.dir, ignore_errors=True)
main(sys.argv[1])
