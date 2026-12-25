"""10 minutes of server-sent events with pauses of up to 4.5 minutes, through each kind of server."""

import concurrent.futures

from duel import SIDES, differences, play, report
from local import SERVERS, TRUST

PAUSES = "0,1,30,60,270,0.5,120,100,20"


def main():
    names = [name for name in SERVERS if name not in ("nginx-short", "nginx-tls12", "node-plain")]
    with concurrent.futures.ThreadPoolExecutor(20) as pool:
        plays = {}
        for name in names:
            base = SERVERS[name]
            stream = {"method": "POST", "url": f"{base}/sse?size=300&pauses={PAUSES}", "body": "stream", "size": 20000, "limit": 700}
            steps = [stream, {"method": "POST", "url": base + "/echo", "body": "stream", "size": 1000}]
            plays[name] = {side: pool.submit(play, side, steps, TRUST) for side in SIDES}
        for name, sides in plays.items():
            records = {side: played.result() for side, played in sides.items()}
            report(f"{name}: 10 minutes of events, then a request", records, differences(*(records[side] for side in SIDES)))


main()
