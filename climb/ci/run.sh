#!/bin/bash
# Measures or compares release binaries of CI runs on GitHub's runners, and prints the result.
#
#   run.sh ab <name> "main=51241728392 new=<run id>" "turn long stream+pace" [rounds]
#   run.sh differ <name> "main=51241728392 new=<run id>" [seeds per runner]
#   run.sh claude <name> <full commit id>
#   run.sh judge <name> <full commit id>
#
# A binary is <label>=<CI run id>[/<artifact>], the artifact is `cielr` unless you name another. The base is the one labelled `main`.
# `ab` plays each scenario of lab.py `rounds` (10) times on 3 runners, in turns, and takes the median of the runners' changes.
# `differ` plays differ.py's cases with other seeds on each of 3 runners.
# `judge` runs the repo's judge on a runner. Its memory numbers hold, its CPU numbers are noisier than on the lead's machine.
# `claude` runs all tests of a pushed commit with the real Claude Code against the fake server, which CI skips.
set -euo pipefail
mode=$1 name=$2 binaries=$3; shift 3
repo=ashx-j/cielr branch=climb-run/$name-$(date +%s)
git fetch -q origin climb/lab
export GIT_INDEX_FILE; GIT_INDEX_FILE=$(mktemp -u)
trap 'rm -f "$GIT_INDEX_FILE"' EXIT
git read-tree FETCH_HEAD
git rm -rq --cached .github/workflows
job=$(git show "FETCH_HEAD:climb/ci/$mode.yml" | sed "s|@BINARIES@|$binaries|; s|@ONE@|${1:-}|; s|@TWO@|${2:-}|")
git update-index --add --cacheinfo "100644,$(git hash-object -w --stdin <<<"$job"),.github/workflows/run.yml"
commit=$(git commit-tree "$(git write-tree)" -p FETCH_HEAD -m "Run $mode for $name")
git push -q origin "$commit:refs/heads/$branch"
for _ in 1 2 3 4 5; do
  sleep 12; id=$(gh run list -R $repo --branch "$branch" --limit 1 --json databaseId -q '.[].databaseId'); [ -n "$id" ] && break
done
echo "https://github.com/$repo/actions/runs/$id"
# The run deletes its branch at its end. Asking git for that costs none of the 5,000 API calls per hour that all agents share.
for ((i = 1; ; i++)); do
  sleep 30; [ -z "$(git ls-remote origin "refs/heads/$branch")" ] && break
  ((i % 20)) || [ "$(gh run view "$id" -R $repo --json status -q .status)" != completed ] || { git push -q origin --delete "$branch"; break; }
done
sleep 20
gh run view "$id" -R $repo --json conclusion,jobs -q '.conclusion, (.jobs[]|select(.conclusion!="success")|"\(.name) \(.conclusion)")'
out=$(mktemp -d); gh run download "$id" -R $repo -D "$out"; echo "raw results: $out"
cat "$out"/result/{result,judge}.txt 2>/dev/null || tail -n 40 "$out"/*/*.txt
