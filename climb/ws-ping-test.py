"""Plays `cielr ws-ping <binary>` against a server that answers pings, sends one by itself, and closes: ws-ping-test.py <binary>"""
import argparse, base64, hashlib, struct, subprocess, sys, threading, time
import lab

class Server(lab.Model):
    def socket(self, c, f, key):
        accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
        c.sendall(b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: " + accept + b"\r\n\r\n")
        def close(): c.sendall(b"\x88\x02\x03\xe8"); c.shutdown(2)
        threading.Timer(5, c.sendall, (b"\x89\x02hi",)).start(); threading.Timer(21, close).start()
        while len(head := f.read(2)) == 2:
            mask, data = f.read(4), f.read(head[1] & 127); data = bytes(b ^ mask[i % 4] for i, b in enumerate(data)); print("  server got", head[0] & 15, data)
            if head[0] & 15 == 9: c.sendall(bytes([0x8a, len(data)]) + data)

a = argparse.Namespace(binary=sys.argv[1], real=False, far=0, disk=False, pace=False, prof=None, strace=None, keep=False, seed="1", nopin=True, socket=False); lab.Model = Server; l = lab.Lab(a)
env = {"HOME": str(l.dir / "user"), "CIELR_HOME": str((l.dir / "home").resolve()), "PATH": "/usr/bin:/bin", "HTTPS_PROXY": f"http://127.0.0.1:{l.model.port}", "SSL_CERT_FILE": str(lab.CERTS / "bundle.pem")}
print(subprocess.run([str(l.bin), "ws-ping"], env=env, capture_output=True, text=True)); lab.shutil.rmtree(l.dir)
