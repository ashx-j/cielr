"""Plays both clients against real server software in the sandbox (`servers/up.sh`).
`local.py <group>...` or all groups: uploads early answers proxy."""

import collections
import concurrent.futures
import os
import subprocess
import sys
import time

from duel import HERE, SIDES, differences, duel, error, play, report, tls

RUN = os.path.join(HERE, "servers/run/duel")
TRUST = {"SSL_CERT_FILE": os.path.join(RUN, "ca.pem")}
SERVERS = {
    "node": "https://localhost:18401",
    "node-plain": "http://localhost:18400",
    "nginx": "https://localhost:18411",
    "nginx-plain": "http://localhost:18410",
    "nginx-unbuffered": "https://localhost:18412",
    "nginx-short": "https://localhost:18413",
    "nginx-tls12": "https://localhost:18414",
    "caddy": "https://localhost:18421",
    "haproxy": "https://localhost:18431",
    "envoy": "https://localhost:18441",
}
SIZES = {"1K": 1000, "64K": 65536, "1M": 1 << 20, "20M": 20 << 20}


def outcome(records):
    """What a user would see of a play, without times."""
    seen = []
    for record in records:
        if "broken" in record:
            seen.append(record["broken"][:60])
            continue
        seen.append(f"{record['status']} {record['length']}B {record['sha'][:4]} "
                    f"tls{len(tls(record)['handshakes'])} {error(record) or ''}".strip())
    return " / ".join(seen)


def often(name, steps, times=15, env=TRUST):
    """For what a race decides: how often each client saw what."""
    seen = {side: collections.Counter(outcome(play(side, steps, env)) for _ in range(times)) for side in SIDES}
    verdict = "same" if set(seen["own"]) == set(seen["release"]) else "DIFF"
    print(f"{verdict}  {name}")
    if verdict == "same" and len(seen["own"]) == 1:
        print(f"      both {next(iter(seen['own']))[:400]}")
    else:
        for side in SIDES:
            for what, count in seen[side].most_common(5):
                print(f"      {side:8}{count:3}x {what[:400]}")
    sys.stdout.flush()


def uploads():
    for server, base in SERVERS.items():
        for size_name, size in SIZES.items():
            for body in ("whole", "stream"):
                post = {"method": "POST", "url": base + "/echo", "body": body, "size": size}
                duel(f"{server} {body} {size_name}", [post, post], env=TRUST)
        slow = {"method": "POST", "url": base + "/echo", "body": "stream", "size": 400_000, "pause": 400}
        duel(f"{server} slow upload", [slow, slow], env=TRUST)
        expect = {"method": "POST", "url": base + "/echo", "body": "whole", "size": 5000,
                  "headers": [["expect", "100-continue"]]}
        duel(f"{server} expect", [expect, expect], env=TRUST)


def early():
    after = "/echo"
    for server, base in SERVERS.items():
        for path in ("/early?status=429", "/early?status=413&close", "/early?status=400&size=70000", "/duplex"):
            for size_name in ("1M", "20M"):
                post = {"method": "POST", "url": base + path, "body": "stream", "size": SIZES[size_name]}
                small = {"method": "POST", "url": base + after, "body": "stream", "size": 1000}
                often(f"{server} {path} {size_name}, then a small one", [post, small], 8)
        # The server's own refusals: 413 past 5 MB, a rate limit, a rule.
        for path in ("/echo", "/denied", "/limited"):
            post = {"method": "POST", "url": base + path, "body": "whole", "size": SIZES["20M"]}
            often(f"{server} {path} whole 20M", [post], 8)


ANSWERS = ["/trailers", "/trailers?size=9000", "/interim", "/until-close", "/headers?count=90&size=50",
           "/headers?count=98", "/headers?count=120&size=10", "/headers?count=5&size=6000",
           "/headers?count=50&size=1200", "/status?code=204",
           "/status?code=304", "/status?code=205", "/status?code=500", "/bytes?size=30000000", "/break", "/break?chunked",
           "/sse?pauses=0,0.5,0,1.5,0&size=5000", "/bytes?size=0", "/slow?ms=1200"]


