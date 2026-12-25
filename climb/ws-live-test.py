"""Plays ws-live.py against providers that agree, count otherwise, or refuse, and checks what it says and how many requests really went
out. ws-live-test.py <binary> <ws-live.py>"""
import argparse, json, os, re, subprocess, sys
from pathlib import Path
import lab

class Plan(lab.Model):
    """A model that does the tasks of ws-live.py, by the history of each request, as one with a mind of its own would."""
    kind, seen, shook = "agrees", 0, 0
    def takes(self, c):
        self.shook += 1
        if self.kind != "refuses the socket": return True
        d = json.dumps({"error": {"code": "subscription_sharing_route_not_supported", "type": "invalid_request_error", "message": "WebSocket is not supported for this sign-in."}}).encode()
        c.sendall(b"HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: %d\r\nconnection: close\r\n\r\n" % len(d) + d); c.close(); raise SystemExit
    def next(self, items, whole):
        self.seen += 1; history = json.loads(b"[" + items + b"]"); self.size = len(json.dumps(history)) // 4 + (13 if self.kind == "counts otherwise" and not whole else 0)
        if not whole and self.kind == "refuses an image" and "input_image" in json.dumps(history[-3:]): return json.dumps({"status": 400, "error": {"code": "subscription_sharing_unsupported_capability", "param": "input", "message": "An image is not supported here."}})
        if self.kind == "reaches the limit" and self.seen == 31: return json.dumps({"status": 429, "error": {"code": "subscription_sharing_usage_limit_exceeded", "message": "You have used your plan."}})
        if self.kind == "fails once" and self.seen == 3: return json.dumps({"status": 500, "error": {"code": "server_error", "message": "Try again."}})
        last = [i for i in history if i.get("type") == "function_call_output" or i.get("role") == "user"][-1]; said = json.dumps(last); words = " ".join(re.findall(r"word is (\w+)", json.dumps(history)))
        if "input_image" in said: return [{"text": f"{words}, red, blue"}]
        if "Answer with the word alone" in said: return [{"text": words}]
        found = re.findall(r"next file is ([\w.-]+\w)", said) or re.findall(r"Read ([\w.-]+\w)\.", said); return [{"call": "read", "args": {"path": found[-1]}}]
    def usage(self, usage): return {**usage, "input_tokens": self.size, "input_tokens_details": {"cached_tokens": self.size * 9 // 10}, "total_tokens": self.size + 50}

def main(binary, script):
    good = True
    def case(kind, step, expect, used=None, twice=None):
        nonlocal good
        a = argparse.Namespace(binary=binary, real=False, far=0, disk=False, pace=False, prof=None, strace=None, keep=False, seed="1", nopin=True, socket=False)
        keep, lab.Model = lab.Model, Plan
        try: l = lab.Lab(a)
        finally: lab.Model = keep
        try:
            l.model.kind = kind; home = (l.dir / "home").resolve(); status = home / "status/chatgpt.json"; status.write_text(status.read_text().replace(lab.MODEL, "gpt-6-luna"))
            if used is not None: (home / "ws-live").mkdir(); (home / "ws-live/count").write_text(f"{used} 0\n")
            env = {"HOME": str(l.dir / "user"), "CIELR_HOME": str(home), "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "HTTPS_PROXY": f"http://127.0.0.1:{l.model.port}", "SSL_CERT_FILE": str(lab.CERTS / "bundle.pem")}
            def play(expect):
                nonlocal good
                p = subprocess.run([sys.executable, script, step, str(l.bin)], env=env, capture_output=True, text=True); out = p.stdout + p.stderr; count = int((home / "ws-live/count").read_text().split()[0]) - (used or 0)
                fine = all(e in out for e in expect) and count == l.model.seen + l.model.shook; good &= fine
                print(f"== A provider that {kind}, {step}{f', {used} used before' if used is not None else ''}: {'as expected' if fine else 'NOT AS EXPECTED ' + repr(expect)}. It got {l.model.seen} requests and {l.model.shook} handshakes, the script counted {count}, exit {p.returncode}\n{out}", flush=True)
            play(expect)
            if twice: play(twice)
            log = (home / "ws-live/log").read_text().splitlines() if (home / "ws-live/log").exists() else []
            texts = {v for line in log for k, v in json.loads(line).items() if isinstance(v, str)} - {"socket", "http", "compared", "handshake", "Internal", "UsageLimit", "Overloaded", "server_error", *(f"subscription_sharing_{x}" for x in ("route_not_supported", "unsupported_capability", "usage_limit_exceeded"))}
            if texts: good = False; print(f"THE LOG HOLDS A TEXT: {texts}")
        finally: lab.shutil.rmtree(l.dir, ignore_errors=True)
    case("agrees", "step1", ["the socket: accepted", "previous_response_id: accepted", "an image: accepted", "the tokens agree on all 4"])
    case("agrees", "step2", ["the tokens agree on all 36", "HTTP: 3 of 3 tasks", "socket: 3 of 3 tasks"])
    case("counts otherwise", "step1", ["THE TOKENS DIFFER on 3 of 4", "+13 to +13"])
    case("counts otherwise", "step2", ["THE TOKENS DIFFER on 34 of 36", "+13 to +13"])
    for step in "step1", "step2": case("refuses the socket", step, ["REFUSED", "subscription_sharing_route_not_supported", "WebSocket is not supported"])
    case("refuses an image", "step1", ["REFUSED", "An image is not supported here."])
    case("reaches the limit", "step2", ["REFUSED", "usage limit is reached"], twice=["Start again with --after-reset"])
    case("fails once", "step1", ["used up", "took 10 requests"])
    case("agrees", "step1", ["used up", "160 of 160"], used=155, twice=["all 160 requests are used"])
    case("agrees", "step2", ["only 100 of 160 are left"], used=60)
    print("ALL AS EXPECTED" if good else "SOMETHING IS NOT AS EXPECTED"); sys.exit(not good)
main(*sys.argv[1:])
