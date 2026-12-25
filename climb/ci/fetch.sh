#!/bin/bash
# fetch.sh "<label>=<run id>[/<artifact>[/<file>]] ...": puts each binary at bin/<label>.
set -euo pipefail
mkdir -p bin
for b in $1; do
  label=${b%%=*}; IFS=/ read -r run artifact file <<<"${b#*=}"; artifact=${artifact:-cielr} dir=dl/$run-$artifact
  # `<label>=local/<name>` is climb/bins/<name>.xz, which only a run's own commit holds.
  if [ "$run" = local ]; then xz -dc "climb/bins/$artifact.xz" > "bin/$label"; chmod +x "bin/$label"; continue; fi
  # Without an id gh takes the newest artifact of any branch.
  [[ $run =~ ^[0-9]+$ ]] || { echo "$b names no run"; exit 1; }
  [ -d "$dir" ] || gh run download "$run" -R ashx-j/cielr -n "$artifact" -D "$dir"
  cp "$(find "$dir" -type f -name "${file:-cielr*}" | head -1)" "bin/$label"; chmod +x "bin/$label"
done
sha256sum bin/*
grep -m1 'model name' /proc/cpuinfo
