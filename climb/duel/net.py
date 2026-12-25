"""Plays both clients over bad networks: a network namespace of its own, joined to the servers by a
wire that this program disturbs, with a name server of its own. Runs as root in the sandbox."""

import fcntl
import os
import socket
import statistics
import struct
import subprocess
import sys
import threading
import time

from duel import SIDES, differences, duel, error, play, report, short
from local import TRUST

CLIENT, WIRE, PEER = "duelc", "duel0", "duel1"
INSIDE = ("ip", "netns", "exec", CLIENT)


def sh(command, check=True):
    done = subprocess.run(command, shell=True, capture_output=True, text=True)
    if check and done.returncode:
        raise SystemExit(f"{command}: {done.stderr}")
    return done.stdout


def firewall(verb):
    """The machine's firewall drops what comes from other networks. Ours may pass."""
    for tables in ("iptables", "ip6tables"):
        sh(f"{tables} -{verb} INPUT -i {WIRE} -j ACCEPT", False)


def down():
    firewall("D")
    sh(f"ip netns del {CLIENT}", False)
    sh(f"ip link del {WIRE}; rm -rf /etc/netns/{CLIENT}", False)


def up():
    down()
    sh(f"ip netns add {CLIENT}")
    sh(f"ip link add {WIRE} type veth peer name {PEER}")
    sh(f"ip link set {PEER} netns {CLIENT}")
    for address in ("10.231.0.1/24", "10.231.0.2/24", "10.231.0.3/24"):
        sh(f"ip addr add {address} dev {WIRE}")
    sh(f"ip -6 addr add 2001:db8:77::1/64 dev {WIRE} nodad")
    sh(f"ip link set {WIRE} up")
    firewall("I")
    inside = f"ip -n {CLIENT}"
    sh(f"{inside} link set lo up")
    sh(f"{inside} addr add 10.231.0.9/24 dev {PEER}")
    sh(f"{inside} -6 addr add 2001:db8:77::9/64 dev {PEER} nodad")
    sh(f"{inside} link set {PEER} up")
    sh(f"{inside} route add default via 10.231.0.1")
    sh(f"{inside} -6 route add default via 2001:db8:77::1")
    for protocol in ("udp", "tcp"):  # Port 53 belongs to someone else here.
        sh(f"{' '.join(INSIDE)} iptables -t nat -A OUTPUT -p {protocol} --dport 53 -j DNAT --to-destination :15353")
    # Machines that are there and say nothing.
    for dead in ("10.231.0.77", "10.231.0.78", "10.231.0.79", "2001:db8:77::77"):
        sh(f"{inside} neigh add {dead} lladdr 02:00:00:00:00:99 dev {PEER} nud permanent")
    nameservers()


def nameservers(*servers, search=""):
    os.makedirs(f"/etc/netns/{CLIENT}", exist_ok=True)
    with open(f"/etc/netns/{CLIENT}/resolv.conf", "w") as out:
        out.write("".join(f"nameserver {server}\n" for server in servers or ("10.231.0.1",)))
        out.write(search and f"search {search}\n")


def netem(rule):
    """`rule` for both directions, or none."""
    for where, wire in (("", WIRE), (f"-n {CLIENT}", PEER)):
        sh(f"tc {where} qdisc del dev {wire} root", False)
        if rule:
            sh(f"tc {where} qdisc add dev {wire} root netem {rule}")


# ---- The name server

GOOD, GOOD6 = "10.231.0.1", "2001:db8:77::1"
NAMES = {
    # name: (seconds of delay, IPv4 addresses, IPv6 addresses)
    "ok": (0, [GOOD], []),
    "both": (0, [GOOD], [GOOD6]),
    "slow2": (2, [GOOD], []),
    "slow7": (7, [GOOD], []),
    "slow12": (12, [GOOD], []),
    "dead1": (0, ["10.231.0.77", GOOD], []),
    "dead2": (0, ["10.231.0.77", "10.231.0.78", GOOD], []),
    "deadall": (0, ["10.231.0.77"], []),
    "refused1": (0, ["127.0.0.9", GOOD], []),
    "refusedall": (0, ["127.0.0.9", "127.0.0.8"], []),
    "dead6": (0, [GOOD], ["2001:db8:77::77"]),
    "only6": (0, [], [GOOD6]),
    "refused6": (0, [GOOD], ["::1"]),
    "deadboth": (0, ["10.231.0.77"], ["2001:db8:77::77"]),
    "dead4": (0, ["10.231.0.77"], [GOOD6]),
    "many": (0, [GOOD] + [f"10.231.1.{n}" for n in range(60)], []),
    "empty": (0, [], []),
    "fail": (0, None, None),
}
DELAYED6 = {"slow6": 3}


