"""Plays the same steps with src/http and with the release's reqwest, and prints where they differ."""

import json
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
BINARIES = os.path.join(HERE, "target/x86_64-unknown-linux-musl/release")
SIDES = ("own", "release")


def play(side, steps, env=None, prefix=(), timeout=900):
    """The records of `steps`. A client that crashed or hung gives 1 record that says so."""
    clean = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}
    command = [*prefix, os.path.join(BINARIES, "duel-" + side), json.dumps(steps)]
    try:
        done = subprocess.run(command, capture_output=True, text=True, timeout=timeout, env={**clean, **(env or {})})
    except subprocess.TimeoutExpired:
        return [{"broken": "hung"}]
    records = [json.loads(line) for line in done.stdout.splitlines()]
    if done.returncode:
        records.append({"broken": f"exit {done.returncode}: {done.stderr[-500:]}"})
    return records


def tls(record):
    """What the handshakes of a step agreed on. None means that a connection was used again."""
    log = record.get("log", [])
    suites = [re.search(r"TLS\w*", line)[0] for line in log if "sing ciphersuite" in line]
    return {
        "handshakes": suites,
        "alpn": sorted({line for line in log if "ALPN" in line}),
        "resumed": any("Resuming" in line for line in log),
        "alerts": [line for line in log if "lert" in line and "CloseNotify" not in line],
    }


def error(record):
    failed = record.get("error")
    return failed and (failed.get("late") or failed["says"] + " | " + failed["cause"])


# What a server makes anew for each answer.
VOLATILE = {"date", "x-request-id", "x-envoy-upstream-service-time", "content-security-policy"}


def headers(record, values):
    return [name + (f": {value}" if values and name not in VOLATILE else "") for name, value in record["headers"]]


def summary(record, body=True):
    if "broken" in record:
        return record
    seen = {"status": record["status"], "error": error(record), "headers": headers(record, body), **tls(record)}
    if body:
        seen.update(length=record["length"], sha=record["sha"])
    return seen


def differences(own, release, body=True):
    """The fields of 2 records that are not the same, as {step.field: [own, release]}."""
    found = {}
    if len(own) != len(release):
        found["steps"] = [len(own), len(release)]
    for at, (a, b) in enumerate(zip(own, release)):
        a, b = summary(a, body), summary(b, body)
        for key in {**a, **b}:
            if a.get(key) != b.get(key):
                found[f"{at}.{key}"] = [a.get(key), b.get(key)]
    return found


def duel(name, steps, body=True, env=None, prefix=(), timeout=900, quiet=False):
    records = {side: play(side, steps, env, prefix, timeout) for side in SIDES}
    found = differences(*(records[side] for side in SIDES), body)
    if not quiet:
        report(name, records, found)
    return records, found


def short(record):
    if "broken" in record:
        return record["broken"]
    ms = record["ms"]
    seen = f"{record['status']} {record['length']}B head {ms['head']} end {ms['end']} gap {ms['gap']}"
    shakes = tls(record)
    seen += f" tls {len(shakes['handshakes'])}/{int(shakes['resumed'])}"
    return seen + (f" ERROR {error(record)}" if record["error"] else "")


def report(name, records, found):
    print(f"{'DIFF' if found else 'same'}  {name}")
    for side in SIDES:
        for record in records[side][:6]:
            print(f"      {side:8}{short(record)}")
    for key, (own, release) in found.items():
        print(f"    ! {key}: own {str(own)[:300]}  release {str(release)[:300]}")
    sys.stdout.flush()
