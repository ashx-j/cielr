#!/bin/bash
# fetch.sh "<label>=<run id>[/<artifact>[/<file>]] ...": puts each binary at bin/<label>.
set -euo pipefail
mkdir -p bin
for b in $1; do
  label=${b%%=*}; IFS=/ read -r run artifact file <<<"${b#*=}"; artifact=${artifact:-cielr} dir=dl/$run-$artifact
  [ -d "$dir" ] || gh run download "$run" -R ashx-j/cielr -n "$artifact" -D "$dir"
  cp "$(find "$dir" -type f -name "${file:-cielr*}" | head -1)" "bin/$label"; chmod +x "bin/$label"
done
sha256sum bin/*
grep -m1 'model name' /proc/cpuinfo
