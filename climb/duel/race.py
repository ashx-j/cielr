"""How often a request goes out on a kept connection that its server is just closing: plays a second
request around the moment of the close, and after work during which the close arrived."""

import collections
import concurrent.futures
import sys

from duel import SIDES, error, play, tls
from local import SERVERS, TRUST

KEPT = {"haproxy": (SERVERS["haproxy"], 3000), "nginx": (SERVERS["nginx-short"], 1000), "node": ("https://localhost:18402", None)}


def once(side, base, sleep, busy, body):
    post = {"method": "POST", "url": base + "/echo", "body": body, "size": 2000}
    records = play(side, [post, {**post, "sleep": sleep, "busy": busy}], TRUST)
    if len(records) < 2 or records[0].get("error") or "broken" in records[1]:
        return "broken"
    if records[1]["error"]:
        return "failed: " + error(records[1]).split(" | ")[-1][:60]
    return "new connection" if tls(records[1])["handshakes"] else "kept connection"


def sweep(name, body, rests, busy=0, times=12):
    base = KEPT[name][0]
    total = {side: collections.Counter() for side in SIDES}
    with concurrent.futures.ThreadPoolExecutor(24) as pool:
        jobs = [(side, rest, pool.submit(once, side, base, rest, busy, body)) for _ in range(times) for rest in rests for side in SIDES]
        by_rest = collections.defaultdict(collections.Counter)
        for side, rest, job in jobs:
            total[side][job.result()] += 1
            if job.result().startswith("failed"):
                by_rest[side][rest] += 1
    print(f"{name}, {body}, rests {rests[0]}..{rests[-1]} ms, busy {busy} ms")
    for side in SIDES:
        print(f"      {side:8}{dict(total[side])}  failed at {dict(sorted(by_rest[side].items()))}")
    sys.stdout.flush()


for body in ("whole", "stream"):
    sweep("haproxy", body, range(2994, 3008))
    sweep("nginx", body, range(994, 1008))
    sweep("haproxy", body, range(2960, 3000, 5), 45)
    sweep("nginx", body, range(960, 1000, 5), 45)