def reply(query, server, tcp):
    ident, _, _, _, _, _ = struct.unpack(">6H", query[:12])
    labels, at = [], 12
    while query[at]:
        labels.append(query[at + 1:at + 1 + query[at]].decode().lower())
        at += 1 + query[at]
    question = query[12:at + 5]
    kind = struct.unpack(">H", query[at + 1:at + 3])[0]
    name = ".".join(labels)
    code, records, cut = 3, [], False
    entry = NAMES.get(labels[0]) if name.endswith("duel.test") and "corp" not in name else None
    if labels[0] == "slow6":
        entry = (3 if kind == 28 else 0, [GOOD], [])
    if server == "10.231.0.2":  # Knows nobody.
        entry = None
    if entry:
        time.sleep(entry[0])
        if entry[1] is None:
            code = 2
        else:
            code = 0
            records = [socket.inet_pton(socket.AF_INET, a) for a in entry[1]] if kind == 1 else \
                [socket.inet_pton(socket.AF_INET6, a) for a in entry[2]] if kind == 28 else []
    if not tcp and len(records) > 25:
        records, cut = [], True
    flags = 0x8180 | code | (0x200 if cut else 0)
    out = struct.pack(">6H", ident, flags, 1, len(records), 0, 0) + question
    for record in records:
        out += b"\xc0\x0c" + struct.pack(">HHIH", kind, 1, 1, len(record)) + record
    return out


def nameserver(address):
    udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp.bind((address, 15353))
    listener = socket.create_server((address, 15353))

    def datagrams():
        while True:
            query, peer = udp.recvfrom(2000)
            threading.Thread(target=lambda q=query, p=peer: udp.sendto(reply(q, address, False), p), daemon=True).start()

    def streams():
        while True:
            conn, _ = listener.accept()
            query = conn.recv(2000)
            out = reply(query[2:], address, True)
            conn.sendall(struct.pack(">H", len(out)) + out)
            conn.close()

    for serve in (datagrams, streams):
        threading.Thread(target=serve, daemon=True).start()


# ---- The groups

def at(name, path="/echo", port=18401):
    host = name if name[0].isdigit() or name[0] == "[" else name + ".duel.test"
    return f"https://{host}:{port}{path}"


def post(url, size=2000, body="stream", **more):
    return {"method": "POST", "url": url, "body": body, "size": size, **more}


def broken6():
    for name in ("both", "dead6", "refused6", "only6", "deadboth"):
        duel(f"DNS {name}", [post(at(name)), post(at(name))], env=TRUST, prefix=INSIDE)


def names():
    def both(name, steps):
        duel(name, steps, env=TRUST, prefix=INSIDE)

    for name in [*NAMES, "slow6", "unknown"]:
        both(f"DNS {name}", [post(at(name)), post(at(name))])
    for name in ("deadall", "slow12", "slow7"):
        both(f"DNS {name}, sign-in with 30 s for all", [{"url": at(name), "connect": 30}])
    nameservers("10.231.0.2", "10.231.0.1")
    both("the first name server says NXDOMAIN", [post(at("ok"))])
    nameservers("10.231.0.77", "10.231.0.1")
    both("the first name server is dead", [post(at("ok"))])
    nameservers("10.231.0.1", search="corp.test duel.test")
    both("NXDOMAIN in the first search domain", [post("https://ok:18401/echo")])
    nameservers("10.231.0.77")
    both("no name server answers", [post(at("ok"))])
    nameservers()


def spread(name, steps, times, env=None):
    """Plays the steps often, in turns, and compares how long they took."""
    seen = {side: [] for side in SIDES}
    for turn in range(times):
        for side in SIDES if turn % 2 else SIDES[::-1]:
            seen[side].append(play(side, steps, {**TRUST, **(env or {})}, INSIDE))
    print(f"      {name}")
    for side in SIDES:
        for step in range(len(steps)):
            records = [play[step] for play in seen[side] if len(play) > step and "broken" not in play[step]]
            lost = [error(record) for record in records if record["error"]]
            for what in ("connected", "first", "end", "gap"):
                times_ms = sorted(record["ms"][what] for record in records if record["ms"][what] and not record["error"])
                if times_ms:
                    cut = statistics.quantiles(times_ms, n=10) if len(times_ms) > 1 else times_ms * 9
                    print(f"        {side:8} step {step} {what:10} median {statistics.median(times_ms):8.0f}"
                          f"  p90 {cut[8]:8.0f}  max {times_ms[-1]:8.0f}")
            if lost:
                print(f"        {side:8} step {step} failed {len(lost)} of {len(records)}: {lost[:3]}")
    sys.stdout.flush()


