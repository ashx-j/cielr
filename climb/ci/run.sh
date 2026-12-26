#!/bin/bash
# Measures or compares release binaries of CI runs on GitHub's runners, and prints the result.
#
#   run.sh ab <name> "main=51241728392 new=<run id>" "turn long stream+pace" [rounds]
#   run.sh differ <name> "main=51241728392 new=<run id>" [seeds per runner] [cases]
#   run.sh limits <name> "main=51241728392 new=<run id>" [rounds] [parts]
#   run.sh claude <name> <full commit id>
#   run.sh checked <name> <full commit id> ["tests differ limits"] [CI run id]
#   run.sh judge <name> <full commit id> [--check]
#   run.sh check <name> <full commit id> <full commit id of the main to compare with>
#   run.sh soak <name> "main=51241728392 new=<run id>" "life-1-2000-madvise, peak, speed, crowd, claude, win"
#   run.sh told <name> "main=51241728392 new=<run id>" [calls per tool and runner] [modes]
#   run.sh tools <name> "main=<run id>:<full commit id> new=<run id>:<full commit id>" [read,ls,write,edit,bash,find,grep]
#   run.sh win <name> "main=51241728392 new=<run id>" [rounds] [parts]
#   run.sh win <name> "main=51241728392 new=<run id>" tools|files|differ [seeds per runner][:<cases>]
#
# A binary is <label>=<CI run id>[/<artifact>[/<file>]], the artifact is `cielr` unless you name another. The base is the one labelled `main`.
# `ab` plays each scenario of lab.py `rounds` (10) times on 3 runners, in turns, and takes the median of the runners' changes.
#   `turn+real` plays a scenario as Ciel starts it: with MCP servers, no proxy, a name to resolve and the real chain's keys.
#   `start+real+far` puts the provider and Ciel's MCP server a round trip of 20 ms away, `+far=60` one of 60 ms. Measure starts and resumes so too.
# `differ` plays differ.py's cases, or those named like `steer,mcp*`, with other seeds on each of 3 runners.
# It takes several new binaries, and plays each against the first one. 10 seeds on each runner take 5 minutes for each.
# `limits` plays limits.py `rounds` (6) times on each of 3 runners and names the numbers that are worse than main's: memory peaks,
#   delays of streamed text, idle wakeups and what the first prompt after them costs, exit times, the network, the disk and what
#   is left behind. It takes about 3 minutes for each binary, main included, and more than 17 at once do not fit in memory. `parts` are some of peak,delay,exit,trace,idle.
#   A verdict needs 14 pairs, so 5 rounds or more. The header of limits.py says what each number is.
# `judge` runs the repo's judge on a runner, with `--check` for a feature. Its memory numbers hold, its CPU numbers are noisier than on the lead's machine.
# `check` runs `--check` against any commit in place of main, such as the branch that a feature stands on. It takes the judge from that commit.
#   Give the feature a layout list that fits first, or the check rejects it for the memory of the binary.
# `claude` runs all tests of a pushed commit with the real Claude Code against the fake server, which CI skips.
# `checked` builds a pushed commit with climb/heap/checked.rs around its heap, which stops the process with a backtrace on a changed
#   errno, a write after a free or past a block's end, memory that is not zero, and a free with another size or alignment. It runs
#   all tests with it, the Claude route's too, then differ.py, paths.py and blocked.py against main, and the plays of limits.py.
#   Every candidate that has src/heap.rs needs 1 clean run of it: "reports of the checks: 0" in all 3 parts, and nothing different.
#   A commit that changes behaviour differs from main. Name the CI run of the same commit, and only the checks make the difference.
# `soak` plays the named parts of climb/ci/soak.sh, long lives and memory pressure, 1 runner for each and 4 at a time.
#   `huge-always-1`, `huge-madvise-1` and `huge-never-1` count the huge pages of 1, 5 and 20 threads and say what they are in. Every level
#   needs them: no row may hold more than main. Take several binaries, such as "main=... s1=... s2=...", and 2 seeds of `always`.
#   Its parts `t-<scenario>` play trouble.py: pauses, network, cold, hang, pair, disk, meddle, sleep, clock, client and early.
# `told` counts the tool calls whose end the client hears only after the model, over pipes and sockets, on 1 and on all processors,
#   with and without a tracer. The modes are those of told.py. 300 calls of 3 binaries take about 20 minutes in all 8.
# `win` measures cielr.exe on 2 Windows runners: climb/win/winlab.py `rounds` (10) times, or some of its parts, such as start,turn,long,stream,fleet.
#   `direct10` in place of `10` plays without a proxy.
#   `tools` and `files` play climb/win/winplay.py there, `differ` those cases of differ.py that Windows can play, with climb/win/windiffer.py.
# `tools` measures 1 and 4 calls of each tool in 3 real folders, warm and cold, and splits the time of a call into steps (tool-table.py).
#   It builds every commit once more with symbols, 5 minutes each, and then plays about 25 minutes.
#   `waits-<folder>.md` in the raw results names each wait for a woken thread, `wakes-<folder>.txt` what a trip to the pool costs there.
# LAB_CLIENT=<name> names the client to cielR in all of these but `claude`, `judge` and `check`. It is Ciel (t3-code) unless you set it, and nobody when it is empty.
# The scripts are those of origin/climb/lab. LAB=<commit> takes them from another one, to try a change of them.
set -euo pipefail
mode=$1 name=$2 binaries=$3; shift 3
repo=ashx-j/cielr branch=climb-run/$name-$(date +%s)-$$  # 2 runs can start in the same second.
own=refs/climb/lab-$$  # Not FETCH_HEAD, which 2 runs at once would share.
git fetch -q origin "+climb/lab:$own"
lab=$(git rev-parse "${LAB:-$own}^{commit}")
git update-ref -d "$own"
export GIT_INDEX_FILE; GIT_INDEX_FILE=$(mktemp -u)
trap 'rm -f "$GIT_INDEX_FILE"' EXIT
git read-tree "$lab"
git rm -rqf --cached .github/workflows
job=$(git show "$lab:climb/ci/$mode.yml" | sed "s|@BINARIES@|$binaries|; s|@ONE@|${1:-}|; s|@TWO@|${2:-}|; s|^env: {|env: { LAB_CLIENT: \"${LAB_CLIENT-t3-code}\",|")
git update-index --add --cacheinfo "100644,$(git hash-object -w --stdin <<<"$job"),.github/workflows/run.yml"
commit=$(git commit-tree "$(git write-tree)" -p "$lab" -m "Run $mode for $name")
git push -q origin "$commit:refs/heads/$branch" 2>/dev/null || { echo "cannot push $branch, so nothing runs" >&2; exit 1; }
echo "started on $branch"
# Asks GitHub's API, whose 5,000 calls per hour all agents share, and waits when they are used up.
ask() { until "$@"; do sleep 300; done; }
# The run deletes its branch at its end, and asking git for that costs no API call.
while :; do left=$(git ls-remote origin "refs/heads/$branch") && [ -z "$left" ] && break; sleep 30; done
id=$(ask gh run list -R $repo --branch "$branch" --limit 1 --json databaseId -q '.[].databaseId')
echo "https://github.com/$repo/actions/runs/$id"
sleep 20
ask gh run view "$id" -R $repo --json conclusion,jobs -q '.conclusion, (.jobs[]|select(.conclusion!="success")|"\(.name) \(.conclusion)")'
out=$(mktemp -d); ask gh run download "$id" -R $repo -D "$out"
# Its recorded sessions are up to 1 GB, and stay with the run on GitHub.
[ "$mode" != differ ] || { cat "$out"/*/differ*.txt; rm -rf "$out"; echo "recorded sessions: gh run download $id -R $repo"; exit; }
echo "raw results: $out"
[ "$mode" != tools ] || { cat "$out"/*/{about,wakes,table}-*.*; exit; }
[ "$mode" != checked ] || { cat "$out"/{tests/tests,differ/differ,limits/limits}.txt 2>/dev/null || true; exit; }
cat "$out"/result/{result,judge}.txt 2>/dev/null || tail -n 40 "$out"/*/*.txt