def answers():
    for server, base in SERVERS.items():
        for path in ANSWERS:
            get = {"url": base + path, "limit": 10}
            duel(f"{server} GET {path}", [get, get], env=TRUST)
        for path in ("/bytes?size=5000", "/trailers", "/until-close"):
            head = {"url": base + path, "method": "HEAD"}
            duel(f"{server} HEAD {path}", [head, head], env=TRUST)
        duel(f"{server} reads the first 100 bytes only",
             [{"url": base + "/bytes?size=3000000", "read": 100}, {"url": base + "/echo"}], env=TRUST)
        together = {"url": base + "/slow?ms=300", "together": True}
        duel(f"{server} 5 at once, then 1", [together] * 5 + [{"url": base + "/echo"}], env=TRUST)
        # Around the moment when the server closes the kept connection.
        for rest in (0.95, 0.99, 1.0, 1.01, 2.99, 3.0, 3.01, 4.99, 5.0, 5.01):
            get = {"url": base + "/echo", "method": "POST", "body": "whole", "size": 500}
            if (rest < 2) == (server == "nginx-short") and rest < 4 or server.startswith("node") and rest > 4:
                often(f"{server} again after {rest} s", [get, {**get, "sleep": int(rest * 1000)}], 4)


def proxy():
    web = "https://localhost:18401/echo"
    post = {"method": "POST", "url": web, "body": "stream", "size": 1 << 20}
    good = "tester:p%40ss%3Aword@"
    for name, address in {
        "http proxy": f"http://{good}localhost:18451",
        "https proxy": f"https://{good}localhost:18452",
        "no sign-in": "http://localhost:18451",
        "wrong password": "http://tester:nope@localhost:18451",
        "no scheme": f"{good}localhost:18451",
        "nothing there": "http://localhost:18459",
        "socks5": "socks5://localhost:18451",
        "SOCKS5": "SOCKS5://localhost:18451",
    }.items():
        env = {**TRUST, "HTTPS_PROXY": address, "HTTP_PROXY": address}
        duel(f"{name}, https", [post, post], env=env)
        plain = {**post, "url": "http://localhost:18400/echo"}
        duel(f"{name}, http", [plain, plain], env=env)
        duel(f"{name}, what the origin sees", [{**plain, "url": "http://localhost:18400/lines", "size": 10}], env=env)
    env = {**TRUST, "HTTPS_PROXY": f"http://{good}localhost:18451"}
    duel("forbidden by the proxy", [{"url": "https://forbidden.test/"}], env=env)
    duel("a server the proxy cannot reach", [{"url": "https://localhost:18499/"}], env=env)
    duel("a name the proxy cannot find", [{"url": "https://nowhere.invalid/"}], env=env)
    duel("NO_PROXY", [post], env={**env, "NO_PROXY": "localhost"})
    duel("mcp takes no proxy", [{**post, "client": "mcp", "body": "whole"}], env={**env, "HTTPS_PROXY": "http://localhost:1"})


def both_during(name, steps, then, after):
    """Runs `then` while the plays of both clients go on side by side."""
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        plays = {side: pool.submit(play, side, steps, TRUST) for side in SIDES}
        time.sleep(after)
        subprocess.run(then, shell=True, capture_output=True, check=True)
        records = {side: played.result() for side, played in plays.items()}
    report(name, records, differences(*(records[side] for side in SIDES)))


def restart():
    sse = {"url": "/sse?pauses=" + ",".join(["0.5"] * 14), "limit": 40}
    post = {"method": "POST", "url": "/echo", "body": "stream", "size": 2000, "limit": 40}
    big = {"method": "POST", "url": "/echo", "body": "stream", "size": 4_000_000, "pause": 100, "limit": 40}
    for server in ("nginx", "caddy", "haproxy", "envoy"):
        at = lambda step, **more: {**step, "url": SERVERS[server] + step["url"], **more}
        docker = f"docker {{}} duel-{server}"
        rested = [at(post), at(post, sleep=7000), at(post)]
        both_during(f"{server} restarts between 2 requests", rested, docker.format("restart -t 1"), 1)
        both_during(f"{server} dies between 2 requests and comes back", rested,
                    docker.format("kill") + "; sleep 1; " + docker.format("start"), 1)
        both_during(f"{server} is down at the second request", [at(post), at(post, sleep=3000), at(post, sleep=6000)],
                    docker.format("stop -t 1") + "; sleep 5; " + docker.format("start"), 1)
        both_during(f"{server} dies during a stream", [at(sse), at(post, sleep=4000)],
                    docker.format("kill") + "; sleep 1; " + docker.format("start"), 3)
        both_during(f"{server} stops in order during a stream", [at(sse), at(post, sleep=9000)],
                    docker.format("stop -t 6") + "; " + docker.format("start"), 3)
        both_during(f"{server} dies during an upload", [at(big), at(post, sleep=4000)],
                    docker.format("kill") + "; sleep 1; " + docker.format("start"), 2)
    reload = "docker exec duel-nginx nginx -c /duel/nginx.conf -s reload"
    at = lambda step, **more: {**step, "url": SERVERS["nginx"] + step["url"], **more}
    both_during("nginx reads its settings anew between 2 requests", [at(post), at(post, sleep=3000), at(post)], reload, 1)
    both_during("nginx reads its settings anew during a stream", [at(sse), at(post)], reload, 3)
    both_during("nginx reads its settings anew during an upload", [at(big), at(post)], reload, 2)


