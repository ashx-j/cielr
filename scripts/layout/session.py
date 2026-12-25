"""Plays Ciel and the model for the shipped `cielr acp --route chatgpt`, whose functions `layout.py`
notes: session.py <cielr binary> open | turns
Prints how many MiB of the binary the process held at the end of each part.

The model speaks TLS, as OpenAI does, behind a proxy the binary is told to use. The rest comes from
the judge's scenarios.
"""

import contextlib
import os
import random
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "judge"))
import run  # noqa: E402
from run import Acp, Workspace, prose, route  # noqa: E402

HOST = "api.openai.com"
MACHINES_OWN = Path("/etc/ssl/certs/ca-certificates.crt")


def certificate(folder):
    """A certificate for the model's host, and the authority cielR has to trust for it."""
    def openssl(*arguments):
        subprocess.run(["openssl", *arguments], cwd=folder, check=True, capture_output=True)
    key = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    openssl("req", "-x509", *key, "-keyout", "ca.key", "-out", "ca.pem", "-subj", "/CN=layout",
            "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign")
    openssl("req", *key, "-keyout", "host.key", "-out", "host.csr", "-subj", f"/CN={HOST}")
    (folder / "extensions").write_text(f"subjectAltName=DNS:{HOST},DNS:chatgpt.com\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
    openssl("x509", "-req", "-in", "host.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
            "-out", "host.pem", "-extfile", "extensions")
    # Among the machine's own authorities, as the user's cielR reads them.
    (folder / "authorities.pem").write_text(MACHINES_OWN.read_text() + (folder / "ca.pem").read_text())


class Proxy:
    """An HTTPS proxy that ends the TLS itself and sends every request on to the upstream."""

    def __init__(self, folder):
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.load_cert_chain(folder / "host.pem", folder / "host.key")
        self.context.set_alpn_protocols(["http/1.1"])
        self.authorities = folder / "authorities.pem"
        self.clients = []
        self.server = socket.create_server(("127.0.0.1", 0))

    def env(self, upstream):
        self.upstream = upstream.server.server_port
        threading.Thread(target=self.accept, daemon=True).start()
        return {"HTTPS_PROXY": f"http://127.0.0.1:{self.server.getsockname()[1]}", "SSL_CERT_FILE": str(self.authorities)}

    def accept(self):
        while True:
            threading.Thread(target=self.serve, args=[self.server.accept()[0]], daemon=True).start()

    def serve(self, client):
        head = b""
        while b"\r\n\r\n" not in head:
            head += client.recv(4096)
        client.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
        client = self.context.wrap_socket(client, server_side=True)
        self.clients.append(client)
        server = socket.create_connection(("127.0.0.1", self.upstream))
        threading.Thread(target=self.copy, args=[server, client], daemon=True).start()
        self.copy(client, server)

    def drop(self):
        """Closes every connection, as a server does with an idle one. cielR resumes the TLS session."""
        while self.clients:
            with contextlib.suppress(OSError):
                self.clients.pop().shutdown(socket.SHUT_RDWR)

    def copy(self, source, target):
        with contextlib.suppress(OSError):
            while data := source.recv(1 << 16):
                target.sendall(data)
            target.shutdown(socket.SHUT_WR)


class Thread(Acp):
    """A thread whose prompts say who sent them, as Ciel's do."""

    def call(self, method, params):
        if method == "session/prompt":
            params = {**params, "_meta": {"cielr": {"request": {"from": "user", "text": params["prompt"][0]["text"]}}}}
        return super().call(method, params)


def show(what, acp, scratch):
    time.sleep(0.5)
    print(f"{what}: {run.tree.file_pages(acp.process.pid, scratch / 'cielr'):.2f} MiB of the binary in memory", flush=True)


def turns(scratch, proxy, work, rng, write):
    """A new thread that uses every kind of tool, then a long thread that goes on."""
    acp = Thread(scratch, route.Upstream())
    acp.initialize()
    acp.new(work.folder)
    answers = [
        ([work.grep(), ("find", {"pattern": "*.rs"}, []), ("ls", {}, [])], []),
        ([work.read(8000), work.read(24000)], []),
        ([work.edit()], []),
        ([work.write(), work.bash()], []),
        ([("todo_write", {"todos": [{"content": "Test it", "status": "in_progress"}]}, [])], []),
        ([], [write(40) for _ in range(20)]),
    ]
    acp.say(write(300), work.folder, answers)
    proxy.drop()
    acp.say("And now?", work.folder, [([work.bash()], []), ([], ["Done."])])
    show("after a turn", acp, scratch)
    acp.end()

    session, items, front = route.thread_150k(scratch / "home", work.folder, rng, write)
    acp = Thread(scratch, route.Upstream(items, front))
    acp.initialize()
    acp.resume(session, work.folder)
    acp.say(write(300), work.folder, [([work.read(10000)], []), ([], ["Read ", "it."])])
    show("long thread", acp, scratch)
    acp.end()


def main(binary, what):
    scratch = Path(tempfile.mkdtemp(prefix="cielr-layout-", dir="/dev/shm"))
    try:
        for folder in "home", "user", "work", "tls":
            (scratch / folder).mkdir()
        shutil.copy(binary, scratch / "cielr")
        certificate(scratch / "tls")
        proxy = Proxy(scratch / "tls")
        route.env = proxy.env
        rng = random.Random(1)
        write = prose(rng)
        version = subprocess.run([scratch / "cielr", "--version"], capture_output=True, text=True, check=True)
        route.sign_in(scratch / "home", version.stdout.split()[1])
        work = Workspace(scratch / "work", rng, write)
        if what == "turns":
            return turns(scratch, proxy, work, rng, write)
        acp = Thread(scratch, route.Upstream())
        acp.initialize()
        acp.new(work.folder)
        show("empty thread", acp, scratch)
        acp.end()
    finally:
        shutil.rmtree(scratch)


if __name__ == "__main__":
    main(os.path.abspath(sys.argv[1]), sys.argv[2])
