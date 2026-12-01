#!/usr/bin/env bash
# Prints the numbers under "Budgets" in PLAN.md for a running cielR.
# Usage: scripts/measure.sh <cielr pid>
# Start it 30 s after cielR's last activity: it counts context switches over the next 30 s.
# The memory states of the budget table come from the driver putting cielR in that state
# before this runs. A number that needs a driver not built yet prints "n/a (phase N)".
set -euo pipefail

pid="${1:?usage: scripts/measure.sh <cielr pid>}"
[[ -r "/proc/$pid/smaps_rollup" ]] || { echo "measure: no readable process $pid" >&2; exit 1; }

# Private memory of a process in MiB.
private_mib() {
  awk '/^Private_(Clean|Dirty):/ { kb += $2 } END { printf "%.2f", kb / 1024 }' "/proc/$1/smaps_rollup"
}

# Voluntary context switches summed over every thread of a process. A thread that exits
# between the glob and the read is skipped.
switches() {
  local n=0 status v
  for status in /proc/"$1"/task/*/status; do
    v=$(awk '/^voluntary_ctxt_switches:/ { print $2 }' "$status" 2>/dev/null) || continue
    n=$((n + ${v:-0}))
  done
  echo "$n"
}

# Every descendant of a process, one pid per line.
descendants() {
  local child
  for child in $(cat /proc/"$1"/task/*/children 2>/dev/null); do
    echo "$child"
    descendants "$child"
  done
}

route=$(tr '\0' ' ' <"/proc/$pid/cmdline" | sed -n 's/.*--route \([^ ]*\).*/\1/p')
echo "cielr pid $pid, route ${route:-unknown}"

echo
echo "Memory, MiB of private memory"
echo "  now: $(private_mib "$pid")"
echo "  peak RSS so far (VmHWM, includes shared pages): $(awk '/^VmHWM:/ { printf "%.2f", $2 / 1024 }' "/proc/$pid/status")"
echo "  idle cielr acp, new empty session: n/a (phase 2)"
echo "  idle, fixture thread loaded on the ChatGPT route: n/a (phase 2)"
echo "  peak while that thread sends 1 request: n/a (phase 2)"
echo "  60 s after that request: n/a (phase 2)"
if [[ "$route" == claude ]]; then
  echo "  cielr on the Claude route, next to Claude Code: $(private_mib "$pid")"
else
  echo "  cielr on the Claude route, next to Claude Code: n/a (route is not claude)"
fi

echo
echo "Claude Code"
own=()
for child in $(descendants "$pid"); do
  [[ "$(cat "/proc/$child/comm" 2>/dev/null)" == claude ]] && own+=("$child")
done
for child in "${own[@]}"; do
  echo "  pid $child PSS MiB: $(awk '/^Pss:/ { printf "%.1f", $2 / 1024 }' "/proc/$child/smaps_rollup")"
done
all=$(pgrep -cx claude || true)
echo "  processes of this cielr: ${#own[@]}, other Claude Code processes on the machine: $((all - ${#own[@]}))"
echo "  processes 10 s and 125 s after 5 threads finished a turn: n/a (phase 3)"

echo
echo "CPU"
before=$(switches "$pid")
sleep 30
[[ -d "/proc/$pid" ]] || { echo "measure: process $pid exited during the 30 s window" >&2; exit 1; }
after=$(switches "$pid")
echo "  voluntary context switches in 30 s: $((after - before))"

echo
echo "Speed, median and slowest of 20 runs"
echo "  initialize answered after spawn: n/a (phase 2)"
echo "  provider stream event to ACP update: n/a (phase 2)"
echo "  tool finished to next model request: n/a (phase 2)"
echo "  session/resume of the fixture thread, ChatGPT route: n/a (phase 2)"
echo "  first model request after prompt, Claude Code warm and cold: n/a (phase 3)"

echo
echo "Tokens"
echo "  base system prompt: n/a (phase 2)"
echo "  first request's system prompt and tool definitions: n/a (phase 2)"
