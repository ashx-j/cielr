"""Plays both clients through proxies that answer CONNECT in ways that real ones do or might."""

import socket
import threading
import time

from duel import duel
from local import TRUST

ANSWERS = {
    "HTTP/1.1 200 Connection established": b"HTTP/1.1 200 Connection established\r\n\r\n",
    "HTTP/1.0 200 with headers": b"HTTP/1.0 200 Connection Established\r\nProxy-Agent: Zscaler/6.3\r\nVia: 1.0 px\r\n\r\n",
    "200 without a reason": b"HTTP/1.1 200\r\n\r\n",
    "200 with content-length: 0": b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
    "200 with transfer-encoding": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
    "200 with connection: close": b"HTTP/1.1 200 OK\r\nConnection: close\r\nProxy-Connection: close\r\n\r\n",
    "200 with plain line ends": b"HTTP/1.1 200 OK\n\n",
    "100 and then 200": b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n\r\n",
    "201": b"HTTP/1.1 201 Created\r\n\r\n",
    "204": b"HTTP/1.1 204 No Content\r\n\r\n",
    "HTTP/2 200": b"HTTP/2 200 OK\r\n\r\n",
    "302 to a sign-in page": b"HTTP/1.1 302 Found\r\nLocation: http://portal/\r\nContent-Length: 0\r\n\r\n",
    "403 with a page": b"HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\n\r\nforbidden",
    "407 for NTLM": b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: NTLM\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
    "502": b"HTTP/1.1 502 Bad Gateway\r\n\r\n",
    "a header with a space in its name": b"HTTP/1.1 200 OK\r\nBad Header: x\r\n\r\n",
    "7 KB of headers": b"HTTP/1.1 200 OK\r\nx: " + b"y" * 7000 + b"\r\n\r\n",
    "9 KB of headers": b"HTTP/1.1 200 OK\r\nx: " + b"y" * 9000 + b"\r\n\r\n",
    "nothing, and a close": b"",
    "garbage": b"SSH-2.0-x\r\n",
}


def pump(source, sink):
    try:
        while data := source.recv(65536):
            sink.sendall(data)
        sink.shutdown(socket.SHUT_WR)
    except OSError:
        pass


def proxy(answer, piece, pause):
    listener = socket.create_server(("127.0.0.1", 0))

    def serve(conn):
        conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        head = b""
        while b"\r\n\r\n" not in head:
            head += conn.recv(4096) or b"\r\n\r\n"
        time.sleep(pause)
        for at in range(0, len(answer), piece):
            conn.sendall(answer[at:at + piece])
            time.sleep(0.001 if piece < 1000 else 0)
        if b" 200" not in answer or not answer:
            conn.close()
            return
        server = socket.create_connection(("localhost", 18401))
        threading.Thread(target=pump, args=(server, conn), daemon=True).start()
        pump(conn, server)

    def accept():
        while True:
            conn, _ = listener.accept()
            threading.Thread(target=serve, args=(conn,), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()
    return listener.getsockname()[1]


post = {"method": "POST", "url": "https://localhost:18401/echo", "body": "stream", "size": 100_000, "limit": 4}
for name, answer in ANSWERS.items():
    for piece in (100_000, 3):
        if len(answer) > 3000 and piece == 3:
            continue
        env = {**TRUST, "HTTPS_PROXY": f"http://127.0.0.1:{proxy(answer, piece, 0.02)}"}
        duel(f"{name}, by {piece}", [post, post], env=env)
for path, step in {"GET": {}, "POST, whole": {"method": "POST", "body": "whole", "size": 9},
                   "POST, stream": {"method": "POST", "body": "stream", "size": 9}, "MCP": {"client": "mcp"}, "HEAD": {"method": "HEAD"},
                   "DELETE": {"method": "DELETE"}}.items():
    for more in ([], [["X-Two", "a"], ["Accept", "text/plain"], ["x-two", "b"], ["user-agent", "own/1"], ["authorization", "Bearer x"]]):
        for url in ("http://localhost:18400/lines?a=b%20c d&ü=\"'<>#x", "http://us%40er:p%3Aw@localhost:18400/lines/../lines/./"):
            duel(f"what the server sees: {path} {len(more)} {url}", [{"url": url, "headers": more, **step}], env={})
