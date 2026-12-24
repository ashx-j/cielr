#!/bin/bash
# soak.sh <part> "<binaries>": 1 job of soak.yml. Its results are in out-<part>.jsonl and out-<part>.txt.
set -euo pipefail
part=$1 binaries=$2 out=out-$1.jsonl
[ "$part" != win ] || binaries=$(sed -E 's#=([0-9]+)#=\1/cielr.exe#g' <<<"$binaries")
bash climb/ci/fetch.sh "$binaries"
all=()
for b in $binaries; do
  l=${b%%=*}
  [ "$part" != win ] || cp "bin/$l" "bin/$l.exe"
  all+=("$l=bin/$l$([ "$part" != win ] || echo .exe)")
done
soak() { echo "soak.py $*" >&2; python3 climb/soak.py "$1" "${all[@]}" --out "$out" "${@:2}" || echo "FAILED: $* ($?)" | tee -a "failed-$part.txt"; }
huge() { echo "$1" | sudo tee /sys/kernel/mm/transparent_hugepage/enabled >/dev/null; cat /sys/kernel/mm/transparent_hugepage/enabled; }
ca=$(python3 climb/soak.py certs)
case $part in
  win) certutil.exe -addstore -f Root "$ca" >/dev/null; soak win ;;
  life-*) # life-<seed>-<turns>-<huge pages>
    IFS=- read -r _ seed turns pages <<<"$part"; huge "$pages"; soak life --seed "$seed" --turns "$turns" ;;
  peak) sudo apt-get install -y strace >/dev/null
    for kind in images text blocks edits; do soak peak --kind $kind; soak peak --kind $kind --leave; done
    for kind in images edits; do soak peak --kind $kind --leave --strace; done ;;
  speed*) sudo apt-get install -y strace >/dev/null; [ "$part" = speed ] || huge "${part#speed-}"
    soak burst --turns 8; soak wide --turns 80; soak wide --turns 80 --seed 2; soak wide --turns 20 --strace ;;
  crowd) for seed in 1 2; do sudo python3 climb/soak.py crowd "${all[@]}" --out "$out" --seed $seed --turns 300 --root "$RUNNER_TEMP" --limits 400,200,150,120,100,80,65,50,40,30 || echo "FAILED: crowd" | tee -a "failed-$part.txt"; done ;;
  claude) curl -fsSL https://claude.ai/install.sh | bash -s 2.1.322
    CLAUDE=$(readlink -f ~/.local/bin/claude); export CLAUDE; for seed in 1 2 3; do soak claude --turns 100 --seed $seed; done ;;
esac
python3 climb/soak.py table "$out" | tee "out-$part.txt"
[ ! -e "failed-$part.txt" ]
