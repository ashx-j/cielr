"""Gives both clients the same bytes as an answer, first a list of odd ones and then random changes of
them, and compares what each made of it and whether it used the connection again."""

import json
import random
import socket
import sys
import threading
import time

from duel import SIDES, error, headers, play

OK = b"HTTP/1.1 200 OK\r\n"
ODD = [
    OK + b"content-length: 5\r\n\r\nhello",
    b"HTTP/1.1 200\r\ncontent-length: 2\r\n\r\nok",
    b"HTTP/1.1 200 \r\ncontent-length: 2\r\n\r\nok",
    b"HTTP/1.1  200 OK\r\ncontent-length: 2\r\n\r\nok",
    b"HTTP/1.1 200 \xc3\xa4\xff\r\ncontent-length: 2\r\n\r\nok",
    b"\r\n\r\nHTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok",
    b"HTTP/1.1 200 OK\ncontent-length: 2\n\nok",
    b"HTTP/1.0 200 OK\r\ncontent-length: 2\r\n\r\nok",
    b"HTTP/1.0 200 OK\r\nconnection: keep-alive\r\ncontent-length: 2\r\n\r\nok",
    b"HTTP/1.0 200 OK\r\n\r\nuntil close",
    b"HTTP/2 200 OK\r\ncontent-length: 2\r\n\r\nok",
    b"http/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok",
    b"HTTP/1.1 999 Odd\r\ncontent-length: 2\r\n\r\nok",
    b"HTTP/1.1 600 Odd\r\ncontent-length: 2\r\n\r\nok",
    b"HTTP/1.1 101 Switching Protocols\r\nupgrade: x\r\nconnection: upgrade\r\n\r\nafter",
    b"HTTP/1.1 103 Early Hints\r\nlink: a\r\n\r\n" * 5 + OK + b"content-length: 2\r\n\r\nok",
    b"HTTP/1.1 100 Continue\r\n\r\n" + OK + b"content-length: 2\r\n\r\nok",
    b"HTTP/1.1 100 Continue\r\ncontent-length: 5\r\n\r\n" + OK + b"content-length: 2\r\n\r\nok",
    b"HTTP/1.1 199 Odd\r\n\r\n" + OK + b"content-length: 2\r\n\r\nok",
    b"HTTP/1.1 204 No Content\r\n\r\n",
    b"HTTP/1.1 204 No Content\r\ncontent-length: 5\r\n\r\nhello",
    b"HTTP/1.1 204 No Content\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
    b"HTTP/1.1 304 Not Modified\r\ncontent-length: 5\r\n\r\n",
    b"HTTP/1.1 205 Reset\r\ncontent-length: 0\r\n\r\n",
    b"HTTP/1.1 205 Reset\r\n\r\n",
    OK + b"content-length: 5\r\ncontent-length: 5\r\n\r\nhello",
    OK + b"content-length: 5, 5\r\n\r\nhello",
    OK + b"content-length: 5\r\ncontent-length: 6\r\n\r\nhello!",
    OK + b"content-length: 5,6\r\n\r\nhello!",
    OK + b"content-length: +5\r\n\r\nhello",
    OK + b"content-length: -5\r\n\r\nhello",
    OK + b"content-length: 05\r\n\r\nhello",
    OK + b"content-length:5\r\n\r\nhello",
    OK + b"content-length:   5   \r\n\r\nhello",
    OK + b"content-length: \t5\t\r\n\r\nhello",
    OK + b"content-length: \r\n\r\nhello",
    OK + b"content-length: 5 \r\nx: y\r\n\r\nhello",
    OK + b"content-length: 0x5\r\n\r\nhello",
    OK + b"content-length: 18446744073709551615\r\n\r\nhello",
    OK + b"content-length: 18446744073709551614\r\n\r\nhello",
    OK + b"content-length: 99999999999999999999\r\n\r\nhello",
    OK + b"content-length: 9223372036854775807\r\n\r\nhello",
    OK + b"content-length: 5\r\ntransfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\ncontent-length: 5\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"Transfer-Encoding: CHUNKED\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: gzip, chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked, gzip\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: identity\r\n\r\nplain",
    OK + b"transfer-encoding: identity\r\ncontent-length: 5\r\n\r\nplain",
    OK + b"transfer-encoding: chunked, chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: gzip\r\ntransfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\ntransfer-encoding: identity\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: \"chunked\"\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked;q=1\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding:\r\n\r\nplain",
    OK + b"transfer-encoding: xchunked\r\n\r\nplain",
    OK + b"transfer-encoding : chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    b"HTTP/1.0 200 OK\r\ntransfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2;a=b\r\nok\r\n0;c\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2 \r\nok\r\n0 \r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\t;x=\"\r\"\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n 2\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\nok\n0\n\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok0\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n0002\r\nok\r\n000\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n00000000000000000000000002\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\nffffffffffffffff\r\nok",
    OK + b"transfer-encoding: chunked\r\n\r\n10000000000000000\r\nok",
    OK + b"transfer-encoding: chunked\r\n\r\n2_0\r\nok",
    OK + b"transfer-encoding: chunked\r\n\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\na: b\r\nc: d\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\nnot a header\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\na: b\n\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n: b\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n" + b"a: b\r\n" * 99 + b"\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n" + b"a: b\r\n" * 101 + b"\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\na: " + b"x" * 15000 + b"\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\na: " + b"x" * 17000 + b"\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2;" + b"x" * 17000 + b"\r\nok\r\n0\r\n\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n2\r\nok\r\n",
    OK + b"transfer-encoding: chunked\r\n\r\n5\r\nok",
    OK + b"content-length: 5\r\nconnection: close\r\n\r\nhello",
    OK + b"content-length: 5\r\nconnection: Keep-Alive\r\n\r\nhello",
    OK + b"content-length: 5\r\nconnection: x, close\r\n\r\nhello",
    OK + b"content-length: 5\r\nconnection: x\r\nconnection: close\r\n\r\nhello",
    OK + b"content-length: 5\r\nconnection: \"close\"\r\n\r\nhello",
    OK + b"content-length: 5\r\nconnection: closed\r\n\r\nhello",
    OK + b"content-length: 5\r\nproxy-connection: close\r\n\r\nhello",
    OK + b"content-length: 5\r\n\r\nhello and more",
    OK + b"content-length: 5\r\n\r\nhello\r\n",
    OK + b"content-length: 5\r\n\r\nhello" + OK + b"content-length: 3\r\n\r\nbad",
    OK + b"content-length: 50\r\n\r\nshort",
    OK + b"\r\nuntil close",
    OK + b"a:b\r\nA: c\r\nset-cookie: 1\r\nb: \r\nSet-Cookie: 2\r\nc:\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x: \xff\xfe\xc3\xa4\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x: a\x00b\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x: a\x07b\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x: a\x7fb\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x: a\tb \t \r\ncontent-length: 2\r\n\r\nok",
    OK + b"x: a\r\n folded\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x: a\rb\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x y: a\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x : a\r\ncontent-length: 2\r\n\r\nok",
    OK + b": a\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x\r\ncontent-length: 2\r\n\r\nok",
    OK + b"\xc3\xa4: a\r\ncontent-length: 2\r\n\r\nok",
    OK + b"(x): a\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x: y\ncontent-length: 2\r\n\r\nok",
    OK + b"x: y\r\ncontent-length: 2\r\n\nok",
    OK + b"x: " + b"y" * 60000 + b"\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x: " + b"y" * 300000 + b"\r\ncontent-length: 2\r\n\r\nok",
    OK + b"x: " + b"y" * 430000 + b"\r\ncontent-length: 2\r\n\r\nok",
    OK + b"n" * 60000 + b": y\r\ncontent-length: 2\r\n\r\nok",
    OK + b"n" * 70000 + b": y\r\ncontent-length: 2\r\n\r\nok",
    OK + b"".join(b"x-%d: y\r\n" % n for n in range(99)) + b"content-length: 2\r\n\r\nok",
    OK + b"".join(b"x-%d: y\r\n" % n for n in range(100)) + b"content-length: 2\r\n\r\nok",
    b"", b"\r\n", b"HTTP/1.1", b"HTTP/1.1 200 OK\r\nx: y", b"garbage\r\n\r\n", b"SSH-2.0-OpenSSH_9.6\r\n",
    b"\x15\x03\x01\x00\x02\x02\x46", b"<html>no head</html>",
    b"ICY 200 OK\r\n\r\nmusic", b"HTTP/1.1 200 OK\r\r\n\r\nx",
]