def handshakes():
    """`openssl s_server` with settings that servers seldom have. It speaks HTTP/1.0."""
    made = os.path.join(RUN, "other")
    os.makedirs(made, exist_ok=True)
    keys = {
        "RSA 2048": "-newkey rsa:2048", "RSA 4096": "-newkey rsa:4096", "Ed25519": "-newkey ed25519",
        "P-384": "-newkey ec -pkeyopt ec_paramgen_curve:P-384", "P-521": "-newkey ec -pkeyopt ec_paramgen_curve:P-521",
        "RSA-PSS": "-newkey rsa-pss",
    }
    settings = {name: [] for name in keys}
    ours = [os.path.join(RUN, "cert.pem"), os.path.join(RUN, "key.pem")]
    settings |= {
        "asks for P-384, which starts the handshake anew": ["-groups", "P-384"],
        "asks for P-256 only": ["-groups", "P-256"],
        "only P-521, which neither client has": ["-groups", "P-521"],
        "only X25519MLKEM768": ["-groups", "X25519MLKEM768"],
        "10 tickets": ["-num_tickets", "10"],
        "no tickets": ["-num_tickets", "0"],
        "padded records": ["-record_padding", "4096"],
        "records of 512 bytes": ["-split_send_frag", "512", "-max_send_frag", "512"],
        "would like a certificate of the client": ["-verify", "1"],
        "needs a certificate of the client": ["-Verify", "1"],
        "TLS 1.2": ["-tls1_2"],
        "TLS 1.2, ChaCha20": ["-tls1_2", "-cipher", "ECDHE-ECDSA-CHACHA20-POLY1305"],
        "TLS 1.2, AES-CBC only": ["-tls1_2", "-cipher", "ECDHE-ECDSA-AES128-SHA"],
        "TLS 1.2, no session tickets": ["-tls1_2", "-no_ticket"],
        "TLS 1.2 without extended master secret": ["-tls1_2", "-no_ems"],
        "TLS 1.3, ChaCha20": ["-ciphersuites", "TLS_CHACHA20_POLY1305_SHA256"],
        "TLS 1.1": ["-tls1_1", "-cipher", "ALL:@SECLEVEL=0"],
        "speaks h2 only": ["-alpn", "h2"],
        "speaks http/1.1": ["-alpn", "http/1.1"],
    }
    for number, (name, options) in enumerate(settings.items()):
        cert, key = ours
        if name in keys:
            cert, key = (os.path.join(made, f"{number}-{part}.pem") for part in ("cert", "key"))
            pss = "-sigopt rsa_padding_mode:pss" if name == "RSA-PSS" else ""
            subprocess.run(f"openssl req {keys[name]} -nodes -keyout {key} -out {made}/req.pem -subj /CN=localhost {pss} && "
                           f"openssl x509 -req -in {made}/req.pem -CA {RUN}/ca.pem -CAkey {RUN}/ca-key.pem -CAcreateserial "
                           f"-CAserial {made}/serial -days 9 -extfile <(echo subjectAltName=DNS:localhost) -out {key}.leaf && "
                           f"cat {key}.leaf {RUN}/ca.pem > {cert}", shell=True, check=True, capture_output=True, executable="/bin/bash")
        server = subprocess.Popen(["openssl", "s_server", "-accept", "18490", "-www", "-quiet", "-cert", cert, "-cert_chain", cert,
                                   "-key", key, *options], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, stdin=subprocess.PIPE)
        time.sleep(0.4)
        # The page tells the session's random numbers, so only the head counts.
        duel(f"a server with {name}", [{"url": "https://localhost:18490/", "limit": 5}] * 2, body=False, env=TRUST)
        if server.poll() is not None:
            print("      the server did not run:", server.stderr.read().decode()[-200:])
        server.kill()
        server.wait()


GROUPS = {"restart": restart, "handshakes": handshakes, "uploads": uploads, "early": early, "answers": answers, "proxy": proxy}
if __name__ == "__main__":
    for group in sys.argv[1:] or GROUPS:
        print("=====", group)
        GROUPS[group]()
