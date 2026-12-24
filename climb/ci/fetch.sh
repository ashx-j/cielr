#!/bin/bash
# fetch.sh "<label>=<run id>[/<artifact>] ...": puts each binary at bin/<label>.
set -euo pipefail
mkdir -p bin
for b in $1; do
  label=${b%%=*} from=${b#*=}; artifact=cielr; [[ $from == */* ]] && artifact=${from#*/}
  gh run download "${from%%/*}" -R ashx-j/cielr -n "$artifact" -D "dl/$label"
  cp "$(find "dl/$label" -type f -name 'cielr*' | head -1)" "bin/$label"; chmod +x "bin/$label"
done
sha256sum bin/*
grep -m1 'model name' /proc/cpuinfo