class Server:
    """Answers request number n of a play with `answers[n]`, in pieces, and closes 40 ms later
    unless another request comes first."""

    def __init__(self, answers, pieces):
        self.answers, self.pieces = answers, pieces
        self.listener = socket.create_server(("127.0.0.1", 0), backlog=128)
        self.port = self.listener.getsockname()[1]
        self.reused = {}
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            conn, _ = self.listener.accept()
            conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            threading.Thread(target=self.serve, args=(conn,), daemon=True).start()

    def serve(self, conn):
        served = 0
        try:
            while True:
                conn.settimeout(0.04 if served else 5)
                request = b""
                while b"\r\n\r\n" not in request:
                    more = conn.recv(65536)
                    if not more:
                        return
                    request += more
                side, number = request.split(b" ")[1].decode().strip("/").split("/")
                self.reused[side, int(number)] = served > 0
                answer = self.answers[int(number)]
                size = self.pieces[int(number)]
                for at in range(0, len(answer), size):
                    conn.sendall(answer[at:at + size])
                    if size < len(answer):
                        time.sleep(0.0005)
                served += 1
        except OSError:
            pass
        finally:
            conn.close()


def changed(rng):
    answer = bytearray(rng.choice(ODD))
    for _ in range(rng.randint(1, 3)):
        end = min(len(answer), 200)
        at = rng.randrange(end + 1)
        match rng.randrange(6):
            case 0 if at < len(answer):
                answer[at] = rng.choice(b"\r\n \t:;,0159afz\x00\x7f\x80\xff\"")
            case 1:
                answer[at:at] = rng.choice([b"\r\n", b" ", b"\t", b"0", b",", b":", b"\r", b"\n", b"close", b"chunked", b"\xe9"])
            case 2:
                del answer[at:at + rng.randint(1, 4)]
            case 3:
                answer[at:at] = answer[at:at + rng.randint(1, 30)]
            case 4:
                line = rng.choice([b"connection: close", b"content-length: 2", b"content-length: 5", b"transfer-encoding: chunked",
                                   b"transfer-encoding: gzip", b"connection: keep-alive", b"trailer: x", b"x: y"])
                cut = answer.find(b"\r\n")
                answer[cut:cut] = b"\r\n" + line
            case 5:
                del answer[at:]
    return bytes(answer)


