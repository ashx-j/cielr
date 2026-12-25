#!/bin/bash
# win.sh <runner> "<binaries>" [<rounds>|direct<rounds>|tools|files|differ] [<parts of winlab.py>|<seeds>|<seeds>:<cases>]: 1 job of win.yml.
set -euo pipefail
n=$1 what=${3:-10} more=${4:-}
binaries=$(sed -E 's#=([0-9]+)( |$)#=\1/cielr.exe\2#g' <<<"$2")
first=${binaries%% *}
[ -n "${first##main=*}" ] && { echo "the first binary has to be main"; exit 1; }
bash climb/ci/fetch.sh "$binaries main2=${first#main=}"
for f in bin/*; do mv "$f" "$f.exe"; done
powershell -c '(Get-CimInstance Win32_Processor).Name; (Get-CimInstance Win32_OperatingSystem).Version; (Get-MpComputerStatus).RealTimeProtectionEnabled'
case $what in
  tools) rm bin/main2.exe; python climb/win/winplay.py bin tools --seed $((n * 100)) --seeds "${more:-3}" 2>&1 | tee "out-tools$n.txt" ;;
  files) rm bin/main2.exe; python climb/win/winplay.py bin files --seed "$n" 2>&1 | tee "out-files$n.txt" ;;
  differ) rm bin/main2.exe; python climb/win/windiffer.py bin --seed $((n * 1000)) --seeds "${more%%:*}" --only "$([[ $more = *:* ]] && echo "${more#*:}")" --keep out-kept 2>&1 | tee "out-differ$n.txt" ;;
  direct*) python climb/win/winlab.py bin --direct --out "out$n.jsonl" --rounds "${what#direct}" --seed $((n * 1000)) ${more:+--only "$more"} ;;
  *) python climb/win/winlab.py bin --out "out$n.jsonl" --rounds "$what" --seed $((n * 1000)) ${more:+--only "$more"} ;;
esac
