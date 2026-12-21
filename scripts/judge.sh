#!/usr/bin/env bash
# Decides whether a change to cielR makes it better. Run it from main's checkout, never from the
# candidate's. The rules are at the top of scripts/judge/judge.py.
#
#   scripts/judge.sh <candidate checkout or ref>   exits 0 for keep, 1 for reject, 2 for no verdict
#   scripts/judge.sh --budgets                     measures this checkout against PLAN.md's budgets
#   scripts/judge.sh --noise                       measures it against itself, writes the reference
set -euo pipefail
exec python3 "$(dirname "$0")/judge/judge.py" "$@"
