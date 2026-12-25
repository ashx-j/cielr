"""Asks public pages once with each client: 1 connection, 2 requests. `hosts.json` lists them, and
the ledger holds the count of requests per host and client, which never goes past 3."""

import json
import os
import sys
from urllib.parse import urlsplit

from duel import HERE, SIDES, differences, play, report

AGENT = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0"
LEDGER = os.path.join(HERE, "ledger.json")
MOST = 3


def ask(name, urls, method="GET", accept="*/*", body=False, headers=()):
    ledger = json.load(open(LEDGER)) if os.path.exists(LEDGER) else {}
    host = urlsplit(urls[0]).hostname
    # A name such as example.com:5000 of badssl.com is a host of its own only by name.
    asked = ledger.get(host, 0)
    if asked + len(urls) > MOST:
        print(f"skip  {name}: {host} had {asked} requests")
        return None
    ledger[host] = asked + len(urls)
    json.dump(ledger, open(LEDGER, "w"), indent=1)
    lines = [["user-agent", AGENT], ["accept", accept], *headers]
    steps = [{"method": method, "url": url, "headers": lines, "limit": 25} for url in urls]
    records = {side: play(side, steps, timeout=90) for side in SIDES}
    found = differences(*(records[side] for side in SIDES), body)
    for step, (own, release) in enumerate(zip(*(records[side] for side in SIDES))):
        if own.get("sha") != release.get("sha"):
            found[f"{step}.body"] = [own.get("length"), release.get("length")]
    report(name, records, found)
    return {"name": name, "urls": urls, "method": method, "records": records, "found": found}


def main():
    hosts = json.load(open(sys.argv[1]))
    only = sys.argv[3:]
    with open(sys.argv[2], "a") as out:
        for host in hosts:
            if only and host["name"] not in only:
                continue
            played = ask(**host)
            if played:
                out.write(json.dumps(played) + "\n")
                out.flush()


if __name__ == "__main__":
    main()
