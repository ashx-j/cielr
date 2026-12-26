"""Plays `cielr ws-ping` against the strict server of the Python library `websockets` 15.0.1: ws-ping-test.py <binary> <folder of the library>.
It asks each socket every 4 s with 4 random bytes, and closes one whose answer is not those bytes within 3 s with 1011. The first socket it
ends after 40 s without a close frame, the others after 50 s with one."""
import argparse, base64, hashlib, json, os, socket, subprocess, sys, threading, time
sys.path.insert(0, sys.argv[2])
from websockets.frames import Opcode
from websockets.protocol import State
from websockets.server import ServerProtocol
import lab

class Server(lab.Model):
    count = requests = 0
    def socket(self, c, f, key):
        no, Server.count = Server.count, Server.count + 1; accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
        c.sendall(b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: " + accept + b"\r\n\r\n")
        p, lock, asked, start = ServerProtocol(state=State.OPEN), threading.Lock(), {}, time.monotonic(); at = lambda: f"{time.monotonic() - start:5.1f} s, socket {no}:"
        def out():
            for data in p.data_to_send():
                if data: c.sendall(data)
                else: c.shutdown(socket.SHUT_WR)
        def ask():
            while p.state is State.OPEN:
                time.sleep(4)
                with lock:
                    if p.state is not State.OPEN: return
                    if time.monotonic() - start > 40 and no == 0: print(at(), "ends without a close frame"); c.shutdown(2); return
                    if time.monotonic() - start > 50: p.send_close(1000, "bye"); out(); return
                    if asked: print(at(), "NO RIGHT PONG"); p.fail(1011, "keepalive ping timeout"); out(); return
                    data = os.urandom(4); asked[data] = time.monotonic(); p.send_ping(data); out()
        threading.Thread(target=ask, daemon=True).start()
        while p.state is not State.CLOSED:
            try: data = f.read1(65536)
            except OSError: break
            with lock:
                p.receive_data(data) if data else p.receive_eof()
                for e in p.events_received():
                    if e.opcode is Opcode.PONG: assert asked.pop(bytes(e.data), None), f"a pong of {e.data!r}"
                    elif e.opcode is Opcode.TEXT:
                        Server.requests += 1; print(at(), bytes(e.data).decode())
                        for ev in [{"type": "response.created"}, {"type": "response.output_text.delta", "delta": "ok"}, {"type": "response.completed"}]: p.send_text(json.dumps(ev).encode())
                try: out()
                except OSError: break
                if p.parser_exc: print(at(), "THE LIBRARY SAYS", repr(p.parser_exc))
            if not data: break

a = argparse.Namespace(binary=sys.argv[1], real=False, far=0, disk=False, pace=False, prof=None, strace=None, keep=False, seed="1", nopin=True, socket=False); lab.Model = Server; l = lab.Lab(a)
env = {"HOME": str(l.dir / "user"), "CIELR_HOME": str((l.dir / "home").resolve()), "PATH": "/usr/bin:/bin", "HTTPS_PROXY": f"http://127.0.0.1:{l.model.port}", "SSL_CERT_FILE": str(lab.CERTS / "bundle.pem")}
try:
    for run in (1, 2):
        Server.count = 0; p = subprocess.run([str(l.bin), "ws-ping"], env=env, capture_output=True, text=True, timeout=400); print(p.stdout + p.stderr, "exit", p.returncode, "requests in all", Server.requests)
finally: lab.shutil.rmtree(l.dir)
