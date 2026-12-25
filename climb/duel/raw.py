"""Plays both clients against a TLS server that does what no server does on request: key updates,
late tickets, half-closed connections, silence. It drives OpenSSL itself."""

import ctypes
import ctypes.util
import os
import socket
import struct
import sys
import threading
import time

from duel import duel, SIDES
from local import RUN, TRUST, often

ssl = ctypes.CDLL(ctypes.util.find_library("ssl") or "libssl.so.3")
for name in ("SSL_CTX_new", "TLS_server_method", "SSL_new"):
    getattr(ssl, name).restype = ctypes.c_void_p
VERSION_13, VERSION_12 = 0x304, 0x303


class Tls:
    """1 accepted connection."""

    def __init__(self, conn, version=None):
        self.conn = conn
        self.context = ctypes.c_void_p(ssl.SSL_CTX_new(ctypes.c_void_p(ssl.TLS_server_method())))
        for bound in (123, 124) if version else ():
            ssl.SSL_CTX_ctrl(self.context, bound, ctypes.c_long(version), None)
        ssl.SSL_CTX_use_certificate_chain_file(self.context, os.path.join(RUN, "cert.pem").encode())
        ssl.SSL_CTX_use_PrivateKey_file(self.context, os.path.join(RUN, "key.pem").encode(), 1)
        self.ssl = ctypes.c_void_p(ssl.SSL_new(self.context))
        ssl.SSL_set_fd(self.ssl, conn.fileno())
        if ssl.SSL_accept(self.ssl) != 1:
            raise ConnectionError("no handshake")

    def read(self):
        """A whole request with its body, None at the end."""
        got = b""
        while True:
            head, end, rest = got.partition(b"\r\n\r\n")
            if end:
                lower = head.lower()
                if b"chunked" in lower and rest.endswith(b"0\r\n\r\n"):
                    return got
                if b"content-length" in lower:
                    length = int(lower.split(b"content-length: ")[1].split(b"\r\n")[0])
                    if len(rest) >= length:
                        return got
                elif b"chunked" not in lower:
                    return got
            into = ctypes.create_string_buffer(65536)
            read = ssl.SSL_read(self.ssl, into, 65536)
            if read <= 0:
                return None
            got += into.raw[:read]

    def write(self, data):
        ssl.SSL_write(self.ssl, data, len(data))

    def ticket(self):
        ssl.SSL_new_session_ticket(self.ssl)
        ssl.SSL_do_handshake(self.ssl)

    def key_update(self, ask=True):
        ssl.SSL_key_update(self.ssl, int(ask))
        ssl.SSL_do_handshake(self.ssl)

    def renegotiate(self):
        ssl.SSL_renegotiate(self.ssl)
        ssl.SSL_do_handshake(self.ssl)

    def close_notify(self):
        ssl.SSL_shutdown(self.ssl)


def reset(conn):
    conn.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    conn.close()


class Server:
    """Runs `script(tls, connection number)` for each connection, in a thread."""

    def __init__(self, script, version=None):
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.port = self.listener.getsockname()[1]
        self.held = []
        threading.Thread(target=self.accept, args=(script, version), daemon=True).start()

    def accept(self, script, version):
        number = 0
        while True:
            conn, _ = self.listener.accept()
            conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            self.held.append(conn)
            threading.Thread(target=self.serve, args=(script, conn, version, number), daemon=True).start()
            number += 1

    def serve(self, script, conn, version, number):
        try:
            script(Tls(conn, version), number)
        except (OSError, TypeError) as error:
            print("      server:", error)


def ok(body=b"hello"):
    return b"HTTP/1.1 200 OK\r\ncontent-length: %d\r\n\r\n%s" % (len(body), body)


def chunk(body):
    return b"%x\r\n%s\r\n" % (len(body), body)


CHUNKED = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n"


def tickets_late(tls, _):
    while tls.read():
        time.sleep(0.2)
        tls.ticket()
        tls.write(CHUNKED + chunk(b"a" * 3000))
        tls.ticket()
        tls.write(chunk(b"b" * 3000) + b"0\r\n\r\n")
        time.sleep(0.1)
        tls.ticket()  # Between 2 requests, on the idle connection.
        tls.ticket()


def keys_updated(tls, _):
    while tls.read():
        tls.key_update()
        tls.write(CHUNKED + chunk(b"a" * 3000))
        tls.key_update()
        time.sleep(0.05)
        tls.write(chunk(b"b" * 3000) + b"0\r\n\r\n")
        tls.key_update(False)
        time.sleep(0.05)
        tls.key_update()


def keys_updated_often(tls, _):
    while tls.read():
        tls.write(CHUNKED)
        for _ in range(200):
            tls.key_update()
            tls.write(chunk(b"x" * 100))
        tls.write(b"0\r\n\r\n")


def renegotiates(tls, _):
    while tls.read():
        tls.write(CHUNKED + chunk(b"a" * 3000))
        tls.renegotiate()
        tls.write(chunk(b"b" * 3000) + b"0\r\n\r\n")