def compare(answers, pieces):
    seen = {}
    for side in SIDES:
        server = Server(answers, pieces)
        steps = [{"url": f"http://127.0.0.1:{server.port}/{side}/{n}", "limit": 3} for n in range(len(answers))]
        records = play(side, steps)
        time.sleep(0.05)
        seen[side] = [
            ("broken", str(record)) if "broken" in record else
            (record["status"], tuple(headers(record, True)), record["length"], record["sha"],
             (error(record) or "").replace(f":{server.port}/{side}", ""), server.reused.get((side, n)))
            for n, record in enumerate(records)
        ]
    # A connection shows its reuse at the next request.
    return [(n, own, release) for n, (own, release) in enumerate(zip(seen["own"], seen["release"])) if own != release]


def show(answer, piece, own, release):
    print(f"DIFF  {answer[:160]!r}{'...' if len(answer) > 160 else ''} ({len(answer)} bytes, by {piece})")
    for field, a, b in zip(("status", "headers", "length", "body", "error", "came on a kept connection"), own, release):
        if a != b:
            print(f"    ! {field}: own {str(a)[-260:]}  release {str(b)[-260:]}")


def main():
    rounds, seed = int(sys.argv[1]), int(sys.argv[2])
    good = OK + b"content-length: 5\r\n\r\nhello"
    # A good answer after each odd one shows whether its connection was used again.
    for piece in (1 << 20, 7):
        sample = [answer for odd in ODD for answer in (odd, good)]
        pieces = [piece if len(answer) < 3000 else 1 << 20 for answer in sample]
        for n, own, release in compare(sample, pieces):
            show(sample[n] if n % 2 == 0 else b"[after] " + sample[n - 1], pieces[n], own, release)
    print("random")
    rng, kinds, played = random.Random(seed), {}, 0
    for _ in range(rounds):
        sample = [answer for _ in range(150) for answer in (changed(rng), good)]
        pieces = [rng.choice([1 << 20, 1 << 20, 5]) if len(answer) < 2000 else 1 << 20 for answer in sample]
        played += len(sample) // 2
        for n, own, release in compare(sample, pieces):
            fields = tuple(at for at in range(6) if own[at] != release[at])
            kind = (n % 2, fields, own[0], release[0], own[4][-60:], release[4][-60:])
            kinds.setdefault(kind, []).append((sample[n] if n % 2 == 0 else b"[after] " + sample[n - 1], pieces[n], own, release))
    print(f"{played} random answers, {sum(map(len, kinds.values()))} read differently, in {len(kinds)} ways")
    for kind, cases in sorted(kinds.items(), key=lambda item: -len(item[1])):
        print(f"{len(cases)}x")
        show(*min(cases, key=lambda case: len(case[0])))


main()