def bad():
    get, small, big = {"url": at("ok")}, post(at("ok")), post(at("ok"), 2 << 20)
    sse = {"url": at("ok", "/sse?size=400&pauses=" + ",".join(["0.02"] * 200))}
    for name, rule, times in (
        ("nothing disturbed", "", 5),
        ("200 ms round trip", "delay 100ms", 5),
        ("200 ms with jitter, out of order", "delay 100ms 30ms reorder 10%", 8),
        ("2% loss, 200 ms", "delay 100ms loss 2%", 25),
        ("2% loss, 20 ms", "delay 10ms loss 2%", 25),
        ("10% loss, 60 ms", "delay 30ms loss 10%", 20),
        ("1 Mbit/s", "rate 1mbit delay 20ms", 3),
        ("1% damaged, 1% doubled", "delay 10ms corrupt 1% duplicate 1%", 10),
    ):
        netem(rule)
        spread(name, [small, small, big, sse], times)
    netem("delay 100ms")
    spread("200 ms, TLS 1.2 nginx", [post(at("ok", port=18414))] * 2, 5)
    spread("200 ms, resumed TLS after the server closed", [post(at("ok", port=18413)), post(at("ok", port=18413), sleep=1500)], 5)
    netem("")


def mtu():
    # Larger packets vanish on the way to the server, and nobody says so.
    sh(f"ip link set {WIRE} mtu 1300; ip route change 10.231.0.0/24 dev {WIRE} src 10.231.0.1 advmss 1460")
    sh(f"ethtool -K {WIRE} tso off gso off gro off; ip netns exec {CLIENT} ethtool -K {PEER} tso off gso off gro off", False)
    duel("small packets only: a small request", [post(at("ok"), 300)] * 2, env=TRUST, prefix=INSIDE)
    duel("small packets only: 200 KB", [post(at("ok"), 200_000)] * 2, env=TRUST, prefix=INSIDE)
    sh(f"ip netns exec {CLIENT} sysctl -w net.ipv4.tcp_mtu_probing=1")
    duel("small packets only, and Linux probes: 200 KB", [post(at("ok"), 200_000)] * 2, env=TRUST, prefix=INSIDE)
    sh(f"ip link set {WIRE} mtu 1500; ip route change 10.231.0.0/24 dev {WIRE} src 10.231.0.1")


def cut():
    """The wire goes silent between 2 requests or during one, and comes back or does not."""
    def silent(name, steps, after, back=None, then=None):
        records = {}
        for side in SIDES:
            timers = [threading.Timer(after, netem, ["loss 100%"])]
            timers += [threading.Timer(back, netem, [""])] if back else []
            timers += [threading.Timer(*then)] if then else []
            [timer.start() for timer in timers]
            records[side] = play(side, steps, TRUST, INSIDE)
            [timer.join() for timer in timers]
            netem("")
        report(name, records, differences(records["own"], records["release"]))

    small = post(at("ok", port=18401), limit=120)
    silent("dead between 2 requests, for good", [small, {**small, "sleep": 2000}, small], 1)
    silent("dead for 10 s between 2 requests", [small, {**small, "sleep": 2000}, small], 1, 12)
    silent("dead for 80 s while idle", [small, {**small, "sleep": 85000}], 1, 82)
    # Nothing but the end of the connection is lost, as when a router forgets it.
    kept = post(at("ok", port=18402), limit=120)
    silent("the server closed while the wire was dead", [kept, {**kept, "sleep": 6000}, kept], 0.6, 4)
    big = post(at("ok"), 3 << 20, limit=120, pause=100)
    silent("dead during an upload, for good", [big, small], 2)
    silent("dead for 8 s during an upload", [big, small], 2, 10)
    sse = {"url": at("ok", "/sse?pauses=" + ",".join(["1"] * 12)), "limit": 150}
    silent("dead during a stream, for good", [sse, small], 4)
    silent("dead for 7 s during a stream", [sse, small], 4, 11)


GROUPS = {"names": names, "broken6": broken6, "bad": bad, "mtu": mtu, "cut": cut}
if __name__ == "__main__":
    lock = open("/tmp/duel-net.lock", "w")
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    try:
        up()
        for address in ("10.231.0.1", "10.231.0.2"):
            nameserver(address)
        for group in sys.argv[1:] or GROUPS:
            print("=====", group)
            GROUPS[group]()
    finally:
        down()
