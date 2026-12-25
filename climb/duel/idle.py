"""Lets a connection to public pages rest for 65 s and then for 7 minutes, and uses it again."""

import concurrent.futures
import json
import os

from duel import SIDES, differences, play, report
from public import AGENT, LEDGER, MOST

PAGES = {
    "Cloudflare": "https://developers.cloudflare.com/robots.txt",
    "Cloudflare 2": "https://www.npmjs.com/robots.txt",
    "Fastly": "https://docs.python.org/3/robots.txt",
    "Google": "https://www.gstatic.com/generate_204",
    "CloudFront": "https://docs.aws.amazon.com/robots.txt",
    "Akamai": "https://www.microsoft.com/robots.txt",
    "nginx": "https://www.nginx.com/robots.txt",
    "GitHub": "https://docs.github.com/robots.txt",
}
ledger = json.load(open(LEDGER)) if os.path.exists(LEDGER) else {}
with concurrent.futures.ThreadPoolExecutor(16) as pool:
    plays = {}
    for name, url in PAGES.items():
        host = url.split("/")[2]
        if ledger.get(host, 0):
            continue
        ledger[host] = MOST
        get = {"url": url, "headers": [["user-agent", AGENT]], "limit": 25}
        steps = [get, {**get, "sleep": 65_000}, {**get, "sleep": 420_000}]
        plays[name] = {side: pool.submit(play, side, steps) for side in SIDES}
    json.dump(ledger, open(LEDGER, "w"), indent=1)
    for name, sides in plays.items():
        records = {side: played.result() for side, played in sides.items()}
        report(f"{name}: again after 65 s and after 7 minutes", records, differences(*(records[side] for side in SIDES), False))