def answer_and(then, answer=None):
    def script(tls, _):
        while tls.read():
            tls.write(answer or ok())
            if then(tls):
                return
    return script


def close_in_order(tls):
    tls.close_notify()
    tls.conn.shutdown(socket.SHUT_WR)
    return True


def close_notify_only(tls):
    tls.close_notify()
    return True


def close_without_notify(tls):
    tls.conn.shutdown(socket.SHUT_WR)
    return True


def close_later(seconds, how):
    def then(tls):
        time.sleep(seconds)
        return how(tls)
    return then


def reset_now(tls):
    reset(tls.conn)
    return True


def one_byte_a_time(tls, _):
    while tls.read():
        for byte in ok(b"slowly") + b"":
            tls.write(bytes([byte]))
            time.sleep(0.002)


def silent_second(tls, _):
    """Answers once and then never again."""
    tls.read()
    tls.write(ok())
    while tls.read():
        pass


def dies_at_second(how):
    def script(tls, _):
        tls.read()
        tls.write(ok())
        if tls.read():
            how(tls)
    return script


def broken_off_then_ok(tls, _):
    first = b"x-step: 0" in (tls.read() or b"")
    tls.write(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\npart" if first else ok())
    if first:
        close_in_order(tls)
    else:
        tls.read()


def early_goodbye(tls, _):
    """`Connection: close`, a rest of the answer that takes long, and a close."""
    tls.read()
    tls.write(b"HTTP/1.1 200 OK\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n")
    for _ in range(5):
        time.sleep(0.2)
        tls.write(chunk(b"event\n"))
    tls.write(b"0\r\n\r\n")
    close_in_order(tls)


UNTIL_CLOSE = b"HTTP/1.1 200 OK\r\n\r\nall until the end"


def closes_write_side_early(tls, _):
    """Answers and ends its side while the client still sends, and reads the rest."""
    head = b""
    while b"\r\n\r\n" not in head:
        into = ctypes.create_string_buffer(4096)
        read = ssl.SSL_read(tls.ssl, into, 4096)
        if read <= 0:
            return
        head += into.raw[:read]
    tls.write(b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 4\r\n\r\ndone")
    tls.conn.shutdown(socket.SHUT_WR)
    into = ctypes.create_string_buffer(65536)
    while ssl.SSL_read(tls.ssl, into, 65536) > 0:
        pass


CASES = {
    "tickets that come late": (tickets_late, None),
    "key updates during and between answers": (keys_updated, None),
    "200 key updates in 1 answer": (keys_updated_often, None),
    "TLS 1.2 renegotiation": (renegotiates, VERSION_12),
    "closes in order after each answer": (answer_and(close_in_order), None),
    "close_notify, and the TCP connection stays": (answer_and(close_notify_only), None),
    "FIN without close_notify after an answer": (answer_and(close_without_notify), None),
    "RST after an answer": (answer_and(reset_now), None),
    "closes 100 ms after each answer": (answer_and(close_later(0.1, close_in_order)), None),
    "RST 100 ms after each answer": (answer_and(close_later(0.1, reset_now)), None),
    "until close, in order": (answer_and(close_in_order, UNTIL_CLOSE), None),
    "until close, close_notify only": (answer_and(close_notify_only, UNTIL_CLOSE), None),
    "until close, FIN without close_notify": (answer_and(close_without_notify, UNTIL_CLOSE), None),
    "until close, RST": (answer_and(close_later(0.1, reset_now), UNTIL_CLOSE), None),
    "until close, FIN without close_notify, TLS 1.2": (answer_and(close_without_notify, UNTIL_CLOSE), VERSION_12),
    "an answer in single bytes": (one_byte_a_time, None),
    "FIN at the second request": (dies_at_second(close_in_order), None),
    "RST at the second request": (dies_at_second(reset_now), None),
    "a body that breaks off, then a good one": (broken_off_then_ok, None),
    "connection: close during a stream": (early_goodbye, None),
    "answers and half-closes during the upload": (closes_write_side_early, None),
}


def main():
    only = sys.argv[1:]
    for name, (script, version) in CASES.items():
        if only and not any(word in name + "." for word in only):
            continue
        for body, size in (("whole", 300), ("stream", 3_000_000)):
            server = Server(script, version)
            post = {"method": "POST", "url": f"https://localhost:{server.port}/", "body": body, "size": size, "limit": 15}
            steps = [{**post, "sleep": 300, "headers": [["x-step", str(at)]]} for at in range(3)]
            often(f"{name}, {body} {size}", steps, 6)
    # Never answers the second request. The limit of the caller ends it.
    if not only:
        server = Server(silent_second)
        post = {"method": "POST", "url": f"https://localhost:{server.port}/", "body": "stream", "size": 9000, "limit": 4}
        duel("silence at the second request", [post, post, post], env=TRUST)


main()
