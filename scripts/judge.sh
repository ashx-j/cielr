#!/usr/bin/env bash
# Decides whether a change to cielR makes it better. Run it from an up-to-date checkout of main,
# never from the candidate's. The rules are at the top of scripts/judge/judge.py, and
# reference/climb.md says how to use it in a loop.
#
#   scripts/judge.sh <checkout or ref>           judges a climb attempt
#   scripts/judge.sh --check <checkout or ref>   judges a feature: only the limits and the tests
#   scripts/judge.sh --accept <record>           after a merge, holds later changes to its gain
#   scripts/judge.sh --budgets                   prints this checkout against PLAN.md's budgets
#   scripts/judge.sh --move [--write]            measures this checkout against the reference, and
#                                                with --write makes it the new reference
#   scripts/judge.sh --noise [count] [--write]   as --move, from 6 or `count` measurements of this
#                                                checkout against itself, with new allowances
#   scripts/judge.sh --replay <record>...        what the verdicts would be on such measurements,
#                                                with memory gains of 0, 2 and 3% planted
#
# The first 2 take --reviewed for a candidate that changes how cielR is built, once someone read
# that change. Exits 0 for KEEP or PASS, 1 for REJECT, 2 for no verdict and 3 for REVIEW.
set -euo pipefail
exec python3 -B "$(dirname "$0")/judge/judge.py" "$@"
