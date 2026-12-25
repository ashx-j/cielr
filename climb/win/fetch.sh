#!/bin/bash
# fetch.sh <label>...: puts cielr.exe of the CI runs below at bin/<label>.exe. main2 is a copy of main, `stack` comes with this branch.
set -euo pipefail
declare -A run=([main]=51241728392 [history-in-log]=51681781148 [fast-start]=51681544906 [resume-time]=51707496255 [own-http]=51702647151 [tools-cpu]=51679430811 [tools-cpu-2]=51700526721
  [image-bytes]=51688279527 [small-private]=51706113890 [start-time]=51708808323 [turn-syscalls]=51708764850 [edit-cost]=51707812909 [own-http-new]=51721894862 [edit-cost-new]=51722287598 [direct-stdio]=51703303182 [code-layout]=51681925211)
mkdir -p bin
for l in "$@"; do
  case $l in
    main2) from=main ;;
    *) from=$l ;;
  esac
  [ -d "dl/$from" ] || gh run download "${run[$from]}" -R ashx-j/cielr -n cielr.exe -D "dl/$from"
  cp "$(find "dl/$from" -name cielr.exe | head -1)" "bin/$l.exe"
done
sha256sum bin/*
