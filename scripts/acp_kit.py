"""Runs ACP's conformance kit against cielR, with a fake sign-in and a fake model.

Usage: acp_kit.py <cielr binary, built with the fake-endpoint feature> [arguments of the kit]

Fails when cielR breaks a rule that holds for every agent, a row of the tier MANDATORY. The other
rows are only listed. It needs `uv`, which fetches the kit's own Python.
"""

import json
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent / "judge"))
import chatgpt

KIT = "https://github.com/agentclientprotocol/acp-tck"
COMMIT = "9ac481c8f418471fe53cc3305990cba219f8345c"  # v0.6.0
CANCELLED = "Count slowly."


class Model(chatgpt.Upstream):
    """Answers any prompt with one line, and the one the kit cancels with 20 s of text."""

    def check(self, headers, body):
        slow = CANCELLED in str(body["input"][-2:])
        return [], ["one more "] * 2000 if slow else ["Done."]


def main(binary, arguments):
    binary = Path(binary).resolve()
    version = subprocess.run([binary, "--version"], check=True, capture_output=True, text=True).stdout.split()[-1]
    model = Model()
    with tempfile.TemporaryDirectory(prefix="cielr-acp-kit-") as scratch:
        scratch = Path(scratch)
        kit, home, work = scratch / "kit", scratch / "home", scratch / "work"
        work.mkdir()
        chatgpt.sign_in(home, version)
        subprocess.run(["git", "init", "-q", kit], check=True)
        subprocess.run(["git", "-C", kit, "fetch", "-q", "--depth", "1", KIT, COMMIT], check=True)
        subprocess.run(["git", "-C", kit, "checkout", "-q", "FETCH_HEAD"], check=True)
        env = {**chatgpt.env(model), "CIELR_HOME": home, "HOME": scratch}
        report = scratch / "report.json"
        subprocess.run([
            "uv", "run", "--frozen", "--no-dev", "--project", kit, "acp-tck",
            "--agent-cwd", work, "--cancel-prompt", CANCELLED, "--report-json", report,
            *(f"--agent-env={name}={value}" for name, value in env.items()),
            *arguments, "--", binary, *chatgpt.ARGS])
        report = json.loads(report.read_text())
    broken = []
    for row in report["requirements"]:
        if row["status"] in ("FAIL", "NOT_TESTED") and row["tier"] == "MANDATORY":
            broken.append(row["id"])
        for test in row["tests"]:
            if test["status"] == "FAIL":
                print(f"\n{row['id']}, {row['tier']}: {row['text']}\n{test['message'][:2000]}")
    print(f"\nMandatory rows that fail: {', '.join(broken) or 'none'}")
    # The kit skips every row about threads when it finds no sign-in.
    return broken or report["verdict"]["blocked_by_auth"]


if __name__ == "__main__":
    sys.exit(1 if main(sys.argv[1], sys.argv[2:]) else 0)
